//! The driver: one task, the feed, per Session somebody watches, which
//! captures it by its best tier that works, owns its control lock and idle /
//! request timers, and publishes the newest frame; each viewer's [`Viewing`]
//! takes that frame once it acknowledged the one before, so a slow viewer
//! holds up neither the capture nor another viewer, and no frame waits behind
//! another.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::sync::{Mutex, MutexGuard};

use goodfetch_protocol::accounts::{PERMISSION_DENIED, PermissionDeniedDetails};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::live_view::{
    LiveViewControlAct, LiveViewControlOutcome, LiveViewEnd, LiveViewEngineMessage, LiveViewInput,
    LiveViewPauseAnswer, LiveViewReleaseReason, LiveViewScreen, LiveViewTab, LiveViewTier,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Utf8Bytes;

use super::control_lock::{ControlLockState, Holder, TakeOutcome};
use super::grants::Grants;
use super::{
    ControlTimings, LiveViewPauseResponder, SourceFrame, VideoOutput, ViewerRole, WatchFailure,
    WatchedPause, WatchedSessions, WebRtcPeerFactory,
};
use crate::audit::AuditLog;
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::tasks::{OwnerKind, TaskOwner, TaskStarter};

/// How many consecutive `FellBehind` restarts a tier gets without publishing
/// a frame before the driver falls back to the next tier.
const MAX_FELL_BEHIND_RESTARTS: u32 = 3;

/// Bounded command queue depth from connected viewers to one Session's [`Feed`].
const FEED_COMMAND_CAPACITY: usize = 64;

/// Bounded per-viewer mailbox depth for directed control messages from [`Feed`].
const VIEWER_MAILBOX_CAPACITY: usize = 64;

/// Per-viewer state shared via the `viewers` watch channel.
#[derive(Clone)]
struct ActiveViewer {
    screen: LiveViewScreen,
    holder: Holder,
    mailbox: mpsc::Sender<LiveViewEngineMessage>,
}

/// The active viewers that watch one Session, by viewer connection ID.
type Viewers = BTreeMap<u64, ActiveViewer>;

/// A Daemon's Live view; clones are the same one.
#[derive(Clone)]
pub(crate) struct LiveView(Arc<Inner>);

struct Inner {
    sessions: Arc<[Arc<dyn WatchedSessions>]>,
    webrtc: OnceLock<Arc<dyn WebRtcPeerFactory>>,
    owner: TaskOwner,
    clock: Clock,
    settings: Option<crate::settings::Settings>,
    audit: Arc<OnceLock<AuditLog>>,
    watches: Mutex<Watches>,
    grants: Grants,
}

impl Inner {
    fn start_within(&self) -> Duration {
        self.settings.as_ref().map_or_else(
            || crate::waits::Waits::catalog_defaults().live_view_start_within,
            |settings| settings.waits_now().live_view_start_within,
        )
    }

    fn webrtc_connect_timeout(&self) -> Duration {
        self.settings.as_ref().map_or_else(
            || crate::waits::Waits::catalog_defaults().live_view_webrtc_connect_timeout,
            |settings| settings.waits_now().live_view_webrtc_connect_timeout,
        )
    }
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

    fn contains(&self, session: &SessionId) -> bool {
        self.open.contains_key(session)
    }

    fn admit_existing(
        &self,
        session: &SessionId,
        viewer: u64,
        screen: LiveViewScreen,
        limit: u64,
        person: String,
    ) -> Option<Result<Viewing, NotWatched>> {
        let watch = self.open.get(session)?;
        let (mailbox_tx, mailbox_rx) = mpsc::channel(VIEWER_MAILBOX_CAPACITY);
        let active = ActiveViewer {
            screen,
            holder: Holder::new(viewer, person.clone()),
            mailbox: mailbox_tx,
        };
        let mut admitted = false;
        watch.viewers.send_if_modified(|viewers| {
            admitted = u64::try_from(viewers.len()).is_ok_and(|viewers| viewers < limit);
            if admitted {
                viewers.insert(viewer, active.clone());
            }
            admitted
        });
        Some(if admitted {
            Ok(Viewing::new(viewer, person, watch, mailbox_rx))
        } else {
            Err(NotWatched::ViewerLimit)
        })
    }

    fn insert(&mut self, session: SessionId, watch: Watch) {
        self.open.insert(session, watch);
    }

    fn retire_if_unused(&mut self, session: &SessionId) -> bool {
        let still_viewed = self
            .open
            .get(session)
            .is_some_and(|watch| !watch.viewers.borrow().is_empty());
        if !still_viewed {
            self.open.remove(session);
        }
        !still_viewed
    }

    fn remove_feed(&mut self, session: &SessionId, feed: u64) {
        if self
            .open
            .get(session)
            .is_some_and(|watch| watch.feed == feed)
        {
            self.open.remove(session);
        }
    }
}

/// Commands routed from viewer channels to the single per-Session [`Feed`]
/// actor that owns the control lock (ADR 0128).
enum FeedCommand {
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
    commands: mpsc::Sender<FeedCommand>,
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
    jpeg: OnceLock<Option<Vec<u8>>>,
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
            jpeg: OnceLock::new(),
        }
    }

    /// Whether this frame belongs to `page`.
    fn is_for(&self, page: Option<&PageId>) -> bool {
        page == Some(&self.page)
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

    /// Its raw JPEG bytes, decoded from base64 on demand only when a WebRTC
    /// viewer encodes the frame (zero cost for JPEG-only viewers).
    pub(super) fn jpeg_bytes(&self) -> Option<&[u8]> {
        self.jpeg
            .get_or_init(|| match &self.message {
                LiveViewEngineMessage::Frame { data, .. } => {
                    data_encoding::BASE64.decode(data.as_bytes()).ok()
                }
                _ => None,
            })
            .as_deref()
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
    /// The Live view of `sessions`, its feeds tasks of an owner under `owner`,
    /// whose panic ends what they feed and not the engine (ADR 0148), deriving
    /// capture start/stop timeouts from `settings` (`timeout.launch`, ADR 0059).
    pub(crate) fn with_settings(
        sessions: Arc<[Arc<dyn WatchedSessions>]>,
        owner: &TaskOwner,
        clock: Clock,
        settings: Option<crate::settings::Settings>,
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
            webrtc: OnceLock::new(),
            owner: live_owner,
            clock,
            settings,
            audit,
            watches,
            grants,
        }))
    }

    /// Attaches the executable's WebRTC peer factory (`goodfetch-live-view`,
    /// ADRs 0031, 0087 and 0130). Linked SDK engines pass `None`.
    pub(crate) fn with_webrtc(self, webrtc: Option<Arc<dyn WebRtcPeerFactory>>) -> Self {
        if let Some(factory) = webrtc {
            let _ = self.0.webrtc.set(factory);
        }
        self
    }

    /// The configured WebRTC peer factory, if this engine composition includes
    /// `goodfetch-live-view`.
    pub(super) fn webrtc_factory(&self) -> Option<Arc<dyn WebRtcPeerFactory>> {
        self.0.webrtc.get().cloned()
    }

    /// A [`TaskStarter`] under this Live view's owner, used by WebRTC peers to
    /// run their single-threaded VP8 encoder actors through `tasks` (ADR 0060).
    pub(super) fn task_starter(&self) -> TaskStarter {
        (*self.0.owner).clone()
    }

    /// Derived WebRTC ICE+DTLS connection timeout (ADR 0059).
    pub(super) fn webrtc_connect_timeout(&self) -> Duration {
        self.0.webrtc_connect_timeout()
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
        if self.0.watches().contains(session) {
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
        if let Some(admitted) =
            watches.admit_existing(session, viewer, screen, limit, person.clone())
        {
            return admitted;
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
        let (commands_tx, commands_rx) = mpsc::channel(FEED_COMMAND_CAPACITY);
        let (mailbox_tx, mailbox_rx) = mpsc::channel(VIEWER_MAILBOX_CAPACITY);
        let holder = Holder::new(viewer, person.clone());
        let active = ActiveViewer {
            screen,
            holder: holder.clone(),
            mailbox: mailbox_tx.clone(),
        };
        let (viewers, watching) = watch::channel(Viewers::from([(viewer, active)]));
        let watch = Watch {
            feed: watches.next_number(),
            viewers: Arc::new(viewers),
            showing: shown,
            pause_responder: found.pause_responder.clone(),
            commands: commands_tx,
        };
        let viewing = Viewing::new(viewer, person, &watch, mailbox_rx);
        let mailboxes = BTreeMap::from([(viewer, (holder, mailbox_tx))]);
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
        watches.insert(session.clone(), watch);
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
        self.inner.watches().retire_if_unused(&self.session)
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let Some(mut watches) = self.inner.watches.lock_on_drop() else {
            return;
        };
        watches.remove_feed(&self.session, self.feed);
    }
}

mod feed;
use feed::Feed;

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
    commands: mpsc::Sender<FeedCommand>,
    mailbox: mpsc::Receiver<LiveViewEngineMessage>,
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
        mailbox: mpsc::Receiver<LiveViewEngineMessage>,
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
            .await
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
            .await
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
            let Some(entry) = viewers.get_mut(&self.viewer) else {
                return false;
            };
            if entry.screen == screen {
                false
            } else {
                entry.screen = screen;
                true
            }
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

    /// Returns the newest published frame whose number is greater than `after`
    /// without mutating JPEG acknowledgement tracking (used by WebRTC video
    /// output).
    pub(super) fn newest_frame_after(&self, after: u64) -> Option<Arc<Frame>> {
        self.showing
            .borrow()
            .frame
            .clone()
            .filter(|frame| frame.number > after)
    }

    /// Clears JPEG acknowledgement state when a viewer falls back from WebRTC
    /// to JPEG so the newest captured frame is delivered immediately over the
    /// channel.
    pub(super) fn resume_jpeg_fallback(&mut self) {
        self.unacknowledged = false;
        self.sent = 0;
    }
}

impl Drop for Viewing {
    fn drop(&mut self) {
        self.viewers
            .send_if_modified(|viewers| viewers.remove(&self.viewer).is_some());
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
