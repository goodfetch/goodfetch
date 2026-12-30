//! Per-Session Live view capture loop and control-lock actor (`Feed`, ADR 0128).

mod control;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::FutureExt as _;
use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::catalog::SharedTypeValue;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::live_view::{
    LIVE_VIEW_CONTROL_HANDED_BACK, LIVE_VIEW_INPUT_ENDED, LIVE_VIEW_INPUT_STARTED, LiveViewControl,
    LiveViewEnd, LiveViewEngineMessage, LiveViewInput,
};
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::run::RunId;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::super::control_lock::{ControlLockEvent, ControlLockState, Holder, HolderConnection};
use super::super::{
    ControlLockRelease, ControlLockUpdate, ControlLockUpdateKind, ControlTimings, FrameSize,
    FrameSource, HandBackOutcome, LiveViewControlObserver, LiveViewInputDispatcher,
    LiveViewPauseResponder, SourceFrame, WatchFailure, WatchedPause,
};
use super::{
    FeedCommand, Frame, Kept, MAX_FELL_BEHIND_RESTARTS, Showing, Viewers, sleep_until_opt,
};
use crate::audit::Origin;
use crate::run_trace::RunTrace;
use crate::waits::saturating_deadline;

/// Bounded FIFO depth for pending Live view input events queued per Control
/// lock hold while stopping calls drain (`stopping > 0`) or CDP dispatches in
/// order, decoupled from [`Feed`]'s control-lock actor loop (ADR 0151, #1960).
const HOLDER_INPUT_CAPACITY: usize = 256;

/// Per-hold FIFO worker handle owned by [`Feed`]; dropping it cancels the
/// worker immediately on lock release, transfer, or Session end so queued
/// input never dispatches after a holder loses control.
pub(super) struct HolderInputQueue {
    tx: mpsc::Sender<(PageId, LiveViewInput)>,
    cancel: CancellationToken,
}

impl Drop for HolderInputQueue {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// What feeds one watched Session, owning its capture loop and its control
/// lock (ADR 0128).
pub(super) struct Feed {
    pub(super) kept: Kept,
    pub(super) run_id: Option<RunId>,
    pub(super) run_trace: Option<RunTrace>,
    pub(super) tabs: watch::Receiver<Vec<PageId>>,
    pub(super) pause: Option<watch::Receiver<Option<WatchedPause>>>,
    /// The tabs whose page its browser said is gone, until the Session
    /// drops them.
    pub(super) gone: BTreeSet<PageId>,
    pub(super) source: Option<Box<dyn FrameSource>>,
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
    pub(super) showing: watch::Sender<Showing>,
    pub(super) pause_responder: Option<Arc<dyn LiveViewPauseResponder>>,
    pub(super) input_dispatcher: Option<Arc<dyn LiveViewInputDispatcher>>,
    pub(super) control_observer: Option<Arc<dyn LiveViewControlObserver>>,
    pub(super) timings: ControlTimings,
    pub(super) control_lock: ControlLockState,
    /// When the current holder took control; `None` when `Free` or `Ended`.
    pub(super) holder_since: Option<SystemTime>,
    /// The surface from which the current holder took control (for Audit log
    /// and Run trace entries).
    pub(super) holder_surface: Option<Surface>,
    /// The surface from which the pending requester asked for control while
    /// `Contested`, so any subsequent transfer records the requester's own
    /// surface rather than the prior holder's.
    pub(super) requester_surface: Option<Surface>,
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
    /// Active per-hold ordered FIFO input worker; `None` while idle or free.
    pub(super) holder_input: Option<HolderInputQueue>,
}

impl Feed {
    pub(super) async fn run(mut self) {
        let ended = self.feed().await;
        self.cancel_holder_input();
        if matches!(ended, Some(LiveViewEnd::SessionClosed)) {
            let _ = self
                .apply_lock_event(ControlLockEvent::SessionEnded, None, None)
                .await;
        } else if let Some(holder) = self.control_lock.holder().cloned() {
            let reason = match ended {
                Some(LiveViewEnd::CaptureLost) => "capture_lost",
                Some(LiveViewEnd::DaemonStopping) => "daemon_stopping",
                _ => "viewer_left",
            };
            let prev_surface = self.holder_surface;
            self.record_release(&holder, reason, true, prev_surface, true)
                .await;
            self.control_lock = ControlLockState::Ended;
            self.holder_since = None;
            self.holder_surface = None;
            self.requester_surface = None;
            if let Some(observer) = &self.control_observer {
                observer.control_released();
                observer.lock_updated(ControlLockUpdate {
                    kind: ControlLockUpdateKind::Released(ControlLockRelease::Lost),
                    holder: None,
                    since: None,
                    pending_request: None,
                    watchers: Vec::new(),
                });
            }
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

    async fn drain_commands(&mut self) {
        while let Ok(command) = self.commands.try_recv() {
            self.sync_joined_viewers();
            self.handle_command(command).await;
        }
    }

    /// Feeds the viewers until the last left, or until the end it answers.
    async fn feed(&mut self) -> Option<LiveViewEnd> {
        let stopping = self.kept.inner.owner.token().clone();
        let clock = self.kept.inner.clock;
        loop {
            self.sync_joined_viewers();
            self.drain_commands().await;
            self.sync_left_viewers().await;
            let size = FrameSize::filling(self.viewers.borrow().values().map(|v| &v.screen));
            if let Some(size) = size {
                let shown = self.read_tabs();
                let wanted = shown.map(|page| (page, size));
                if wanted != self.capturing {
                    self.stop_capture().await;
                    if let Some((page, size)) = wanted {
                        let started = tokio::select! {
                            biased;
                            () = stopping.cancelled() => return Some(LiveViewEnd::DaemonStopping),
                            started = self.start(&page, size) => started,
                        };
                        if let Err(failure) = started {
                            if let Some(ended) = self.failed(page, failure).await {
                                return Some(ended);
                            }
                            continue;
                        }
                        self.capturing = Some((page, size));
                    }
                }
            } else {
                self.stop_capture().await;
                self.drain_commands().await;
                if self.control_lock.holder().is_none() && self.kept.retire() {
                    self.sync_left_viewers().await;
                    return None;
                }
            }
            let idle_warning_at = self.idle_warning_at;
            let idle_release_at = self.idle_release_at;
            let request_timeout_at = self.request_timeout_at;
            let next = tokio::select! {
                biased;
                () = stopping.cancelled() => return Some(LiveViewEnd::DaemonStopping),
                Some(command) = self.commands.recv() => {
                    self.sync_joined_viewers();
                    self.handle_command(command).await;
                    continue;
                }
                () = sleep_until_opt(clock, idle_warning_at), if idle_warning_at.is_some() => {
                    self.idle_warning_at = None;
                    let _ = self.apply_lock_event(ControlLockEvent::IdleWarning, None, None).await;
                    continue;
                }
                () = sleep_until_opt(clock, request_timeout_at), if request_timeout_at.is_some() => {
                    self.request_timeout_at = None;
                    let _ = self.apply_lock_event(ControlLockEvent::RequestTimeout, None, None).await;
                    continue;
                }
                () = sleep_until_opt(clock, idle_release_at), if idle_release_at.is_some() => {
                    self.idle_release_at = None;
                    let _ = self.apply_lock_event(ControlLockEvent::IdleRelease, None, None).await;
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
                // Its sender is the entry's, which this feed removes.
                _ = self.viewers.changed() => continue,
                next = async {
                    match self.source.as_mut() {
                        Some(source) => source.next().await,
                        None => std::future::pending().await,
                    }
                }, if self.capturing.is_some() => next,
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
                .apply_lock_event(ControlLockEvent::PauseResolved, None, None)
                .await;
            if was_free {
                self.waiting_after_release = false;
                self.broadcast_control();
            }
        }
    }

    fn watcher_principals(&self) -> Vec<String> {
        let mut names: BTreeSet<String> = BTreeSet::new();
        for (holder, _) in self.mailboxes.values() {
            names.insert(holder.principal.clone());
        }
        names.into_iter().collect()
    }

    fn notify_lock_metadata(&self) {
        if let Some(observer) = &self.control_observer {
            observer.lock_updated(ControlLockUpdate {
                kind: ControlLockUpdateKind::MetadataChanged,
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
    }

    fn sync_joined_viewers(&mut self) {
        let joined: Vec<_> = {
            let current = self.viewers.borrow();
            current
                .iter()
                .filter(|(id, _)| !self.mailboxes.contains_key(id))
                .map(|(&id, viewer)| (id, viewer.holder.clone(), viewer.mailbox.clone()))
                .collect()
        };
        let any_joined = !joined.is_empty();
        for (viewer, holder, mailbox) in joined {
            if self.control_lock.holder().is_some() || self.waiting_after_release {
                Self::deliver_notice(viewer, &mailbox, self.control_message_for(viewer));
            }
            self.mailboxes.insert(viewer, (holder, mailbox));
        }
        if any_joined {
            self.notify_lock_metadata();
        }
    }

    async fn sync_left_viewers(&mut self) {
        let left: Vec<_> = {
            let current = self.viewers.borrow_and_update();
            self.mailboxes
                .keys()
                .filter(|id| !current.contains_key(id))
                .copied()
                .collect()
        };
        let any_left = !left.is_empty();
        for viewer in left {
            if let Some((holder, _)) = self.mailboxes.remove(&viewer) {
                let _ = self
                    .apply_lock_event(ControlLockEvent::ViewerLeft(holder), None, None)
                    .await;
            }
        }
        if any_left {
            self.notify_lock_metadata();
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

    pub(super) fn cancel_holder_input(&mut self) {
        self.holder_input = None;
    }

    async fn dispatch_holder_input(
        &mut self,
        holder: &Holder,
        input: Option<LiveViewInput>,
        surface: Option<Surface>,
    ) {
        if !self.input_started {
            self.input_started = true;
            let session_id = self.kept.session.0.clone();
            self.record_audit(
                &LIVE_VIEW_INPUT_STARTED,
                holder.actor.clone(),
                surface,
                json!({ "session_id": session_id }),
            )
            .await;
        }
        let shown_page = self.showing.borrow().shown.clone();
        let (Some(dispatcher), Some(payload), Some(page)) =
            (&self.input_dispatcher, input, shown_page)
        else {
            return;
        };
        if let Some(queue) = &self.holder_input {
            match queue.tx.try_send((page, payload)) {
                Ok(()) => return,
                Err(mpsc::error::TrySendError::Full((page, _))) => {
                    tracing::debug!(
                        page_id = %page.0,
                        "Live view holder input queue full; dropping input event"
                    );
                    return;
                }
                Err(mpsc::error::TrySendError::Closed((page, payload))) => {
                    self.holder_input = None;
                    self.enqueue_or_dispatch_holder_input(Arc::clone(dispatcher), page, payload);
                    return;
                }
            }
        }
        self.enqueue_or_dispatch_holder_input(Arc::clone(dispatcher), page, payload);
    }

    fn enqueue_or_dispatch_holder_input(
        &mut self,
        dispatcher: Arc<dyn LiveViewInputDispatcher>,
        page: PageId,
        payload: LiveViewInput,
    ) {
        let first_dispatcher = Arc::clone(&dispatcher);
        let mut first = Box::pin(async move {
            let res = first_dispatcher.dispatch(&page, payload).await;
            (page, res)
        });
        if let Some((page, res)) = first.as_mut().now_or_never() {
            if let Err(error) = res {
                tracing::debug!(%error, page_id = %page.0, "Live view input dispatch failed");
            }
            return;
        }
        let (tx, rx) = mpsc::channel(HOLDER_INPUT_CAPACITY);
        let cancel = self.kept.inner.owner.child_token();
        self.kept.inner.owner.spawn(run_holder_input_worker(
            dispatcher,
            first,
            rx,
            cancel.clone(),
        ));
        self.holder_input = Some(HolderInputQueue { tx, cancel });
    }

    async fn record_input_ended(
        &mut self,
        holder: &Holder,
        reason: &str,
        surface: Option<Surface>,
    ) {
        self.input_started = false;
        let session_id = self.kept.session.0.clone();
        self.record_audit(
            &LIVE_VIEW_INPUT_ENDED,
            holder.actor.clone(),
            surface,
            json!({ "session_id": session_id, "reason": reason }),
        )
        .await;
    }

    async fn record_release(
        &mut self,
        holder: &Holder,
        reason: &str,
        close_input: bool,
        surface: Option<Surface>,
        write_trace: bool,
    ) {
        if close_input && self.input_started {
            self.record_input_ended(holder, reason, surface).await;
        }
        let session_id = self.kept.session.0.clone();
        let details = json!({ "session_id": session_id, "reason": reason });
        self.record_audit(
            &LIVE_VIEW_CONTROL_HANDED_BACK,
            holder.actor.clone(),
            surface,
            details.clone(),
        )
        .await;
        if write_trace {
            self.record_control_trace(
                &LIVE_VIEW_CONTROL_HANDED_BACK,
                &holder.principal,
                surface,
                details,
            )
            .await;
        }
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

    fn send_to(&self, viewer: HolderConnection, message: LiveViewEngineMessage) {
        let HolderConnection::LiveView(viewer) = viewer else {
            return;
        };
        if let Some((_, mailbox)) = self.mailboxes.get(&viewer) {
            Self::deliver_notice(viewer, mailbox, message);
        }
    }

    fn control_message_for(&self, viewer: u64) -> LiveViewEngineMessage {
        match self.control_lock.holder() {
            Some(holder) if holder.connection == HolderConnection::LiveView(viewer) => {
                LiveViewEngineMessage::Control {
                    holder: LiveViewControl::You,
                    holder_name: Some(holder.principal.clone()),
                }
            }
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

    async fn record_audit(
        &mut self,
        kind: &'static SharedTypeValue,
        actor: Actor,
        surface: Option<Surface>,
        details: Value,
    ) {
        let Some(audit) = self.kept.inner.audit.get() else {
            return;
        };
        let origin = Origin {
            actor,
            surface,
            layer: None,
            run_id: self.run_id.clone(),
        };
        let now = self.kept.inner.clock.timestamp();
        if let Err(error) = audit.record(&origin, kind, details, now).await {
            tracing::warn!(%error, kind = kind.name, "could not record Live view control entry in Audit log");
        }
    }

    async fn record_control_trace(
        &mut self,
        kind: &'static SharedTypeValue,
        person: &str,
        surface: Option<Surface>,
        details: Value,
    ) {
        let Some(trace) = &self.run_trace else {
            return;
        };
        if trace.is_stopped() {
            return;
        }
        let at = self.kept.inner.clock.timestamp().to_string();
        let entry = json!({
            "kind": kind.name,
            "session_id": self.kept.session.0,
            "actor": person,
            "surface": surface.map(Surface::as_str),
            "details": details,
            "at": at,
        });
        if let Err(error) = trace.pause(entry).await {
            tracing::warn!(%error, kind = kind.name, "could not record control transition in Run trace");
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
        let Some(source) = self.source.as_mut() else {
            return Err(WatchFailure::CaptureRefused(super::super::Diagnosis(
                "no capture tier available".to_owned(),
            )));
        };
        let clock = self.kept.inner.clock;
        let within = self.kept.inner.start_within();
        tokio::select! {
            biased;
            started = source.start(page, size) => started,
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
        let Some(source) = self.source.as_mut() else {
            return;
        };
        let clock = self.kept.inner.clock;
        let within = self.kept.inner.start_within();
        tokio::select! {
            biased;
            () = source.stop() => {}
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
        let failed = self.source.as_ref().map(|source| source.tier());
        let Some(source) = self.sources.pop_front() else {
            tracing::warn!(%failure, tier = ?failed, "a Live view lost its Session's capture");
            return Some(LiveViewEnd::CaptureLost);
        };
        let tier = source.tier();
        self.source = Some(source);
        self.fell_behind_restarts = 0;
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

type PendingInputDispatch =
    Pin<Box<dyn Future<Output = (PageId, Result<(), crate::call_error::CallError>)> + Send>>;

async fn run_holder_input_worker(
    dispatcher: Arc<dyn LiveViewInputDispatcher>,
    first: PendingInputDispatch,
    mut rx: mpsc::Receiver<(PageId, LiveViewInput)>,
    cancel: CancellationToken,
) {
    tokio::select! {
        biased;
        () = cancel.cancelled() => return,
        (page, res) = first => {
            if let Err(error) = res {
                tracing::debug!(%error, page_id = %page.0, "Live view input dispatch failed");
            }
        }
    }
    loop {
        let (page, payload) = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            item = rx.recv() => match item {
                Some(item) => item,
                None => return,
            },
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            res = dispatcher.dispatch(&page, payload) => {
                if let Err(error) = res {
                    tracing::debug!(%error, page_id = %page.0, "Live view input dispatch failed");
                }
            }
        }
    }
}
