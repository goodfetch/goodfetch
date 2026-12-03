//! The driver: one task, the feed, per Session somebody watches, which
//! captures it by its best tier that works, owns its control lock and idle /
//! request timers, and publishes the newest frame; each viewer's [`Viewing`]
//! takes that frame once it acknowledged the one before, so a slow viewer
//! holds up neither the capture nor another viewer, and no frame waits behind
//! another.
//!
//! Size: one concern, the single per-Session Live view actor (`Feed`) and its
//! viewer handles (`Viewing`), which share the watch table, control-lock
//! commands, mailboxes, and timers under one event loop.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::sync::{Mutex, MutexGuard};

use goodfetch_protocol::accounts::{PERMISSION_DENIED, PermissionDeniedDetails};
use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::catalog::SharedTypeValue;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::live_view::{
    LIVE_VIEW_CONTROL_HANDED_BACK, LIVE_VIEW_CONTROL_TAKEN, LIVE_VIEW_INPUT_ENDED,
    LIVE_VIEW_INPUT_STARTED, LiveViewControl, LiveViewControlAct, LiveViewControlOutcome,
    LiveViewControlRequestEnd, LiveViewEnd, LiveViewEngineMessage, LiveViewInput,
    LiveViewPauseAnswer, LiveViewReleaseReason, LiveViewScreen, LiveViewTab, LiveViewTier,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Utf8Bytes;

use super::control_lock::{
    self, ControlAudit, ControlDecision, ControlEffect, ControlLockEvent, ControlLockState,
    ControlRefusal, Holder, TakeOutcome,
};
use super::grants::Grants;
use super::{
    ControlTimings, FrameSize, FrameSource, HandBackOutcome, LiveViewControlObserver,
    LiveViewInputDispatcher, LiveViewPauseResponder, SourceFrame, VideoOutput, ViewerRole,
    WatchFailure, WatchedPause, WatchedSessions,
};
use crate::audit::{AuditLog, Origin};
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::tasks::{OwnerKind, TaskOwner};

/// How long a tier has to start, and a stopped one to say it stopped.
const START_WITHIN: Duration = Duration::from_secs(10);

/// How many consecutive `FellBehind` restarts a tier gets without publishing
/// a frame before the driver falls back to the next tier.
const MAX_FELL_BEHIND_RESTARTS: u32 = 3;

/// The screens that watch one Session, by viewer.
type Viewers = BTreeMap<u64, LiveViewScreen>;

/// A Daemon's Live view; clones are the same one.
#[derive(Clone)]
pub(crate) struct LiveView(Arc<Inner>);

struct Inner {
    sessions: Arc<[Arc<dyn WatchedSessions>]>,
    owner: TaskOwner,
    clock: Clock,
    audit: Arc<OnceLock<AuditLog>>,
    watches: Mutex<Watches>,
    grants: Grants,
}

#[derive(Default)]
struct Watches {
    open: BTreeMap<SessionId, Watch>,
    /// How many viewers and feeds there were, which numbers the next.
    numbered: u64,
}

impl Watches {
    fn next_number(&mut self) -> u64 {
        self.numbered += 1;
        self.numbered
    }
}

/// Commands routed from viewer channels to the single per-Session [`Feed`]
/// actor that owns the control lock (ADR 0128).
enum FeedCommand {
    /// A new viewer joined the Session.
    ViewerJoined {
        viewer: u64,
        mailbox: mpsc::UnboundedSender<LiveViewEngineMessage>,
    },
    /// A viewer disconnected from the Session.
    ViewerLeft { holder: Holder },
    /// A viewer sent a control act (`take`, `hand_back`, `force`, `grant`, `deny`).
    Control {
        holder: Holder,
        role: ViewerRole,
        act: LiveViewControlAct,
        reply: oneshot::Sender<Option<CallError>>,
    },
    /// A viewer sent an input event.
    Input {
        holder: Holder,
        role: ViewerRole,
        input: LiveViewInput,
        done: oneshot::Sender<()>,
    },
}

/// A watched Session: its feed's number, its viewers, control commands, and
/// what it shows.
struct Watch {
    feed: u64,
    viewers: Arc<watch::Sender<Viewers>>,
    showing: watch::Receiver<Showing>,
    pause_responder: Option<Arc<dyn LiveViewPauseResponder>>,
    commands: mpsc::UnboundedSender<FeedCommand>,
}

/// Why a viewer was not admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NotWatched {
    /// No open Session has the ID.
    UnknownSession,
    /// As many viewers as the limit already watch it.
    ViewerLimit,
    /// None of the Session's tiers is one `live_view.tier` takes.
    NoTier,
}

/// The tiers a Session may be captured by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tiers {
    /// The best that works.
    Any,
    /// This one only.
    Only(LiveViewTier),
}

impl Tiers {
    fn take(self, tier: LiveViewTier) -> bool {
        match self {
            Self::Any => true,
            Self::Only(only) => only == tier,
        }
    }
}

/// A frame as its viewers get it, encoded once for all of them, when the
/// first one takes it.
#[derive(Debug)]
pub(super) struct Frame {
    pub(super) number: u64,
    page: PageId,
    message: LiveViewEngineMessage,
    text: OnceLock<Utf8Bytes>,
}

impl Frame {
    fn new(number: u64, page: PageId, frame: SourceFrame) -> Self {
        let message = LiveViewEngineMessage::Frame {
            frame: number,
            page: page.clone(),
            width: frame.width,
            height: frame.height,
            data: frame.data,
        };
        Self {
            number,
            page,
            message,
            text: OnceLock::new(),
        }
    }

    /// Its message's text.
    pub(super) fn text(&self) -> Utf8Bytes {
        self.text
            .get_or_init(|| {
                serde_json::to_string(&self.message)
                    .expect("invariant: a frame encodes")
                    .into()
            })
            .clone()
    }
}

/// What a watched Session shows now.
struct Showing {
    tier: LiveViewTier,
    tabs: Arc<[PageId]>,
    shown: Option<PageId>,
    pause: Option<WatchedPause>,
    frame: Option<Arc<Frame>>,
    ended: Option<LiveViewEnd>,
}

impl LiveView {
    /// The Live view of `sessions`, its feeds tasks of an owner under
    /// `owner`, whose panic ends what they feed and not the engine
    /// (ADR 0148).
    pub(crate) fn new(
        sessions: Arc<[Arc<dyn WatchedSessions>]>,
        owner: &TaskOwner,
        clock: Clock,
    ) -> Self {
        let live_owner = owner.child_for(OwnerKind::LiveView);
        let watches = Mutex::owned(Watches::default(), live_owner.state_owner());
        let audit = Arc::new(OnceLock::new());
        let grants = Grants::new(
            live_owner.clone(),
            live_owner.state_owner(),
            clock,
            Arc::clone(&audit),
        );
        Self(Arc::new(Inner {
            sessions,
            owner: live_owner,
            clock,
            audit,
            watches,
            grants,
        }))
    }

    /// Attaches the Daemon's Audit log so control-lock takeovers, hand-backs,
    /// input start/end, and Live view grants are recorded through E2's single
    /// owner (ADRs 0031 and 0140).
    pub(crate) fn with_audit(self, audit: AuditLog) -> Self {
        let _ = self.0.audit.set(audit);
        self
    }

    /// The Daemon's Live view grants store (ADRs 0031, 0128 and 0149).
    pub(crate) fn grants(&self) -> &Grants {
        &self.0.grants
    }

    /// Returns a Session's tab watch receiver and Run ID if open on this
    /// Daemon, so a grant can observe Session closure without polling.
    pub(crate) fn session_tabs_and_run(
        &self,
        session: &SessionId,
    ) -> Option<(watch::Receiver<Vec<PageId>>, Option<RunId>)> {
        self.0.sessions.iter().find_map(|sessions| {
            let watched = sessions.watch(session)?;
            Some((watched.tabs, watched.run_id))
        })
    }

    /// Whether this Live view currently knows an open Session with ID `session`
    /// (already watched or offered by a [`WatchedSessions`] provider).
    pub(crate) fn has_session(&self, session: &SessionId) -> bool {
        if self.0.watches().open.contains_key(session) {
            return true;
        }
        self.0
            .sessions
            .iter()
            .any(|sessions| sessions.watch(session).is_some())
    }

    /// Admits a viewer of `session` on `screen`, the first one starting its
    /// capture by one of `tiers`, unless `limit` viewers watch it already.
    ///
    /// # Errors
    ///
    /// Why it was not admitted.
    pub(super) fn watch(
        &self,
        session: &SessionId,
        screen: LiveViewScreen,
        limit: u64,
        tiers: Tiers,
        person: String,
        control_timings: ControlTimings,
    ) -> Result<Viewing, NotWatched> {
        let mut watches = self.0.watches();
        let viewer = watches.next_number();
        if let Some(watch) = watches.open.get(session) {
            let mut admitted = false;
            watch.viewers.send_if_modified(|viewers| {
                admitted = u64::try_from(viewers.len()).is_ok_and(|viewers| viewers < limit);
                if admitted {
                    viewers.insert(viewer, screen);
                }
                admitted
            });
            return if admitted {
                let (mailbox_tx, mailbox_rx) = mpsc::unbounded_channel();
                let _ = watch.commands.send(FeedCommand::ViewerJoined {
                    viewer,
                    mailbox: mailbox_tx,
                });
                Ok(Viewing::new(viewer, person, watch, mailbox_rx))
            } else {
                Err(NotWatched::ViewerLimit)
            };
        }
        let (found, control_observer) = self
            .0
            .sessions
            .iter()
            .find_map(|sessions| {
                let entry = sessions.watch(session)?;
                let observer = sessions.control_observer(session);
                Some((entry, observer))
            })
            .ok_or(NotWatched::UnknownSession)?;
        let mut sources: VecDeque<_> = found
            .sources
            .into_iter()
            .filter(|source| tiers.take(source.tier()))
            .collect();
        let source = sources.pop_front().ok_or(NotWatched::NoTier)?;
        let mut tabs = found.tabs;
        let mut pause = found.pause;
        let open: Arc<[PageId]> = tabs.borrow_and_update().as_slice().into();
        let initial_pause = pause.borrow_and_update().clone();
        let (showing, shown) = watch::channel(Showing {
            tier: source.tier(),
            shown: open.last().cloned(),
            tabs: open,
            pause: initial_pause,
            frame: None,
            ended: None,
        });
        let (viewers, watching) = watch::channel(Viewers::from([(viewer, screen)]));
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let (mailbox_tx, mailbox_rx) = mpsc::unbounded_channel();
        let watch = Watch {
            feed: watches.next_number(),
            viewers: Arc::new(viewers),
            showing: shown,
            pause_responder: found.pause_responder.clone(),
            commands: commands_tx,
        };
        let viewing = Viewing::new(viewer, person, &watch, mailbox_rx);
        let mut mailboxes = BTreeMap::new();
        mailboxes.insert(viewer, mailbox_tx);
        let feed = Feed {
            kept: Kept {
                inner: Arc::clone(&self.0),
                session: session.clone(),
                feed: watch.feed,
            },
            run_id: found.run_id,
            tabs,
            pause: Some(pause),
            gone: BTreeSet::new(),
            source,
            sources,
            capturing: None,
            fell_behind_restarts: 0,
            frames: 0,
            viewers: watching,
            showing,
            pause_responder: found.pause_responder,
            input_dispatcher: found.input_dispatcher,
            control_observer,
            timings: found.control_timings.unwrap_or(control_timings),
            control_lock: ControlLockState::Free,
            waiting_after_release: false,
            input_started: false,
            idle_warning_at: None,
            idle_release_at: None,
            request_timeout_at: None,
            commands: commands_rx,
            mailboxes,
        };
        watches.open.insert(session.clone(), watch);
        drop(watches);
        self.0.owner.spawn(feed.run());
        Ok(viewing)
    }

    /// Ends every feed and waits until each stopped its capture.
    pub(crate) async fn stop(&self) {
        self.0.owner.stop().await;
    }
}

impl Inner {
    fn watches(&self) -> MutexGuard<'_, Watches> {
        self.watches.lock()
    }
}

/// A feed's entry among the watched Sessions, removed with it: a viewer
/// that comes after starts another feed.
struct Kept {
    inner: Arc<Inner>,
    session: SessionId,
    feed: u64,
}

impl Kept {
    /// Removes the entry while nobody watches; `false` when a viewer joined
    /// in the meantime, which the feed then goes on for.
    fn retire(&self) -> bool {
        let mut watches = self.inner.watches();
        let still_viewed = watches
            .open
            .get(&self.session)
            .is_some_and(|watch| !watch.viewers.borrow().is_empty());
        if !still_viewed {
            watches.open.remove(&self.session);
        }
        !still_viewed
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let Some(mut watches) = self.inner.watches.lock_on_drop() else {
            return;
        };
        if watches
            .open
            .get(&self.session)
            .is_some_and(|watch| watch.feed == self.feed)
        {
            watches.open.remove(&self.session);
        }
    }
}

/// What feeds one watched Session, owning its capture loop and its control
/// lock (ADR 0128).
struct Feed {
    kept: Kept,
    run_id: Option<RunId>,
    tabs: watch::Receiver<Vec<PageId>>,
    pause: Option<watch::Receiver<Option<WatchedPause>>>,
    /// The tabs whose page its browser said is gone, until the Session
    /// drops them.
    gone: BTreeSet<PageId>,
    source: Box<dyn FrameSource>,
    /// The tiers left, the best first.
    sources: VecDeque<Box<dyn FrameSource>>,
    /// What the source captures, once it started.
    capturing: Option<(PageId, FrameSize)>,
    /// Consecutive `FellBehind` restarts on the current tier with no frame
    /// published since.
    fell_behind_restarts: u32,
    /// How many frames it published, which numbers the next.
    frames: u64,
    viewers: watch::Receiver<Viewers>,
    showing: watch::Sender<Showing>,
    pause_responder: Option<Arc<dyn LiveViewPauseResponder>>,
    input_dispatcher: Option<Arc<dyn LiveViewInputDispatcher>>,
    control_observer: Option<Arc<dyn LiveViewControlObserver>>,
    timings: ControlTimings,
    control_lock: ControlLockState,
    /// `true` after an idle release or holder disconnect: control stays at
    /// `Waiting`, never returning to `Automation`, until taken again or
    /// handed back/resolved (ADR 0031, story:12-52).
    waiting_after_release: bool,
    /// `true` once the current holder sent at least one input event; reset
    /// when input ends and `live_view_input_ended` is recorded.
    input_started: bool,
    idle_warning_at: Option<Instant>,
    idle_release_at: Option<Instant>,
    request_timeout_at: Option<Instant>,
    commands: mpsc::UnboundedReceiver<FeedCommand>,
    mailboxes: BTreeMap<u64, mpsc::UnboundedSender<LiveViewEngineMessage>>,
}

impl Feed {
    async fn run(mut self) {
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
            while let Ok(command) = self.commands.try_recv() {
                self.handle_command(command).await;
            }
            let size = FrameSize::filling(self.viewers.borrow_and_update().values());
            let Some(size) = size else {
                self.stop_capture().await;
                if self.kept.retire() {
                    while let Ok(command) = self.commands.try_recv() {
                        self.handle_command(command).await;
                    }
                    return None;
                }
                continue;
            };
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
            let idle_warning_at = self.idle_warning_at;
            let idle_release_at = self.idle_release_at;
            let request_timeout_at = self.request_timeout_at;
            let next = tokio::select! {
                biased;
                () = stopping.cancelled() => return Some(LiveViewEnd::DaemonStopping),
                Some(command) = self.commands.recv() => {
                    self.handle_command(command).await;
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
                // Its sender is the entry's, which this feed removes.
                _ = self.viewers.changed() => continue,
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

    async fn handle_command(&mut self, command: FeedCommand) {
        match command {
            FeedCommand::ViewerJoined { viewer, mailbox } => {
                let current = self.control_message_for(viewer);
                if self.control_lock.holder().is_some() || self.waiting_after_release {
                    let _ = mailbox.send(current);
                }
                self.mailboxes.insert(viewer, mailbox);
            }
            FeedCommand::ViewerLeft { holder } => {
                self.mailboxes.remove(&holder.connection);
                let _ = self
                    .apply_lock_event(ControlLockEvent::ViewerLeft(holder), None)
                    .await;
            }
            FeedCommand::Control {
                holder,
                role,
                act,
                reply,
            } => {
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
                if role != ViewerRole::Viewer {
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
                self.idle_warning_at = Some(now + self.timings.idle_warning);
                self.idle_release_at = Some(now + self.timings.idle_release);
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
                    self.idle_warning_at = Some(now + self.timings.idle_warning);
                    self.idle_release_at = Some(now + self.timings.idle_release);
                }
                ControlLockState::Free | ControlLockState::Ended => {
                    self.idle_warning_at = None;
                    self.idle_release_at = None;
                }
            }
        }
        let now_contested = matches!(self.control_lock, ControlLockState::Contested { .. });
        if !was_contested && now_contested {
            self.request_timeout_at =
                Some(self.kept.inner.clock.now() + self.timings.request_timeout);
        } else if was_contested && !now_contested {
            self.request_timeout_at = None;
        }
    }

    fn send_to(&self, viewer: u64, message: LiveViewEngineMessage) {
        if let Some(mailbox) = self.mailboxes.get(&viewer) {
            let _ = mailbox.send(message);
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
        for (&viewer, mailbox) in &self.mailboxes {
            let _ = mailbox.send(self.control_message_for(viewer));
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
                    .take_if(|frame| showing.shown.as_ref() != Some(&frame.page));
            }
            changed
        });
        shown
    }

    /// Starts capturing `page` at `size`, within [`START_WITHIN`].
    async fn start(&mut self, page: &PageId, size: FrameSize) -> Result<(), WatchFailure> {
        let clock = self.kept.inner.clock;
        tokio::select! {
            biased;
            started = self.source.start(page, size) => started,
            () = clock.sleep(START_WITHIN) => Err(WatchFailure::CaptureTimedOut),
        }
    }

    /// Stops the capture, if one started, waiting at most [`START_WITHIN`].
    async fn stop_capture(&mut self) {
        if self.capturing.take().is_some() {
            self.stop_source().await;
        }
    }

    async fn stop_source(&mut self) {
        let clock = self.kept.inner.clock;
        tokio::select! {
            biased;
            () = self.source.stop() => {}
            () = clock.sleep(START_WITHIN) => {}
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

/// The tab list state last sent to a viewer.
struct ToldTabs {
    tabs: Arc<[PageId]>,
    shown: Option<PageId>,
    paused: Option<PageId>,
}

/// The Human pause state last sent to a viewer.
enum ToldPause {
    Unsent,
    Sent(Option<WatchedPause>),
}

/// One viewer's side of a watched Session: what it was told and how far it
/// acknowledged. Dropping it leaves.
pub(super) struct Viewing {
    viewer: u64,
    person: String,
    viewers: Arc<watch::Sender<Viewers>>,
    showing: watch::Receiver<Showing>,
    pause_responder: Option<Arc<dyn LiveViewPauseResponder>>,
    commands: mpsc::UnboundedSender<FeedCommand>,
    mailbox: mpsc::UnboundedReceiver<LiveViewEngineMessage>,
    buffered: VecDeque<LiveViewEngineMessage>,
    tier: LiveViewTier,
    /// The tabs, the page shown, and the paused page it was told; none before
    /// the first.
    tabs: Option<ToldTabs>,
    /// The pause state last told to this viewer.
    pause: ToldPause,
    /// The last frame sent to it, 0 before the first.
    sent: u64,
    /// Whether it has that frame to acknowledge still.
    unacknowledged: bool,
}

impl Viewing {
    fn new(
        viewer: u64,
        person: String,
        watch: &Watch,
        mailbox: mpsc::UnboundedReceiver<LiveViewEngineMessage>,
    ) -> Self {
        let mut showing = watch.showing.clone();
        showing.mark_changed();
        let tier = showing.borrow().tier;
        Self {
            viewer,
            person,
            viewers: Arc::clone(&watch.viewers),
            showing,
            pause_responder: watch.pause_responder.clone(),
            commands: watch.commands.clone(),
            mailbox,
            buffered: VecDeque::new(),
            tier,
            tabs: None,
            pause: ToldPause::Unsent,
            sent: 0,
            unacknowledged: false,
        }
    }

    fn holder(&self) -> Holder {
        Holder::new(self.viewer, self.person.clone())
    }

    /// Routes a viewer's control act through the Feed's control lock actor.
    pub(super) async fn control(
        &self,
        act: LiveViewControlAct,
        role: ViewerRole,
    ) -> Option<CallError> {
        let (tx, rx) = oneshot::channel();
        if self
            .commands
            .send(FeedCommand::Control {
                holder: self.holder(),
                role,
                act,
                reply: tx,
            })
            .is_err()
        {
            return None;
        }
        rx.await.unwrap_or(None)
    }

    /// Routes a viewer's input event through the Feed's control lock actor.
    pub(super) async fn input(&self, input: LiveViewInput, role: ViewerRole) {
        let (tx, rx) = oneshot::channel();
        if self
            .commands
            .send(FeedCommand::Input {
                holder: self.holder(),
                role,
                input,
                done: tx,
            })
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// Delivers a viewer's pause answer (`done` or `decline`) to the Session's
    /// waiting Human pause. Refused for Live view grant holders (`ControlGrant`
    /// and `Viewer`), whose pauses resolve only through `until` or a Page check
    /// (ADRs 0031 and 0092).
    pub(super) async fn answer_pause(
        &self,
        answer: LiveViewPauseAnswer,
        person: String,
        role: ViewerRole,
    ) -> Result<(), CallError> {
        if matches!(role, ViewerRole::ControlGrant | ViewerRole::Viewer) {
            return Err(permission_denied("person"));
        }
        let Some(responder) = &self.pause_responder else {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "no Human pause is waiting on this Session",
            ));
        };
        responder.answer(answer, person).await
    }

    /// The tier it was last told.
    pub(super) fn tier(&self) -> LiveViewTier {
        self.tier
    }

    /// The viewer's screen is `screen` now.
    pub(super) fn set_screen(&self, screen: LiveViewScreen) {
        self.viewers.send_if_modified(|viewers| {
            let before = viewers.insert(self.viewer, screen);
            before != Some(screen)
        });
    }

    /// The viewer took frame `frame`: an earlier one's number, or one it
    /// was never sent, changes nothing.
    pub(super) fn acknowledge(&mut self, frame: u64) {
        if frame == self.sent {
            self.unacknowledged = false;
        }
    }

    /// Waits until the Session shows something it was not told, or a directed
    /// control message arrives in this viewer's mailbox.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no change or message.
    pub(super) async fn changed(&mut self) {
        if !self.buffered.is_empty() {
            return;
        }
        tokio::select! {
            biased;
            msg = self.mailbox.recv() => {
                if let Some(msg) = msg {
                    self.buffered.push_back(msg);
                } else {
                    let _ = self.showing.changed().await;
                }
            }
            _ = self.showing.changed() => {}
        }
    }

    /// What the viewer was not told yet but its frames, an `ended` last.
    pub(super) fn news(&mut self) -> Vec<LiveViewEngineMessage> {
        let mut news = Vec::new();
        let lost = self.showing.has_changed().is_err();
        let showing = self.showing.borrow_and_update();
        if showing.tier != self.tier {
            self.tier = showing.tier;
            news.push(LiveViewEngineMessage::Tier { tier: self.tier });
        }
        let paused_page = showing.pause.as_ref().map(|pause| pause.page.clone());
        let told = self.tabs.as_ref().is_some_and(|told| {
            told.tabs == showing.tabs && told.shown == showing.shown && told.paused == paused_page
        });
        if !told {
            let (tabs, shown) = (Arc::clone(&showing.tabs), showing.shown.clone());
            news.push(LiveViewEngineMessage::Tabs {
                tabs: tabs
                    .iter()
                    .map(|page| LiveViewTab {
                        page: page.clone(),
                        paused: paused_page.as_ref() == Some(page),
                    })
                    .collect(),
                shown: shown.clone(),
            });
            self.tabs = Some(ToldTabs {
                tabs,
                shown,
                paused: paused_page,
            });
        }
        let pause_changed = match &self.pause {
            ToldPause::Unsent => showing.pause.is_some(),
            ToldPause::Sent(told_pause) => *told_pause != showing.pause,
        };
        if pause_changed {
            let current = showing.pause.clone();
            news.push(pause_message(current.as_ref()));
            self.pause = ToldPause::Sent(current);
        } else if matches!(self.pause, ToldPause::Unsent) {
            self.pause = ToldPause::Sent(None);
        }
        while let Some(msg) = self.buffered.pop_front() {
            news.push(msg);
        }
        while let Ok(msg) = self.mailbox.try_recv() {
            news.push(msg);
        }
        // A feed gone without a word panicked.
        let ended = showing
            .ended
            .or_else(|| lost.then_some(LiveViewEnd::CaptureLost));
        if let Some(reason) = ended {
            news.push(LiveViewEngineMessage::Ended { reason });
        }
        news
    }

    /// Sends the newest frame on `output` when the viewer has none to
    /// acknowledge and has not got it.
    ///
    /// # Errors
    ///
    /// Why the output failed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may have sent the frame, which then counts as
    /// sent.
    pub(super) async fn send_due(
        &mut self,
        output: &mut impl VideoOutput,
    ) -> Result<(), WatchFailure> {
        if self.unacknowledged {
            return Ok(());
        }
        let newest = self.showing.borrow().frame.clone();
        let Some(frame) = newest.filter(|frame| frame.number > self.sent) else {
            return Ok(());
        };
        self.sent = frame.number;
        self.unacknowledged = true;
        output.send(&frame).await
    }
}

impl Drop for Viewing {
    fn drop(&mut self) {
        let _ = self.commands.send(FeedCommand::ViewerLeft {
            holder: self.holder(),
        });
        self.viewers.send_if_modified(|viewers| {
            viewers.remove(&self.viewer);
            true
        });
    }
}

fn permission_denied(required: &str) -> CallError {
    CallError::new(
        &PERMISSION_DENIED,
        format!("Live view control action requires `{required}`"),
        &PermissionDeniedDetails {
            required: required.to_owned(),
        },
    )
}

fn protocol_take_outcome(outcome: TakeOutcome) -> LiveViewControlOutcome {
    match outcome {
        TakeOutcome::Granted => LiveViewControlOutcome::Granted,
        TakeOutcome::Queued {
            holder,
            pending_requester,
        } => LiveViewControlOutcome::Queued {
            holder: holder.principal,
            pending_requester: pending_requester.map(|r| r.principal),
        },
    }
}

fn release_reason_name(reason: LiveViewReleaseReason) -> &'static str {
    match reason {
        LiveViewReleaseReason::Idle => "idle_release",
        LiveViewReleaseReason::Forced => "forced",
        LiveViewReleaseReason::Granted => "granted",
        LiveViewReleaseReason::PauseResolved => "pause_resolved",
    }
}

async fn sleep_until_opt(clock: Clock, deadline: Option<Instant>) {
    match deadline {
        Some(at) => clock.sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Converts an optional [`WatchedPause`] to `LiveViewEngineMessage::Pause`.
fn pause_message(pause: Option<&WatchedPause>) -> LiveViewEngineMessage {
    match pause {
        Some(pause) => LiveViewEngineMessage::Pause {
            pause: Some(pause.id.clone()),
            page: Some(pause.page.clone()),
            reason: pause.reason.clone(),
            until: pause.until.clone(),
            raised_by: Some(pause.raised_by.clone()),
            since: Some(pause.since),
            deadline: pause.deadline,
        },
        None => LiveViewEngineMessage::Pause {
            pause: None,
            page: None,
            reason: None,
            until: None,
            raised_by: None,
            since: None,
            deadline: None,
        },
    }
}

/// The Session `watched` would be, for the tests that name none.
#[cfg(test)]
pub(super) fn watched(
    tabs: watch::Receiver<Vec<PageId>>,
    sources: Vec<Box<dyn FrameSource>>,
) -> super::WatchedSession {
    let (_, pause) = watch::channel(None);
    super::WatchedSession {
        tabs,
        sources,
        pause,
        pause_responder: None,
        input_dispatcher: None,
        control_timings: None,
        run_id: None,
    }
}
