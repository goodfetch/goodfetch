//! What the page crate gives the engine's Live view (ADRs 0031 and 0149):
//! each open Session's tabs, as [`WatchedTabs`] follows them, and its
//! `screencast` tier, the browser's own screencast of the shown page
//! ([`Screencast`]). Chromium sends each frame already encoded, as JPEG in
//! base64, and it goes to viewers as it came: nothing here decodes,
//! encodes or writes a frame. The tier reaches its page through one narrow
//! seam, [`ScreencastPage`], which a page's driver fills.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::sync::{Mutex, MutexGuard};

use goodfetch_cdp::generated::input::{
    DispatchKeyEventParams, DispatchKeyEventType, DispatchMouseEventParams, DispatchMouseEventType,
    DispatchTouchEventParams, DispatchTouchEventType, ImeSetCompositionParams, InsertTextParams,
    MouseButton, TouchPoint,
};
use goodfetch_cdp::generated::page::{
    BringToFrontParams, ScreencastFrameAckParams, ScreencastFrameEvent, StartScreencastFormat,
    StartScreencastParams, StopScreencastParams,
};
use goodfetch_cdp::{Failure, Refusal, Subscription, SubscriptionEnd};
use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::live_view::{
    ControlTimings, Diagnosis, FrameSize, FrameSource, HandBackOutcome, LiveViewControlObserver,
    LiveViewInputDispatcher, LiveViewPauseResponder, SourceFrame, WatchFailure, WatchedPause,
    WatchedSession, WatchedSessions, Watching,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::live_view::{
    LiveViewInput, LiveViewModifier, LiveViewPauseAnswer, LiveViewPress, LiveViewTier,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;
use tokio::sync::watch;

use super::driver::PageDriver;
use super::trace_capture::LatestFrame;

/// The JPEG quality a screencast's frames are asked at: the one Chromium's
/// developer tools ask.
const QUALITY: i64 = 80;

/// Locks `mutex`, panicking and ending its owner if an earlier panic
/// interrupted its state (ADR 0148).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

/// What a screencast needs of its page: its events, the screencast's
/// commands on it, and Live view input dispatch.
pub(crate) trait ScreencastPage: Send + Sync {
    /// The page's events from now on.
    fn events(&self) -> Subscription;

    /// Sends `command` on the page.
    ///
    /// # Errors
    ///
    /// Why the browser did not take it.
    fn send(&self, command: ScreencastCommand) -> Watching<'_, Result<(), Failure>>;

    /// Dispatches one Live view input event as an ordinary CDP command (C1).
    ///
    /// # Errors
    ///
    /// Why the browser did not take it.
    fn dispatch_input(&self, _input: LiveViewInput) -> Watching<'_, Result<(), Failure>> {
        Box::pin(async { Ok(()) })
    }
}

/// A screencast's command.
pub(crate) enum ScreencastCommand {
    /// `Page.startScreencast`.
    Start(StartScreencastParams),
    /// `Page.screencastFrameAck` of the frame this numbers.
    Acknowledge(i64),
    /// `Page.stopScreencast`.
    Stop,
}

impl PageDriver {
    /// Brings this page's real headful browser window to the front via
    /// `Page.bringToFront` (ADR 0031, `window` tier).
    pub(crate) async fn bring_to_front(&self) -> Result<(), CallError> {
        self.command(&BringToFrontParams {})
            .await
            .map(drop)
            .map_err(|failure| {
                CallError::protocol(ProtocolFailure::InternalError, failure.to_string())
            })
    }

    /// Sends one screencast lifecycle command on the page.
    pub(crate) fn send_screencast(
        &self,
        command: ScreencastCommand,
    ) -> Watching<'_, Result<(), Failure>> {
        Box::pin(async move {
            match command {
                ScreencastCommand::Start(params) => self.command(&params).await.map(drop),
                ScreencastCommand::Acknowledge(session_id) => {
                    self.work().count(Row::LiveViewAcknowledgements);
                    self.command(&ScreencastFrameAckParams { session_id })
                        .await
                        .map(drop)
                }
                ScreencastCommand::Stop => self.command(&StopScreencastParams {}).await.map(drop),
            }
        })
    }

    /// Dispatches one Live view holder input event as an ordinary CDP command
    /// (C1) while holding the page's [`GestureOrder`](crate::gesture_order::GestureOrder)
    /// turn (ADR 0151, #1960).
    pub(crate) fn dispatch_input_in_turn<'a>(
        &'a self,
        _turn: &'a crate::gesture_order::GestureTurn,
        input: LiveViewInput,
    ) -> Watching<'a, Result<(), Failure>> {
        Box::pin(async move {
            match InputCdpCommand::from_input(input) {
                InputCdpCommand::Mouse(params) => self.command(&params).await.map(drop),
                InputCdpCommand::Key(params) => self.command(&params).await.map(drop),
                InputCdpCommand::InsertText(params) => self.command(&params).await.map(drop),
                InputCdpCommand::ImeSetComposition(params) => self.command(&params).await.map(drop),
                InputCdpCommand::Touch(params) => self.command(&params).await.map(drop),
            }
        })
    }
}

type HolderTurnFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = Option<crate::gesture_order::GestureTurn>> + Send>,
>;
type HolderTurnFn = Arc<dyn Fn() -> HolderTurnFuture + Send + Sync>;

/// Acquires a page's [`GestureTurn`](crate::gesture_order::GestureTurn) for
/// Live view holder input, waiting for any stopping Automation Gesture to
/// drain first (ADR 0151, #1960).
pub(crate) struct HolderTurnAcquirer(HolderTurnFn);

impl HolderTurnAcquirer {
    /// Wraps an async closure that waits for stopping calls to drain and then
    /// acquires the page's [`GestureTurn`](crate::gesture_order::GestureTurn).
    pub(crate) fn new<F, Fut>(acquire: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Option<crate::gesture_order::GestureTurn>>
            + Send
            + 'static,
    {
        Self(Arc::new(move || Box::pin(acquire())))
    }

    async fn acquire(&self) -> Option<crate::gesture_order::GestureTurn> {
        (self.0)().await
    }
}

/// A [`ScreencastPage`] backed by a [`PageDriver`] whose Live view input
/// events always acquire the page's [`GestureOrder`](crate::gesture_order::GestureOrder)
/// turn via [`HolderTurnAcquirer`] before sending any `Input.*` CDP command
/// (ADR 0151, #1960).
pub(crate) struct OrderedScreencastPage {
    driver: PageDriver,
    order: HolderTurnAcquirer,
}

impl OrderedScreencastPage {
    /// Pairs `driver` with `order` so holder input cannot interleave with an
    /// Automation Gesture.
    pub(crate) fn new(driver: PageDriver, order: HolderTurnAcquirer) -> Self {
        Self { driver, order }
    }
}

impl ScreencastPage for OrderedScreencastPage {
    fn events(&self) -> Subscription {
        self.driver.events()
    }

    fn send(&self, command: ScreencastCommand) -> Watching<'_, Result<(), Failure>> {
        self.driver.send_screencast(command)
    }

    fn dispatch_input(&self, input: LiveViewInput) -> Watching<'_, Result<(), Failure>> {
        Box::pin(async move {
            let Some(turn) = self.order.acquire().await else {
                return Ok(());
            };
            self.driver.dispatch_input_in_turn(&turn, input).await
        })
    }
}

/// The single CDP command a [`LiveViewInput`] translates to (ADR 0140, C1:
/// each input is one ordinary command).
#[derive(Debug)]
pub(super) enum InputCdpCommand {
    Mouse(DispatchMouseEventParams),
    Key(DispatchKeyEventParams),
    InsertText(InsertTextParams),
    ImeSetComposition(ImeSetCompositionParams),
    Touch(DispatchTouchEventParams),
}

impl InputCdpCommand {
    pub(super) fn from_input(input: LiveViewInput) -> Self {
        match input {
            LiveViewInput::Pointer {
                press,
                x,
                y,
                button,
                click,
                modifiers,
            } => Self::Mouse(pointer_event_params(press, x, y, button, click, &modifiers)),
            LiveViewInput::Wheel {
                x,
                y,
                delta_x,
                delta_y,
            } => Self::Mouse(wheel_event_params(x, y, delta_x, delta_y)),
            LiveViewInput::Key {
                press,
                code,
                key,
                modifiers,
            } => Self::Key(key_event_params(press, code, key, &modifiers)),
            LiveViewInput::Composition { text, ended } => {
                if ended {
                    Self::InsertText(InsertTextParams { text })
                } else {
                    let len = i64::try_from(text.encode_utf16().count()).unwrap_or(i64::MAX);
                    Self::ImeSetComposition(ImeSetCompositionParams {
                        text,
                        selection_start: len,
                        selection_end: len,
                        replacement_start: None,
                        replacement_end: None,
                    })
                }
            }
            LiveViewInput::Touch { press, points } => {
                Self::Touch(touch_event_params(press, points))
            }
        }
    }
}

fn pointer_event_params(
    press: LiveViewPress,
    x: f64,
    y: f64,
    button: Option<u8>,
    click: u32,
    modifiers: &[LiveViewModifier],
) -> DispatchMouseEventParams {
    let event_type = match press {
        LiveViewPress::Down => DispatchMouseEventType::MousePressed,
        LiveViewPress::Up => DispatchMouseEventType::MouseReleased,
        LiveViewPress::Move => DispatchMouseEventType::MouseMoved,
    };
    let button = match button {
        Some(0) => Some(MouseButton::Left),
        Some(1) => Some(MouseButton::Middle),
        Some(2) => Some(MouseButton::Right),
        Some(3) => Some(MouseButton::Back),
        Some(4) => Some(MouseButton::Forward),
        _ => Some(MouseButton::None),
    };
    DispatchMouseEventParams {
        r#type: event_type,
        x,
        y,
        modifiers: modifier_bits(modifiers),
        timestamp: None,
        button,
        buttons: None,
        click_count: (click > 0).then(|| i64::from(click)),
        force: None,
        tangential_pressure: None,
        tilt_x: None,
        tilt_y: None,
        twist: None,
        delta_x: None,
        delta_y: None,
        pointer_type: None,
    }
}

fn wheel_event_params(x: f64, y: f64, delta_x: f64, delta_y: f64) -> DispatchMouseEventParams {
    DispatchMouseEventParams {
        r#type: DispatchMouseEventType::MouseWheel,
        x,
        y,
        modifiers: None,
        timestamp: None,
        button: None,
        buttons: None,
        click_count: None,
        force: None,
        tangential_pressure: None,
        tilt_x: None,
        tilt_y: None,
        twist: None,
        delta_x: Some(delta_x),
        delta_y: Some(delta_y),
        pointer_type: None,
    }
}

fn key_event_params(
    press: LiveViewPress,
    code: String,
    key: String,
    modifiers: &[LiveViewModifier],
) -> DispatchKeyEventParams {
    let has_meta = modifiers.contains(&LiveViewModifier::Meta);
    let has_ctrl = modifiers.contains(&LiveViewModifier::Control);
    let has_alt = modifiers.contains(&LiveViewModifier::Alt);
    // Shortcuts (Meta+key or Control+key without AltGr) never emit character text,
    // while AltGr (Control+Alt on Windows/Linux) and macOS Option accents keep their text.
    let shortcut = has_meta || (has_ctrl && !has_alt);
    let text = if press == LiveViewPress::Down && !shortcut {
        if key == "Enter" {
            Some("\r".to_owned())
        } else if is_printable_key(&key) {
            Some(key.clone())
        } else {
            None
        }
    } else {
        None
    };
    let event_type = match press {
        LiveViewPress::Down if text.is_some() => DispatchKeyEventType::KeyDown,
        LiveViewPress::Down | LiveViewPress::Move => DispatchKeyEventType::RawKeyDown,
        LiveViewPress::Up => DispatchKeyEventType::KeyUp,
    };
    let virtual_code = virtual_key_code(&key, &code);
    DispatchKeyEventParams {
        r#type: event_type,
        modifiers: modifier_bits(modifiers),
        timestamp: None,
        unmodified_text: text.clone(),
        text,
        key_identifier: None,
        code: (!code.is_empty()).then_some(code),
        key: Some(key),
        windows_virtual_key_code: virtual_code,
        native_virtual_key_code: virtual_code,
        auto_repeat: None,
        is_keypad: None,
        is_system_key: None,
        location: None,
        commands: None,
    }
}

fn touch_event_params(
    press: LiveViewPress,
    points: Vec<goodfetch_protocol::live_view::LiveViewPoint>,
) -> DispatchTouchEventParams {
    let event_type = match press {
        LiveViewPress::Down => DispatchTouchEventType::TouchStart,
        LiveViewPress::Up => DispatchTouchEventType::TouchEnd,
        LiveViewPress::Move => DispatchTouchEventType::TouchMove,
    };
    let touch_points = points
        .into_iter()
        .map(|pt| TouchPoint {
            x: pt.x,
            y: pt.y,
            radius_x: None,
            radius_y: None,
            rotation_angle: None,
            force: None,
            tangential_pressure: None,
            tilt_x: None,
            tilt_y: None,
            twist: None,
            id: Some(f64::from(pt.id)),
        })
        .collect();
    DispatchTouchEventParams {
        r#type: event_type,
        touch_points,
        modifiers: None,
        timestamp: None,
    }
}

/// Whether `key` is a single printable character (`KeyboardEvent.key` for
/// printable keys, excluding named keys like `"Dead"`, `"Enter"`, `"Shift"`
/// and ASCII control characters).
fn is_printable_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    chars.next().is_none() && !first.is_control()
}

/// Windows virtual key code for editing, navigation, modifier and ASCII keys
/// so Blink handles Backspace, Delete, Tab, Enter, Arrows and Escape cleanly.
fn virtual_key_code(key: &str, code: &str) -> Option<i64> {
    let named = match key {
        "Backspace" => Some(8),
        "Tab" => Some(9),
        "Enter" => Some(13),
        "Shift" => Some(16),
        "Control" => Some(17),
        "Alt" | "AltGraph" => Some(18),
        "Escape" => Some(27),
        " " => Some(32),
        "PageUp" => Some(33),
        "PageDown" => Some(34),
        "End" => Some(35),
        "Home" => Some(36),
        "ArrowLeft" => Some(37),
        "ArrowUp" => Some(38),
        "ArrowRight" => Some(39),
        "ArrowDown" => Some(40),
        "Insert" => Some(45),
        "Delete" => Some(46),
        "Meta" => Some(91),
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    if key.len() == 1
        && let Some(ch) = key.chars().next()
    {
        let upper = ch.to_ascii_uppercase();
        if upper.is_ascii_alphabetic() || ch.is_ascii_digit() {
            return Some(i64::from(u32::from(upper)));
        }
    }
    match code {
        "Backspace" => Some(8),
        "Tab" => Some(9),
        "Enter" | "NumpadEnter" => Some(13),
        "ShiftLeft" | "ShiftRight" => Some(16),
        "ControlLeft" | "ControlRight" => Some(17),
        "AltLeft" | "AltRight" => Some(18),
        "Escape" => Some(27),
        "Space" => Some(32),
        _ => None,
    }
}

fn modifier_bits(modifiers: &[LiveViewModifier]) -> Option<i64> {
    let mut bits = 0_i64;
    for modifier in modifiers {
        bits |= match modifier {
            LiveViewModifier::Alt => 1,
            LiveViewModifier::Control => 2,
            LiveViewModifier::Meta => 4,
            LiveViewModifier::Shift => 8,
        };
    }
    (bits != 0).then_some(bits)
}

/// Delivers a Live view viewer's pause answer or "Hand back" for a Session to
/// the active Human pause waiting on it (ADRs 0031, 0092 and 0113).
pub(crate) trait SessionPauseAnswering: Send + Sync {
    /// Answers the Human pause currently waiting on `session`.
    fn answer_session<'a>(
        &'a self,
        session: &'a SessionId,
        answer: LiveViewPauseAnswer,
        person: String,
    ) -> Watching<'a, Result<(), CallError>>;

    /// Delivers "Hand back" from `person` to the Human pause currently waiting
    /// on `session`, running its `until` check and Page check first.
    fn hand_back_session<'a>(
        &'a self,
        session: &'a SessionId,
        person: String,
        require_condition_or_page_check: bool,
    ) -> Watching<'a, HandBackOutcome>;
}

/// Per-Session adapter turning [`SessionPauseAnswering`] into the engine's
/// [`LiveViewPauseResponder`].
struct SessionPauseAdapter {
    session: SessionId,
    answering: Arc<dyn SessionPauseAnswering>,
}

impl LiveViewPauseResponder for SessionPauseAdapter {
    fn answer(
        &self,
        answer: LiveViewPauseAnswer,
        person: String,
    ) -> Watching<'_, Result<(), CallError>> {
        self.answering.answer_session(&self.session, answer, person)
    }

    fn hand_back(
        &self,
        person: String,
        require_condition_or_page_check: bool,
    ) -> Watching<'_, HandBackOutcome> {
        self.answering
            .hand_back_session(&self.session, person, require_condition_or_page_check)
    }
}

/// Per-Session adapter turning [`WatchedTabs`] into the engine's
/// [`LiveViewInputDispatcher`].
struct SessionInputAdapter {
    session: SessionId,
    tabs: WatchedTabs,
}

impl LiveViewInputDispatcher for SessionInputAdapter {
    fn dispatch<'a>(
        &'a self,
        page: &'a PageId,
        input: LiveViewInput,
    ) -> Watching<'a, Result<(), CallError>> {
        Box::pin(async move {
            let Some((target, _)) = self.tabs.page(&self.session, page) else {
                return Ok(());
            };
            target.dispatch_input(input).await.map_err(|failure| {
                CallError::protocol(ProtocolFailure::InternalError, failure.to_string())
            })
        })
    }
}

/// Each open Session's tabs, oldest first, and the page of each, which the
/// Sessions change as their pages open and close: a Session's entry leaves
/// once it closed, which ends every watch of it.
#[derive(Clone, Default)]
pub(crate) struct WatchedTabs {
    sessions: Arc<Mutex<BTreeMap<SessionId, Tabs>>>,
    pause_answering: Arc<Mutex<Option<Arc<dyn SessionPauseAnswering>>>>,
}

/// One open Session's tabs.
struct Tabs {
    /// Its tabs, oldest first, as its watchers read them.
    shown: watch::Sender<Vec<PageId>>,
    /// The Human pause currently waiting on this Session, if any.
    pause: watch::Sender<Option<WatchedPause>>,
    /// The page of each, alongside its latest screencast frame slot shared
    /// with Timeline capture so watched tabs avoid duplicate screenshots.
    pages: BTreeMap<PageId, (Arc<dyn ScreencastPage>, LatestFrame)>,
    /// Its Run ID, if known.
    run_id: Option<RunId>,
    /// Its Session/Run-resolved Live view control lock timings, if known.
    control_timings: Option<ControlTimings>,
    /// Observes Live view control ownership changes for this Session.
    control_observer: Option<Arc<dyn LiveViewControlObserver>>,
    /// The Run's trace writer so control takeovers and hand-backs are recorded
    /// in the Run trace (respecting `trace.keep: never`, ADR 0151).
    run_trace: Option<goodfetch_engine::run_trace::RunTrace>,
    /// Active Human pause IDs on pages of this Session, counted for
    /// `SessionControlState::pauses`.
    active_pauses: BTreeSet<String>,
}

impl WatchedTabs {
    /// Wires the pause-answering delegate used by Live view channels to answer
    /// a waiting Human pause on any watched Session.
    pub(crate) fn set_pause_answering(&self, answering: Arc<dyn SessionPauseAnswering>) {
        *lock(&self.pause_answering) = Some(answering);
    }

    /// The Session `session` opened, with its Run ID, resolved control-lock
    /// timings, control-ownership observer, and Run trace.
    pub(crate) fn session_opened_with(
        &self,
        session: &SessionId,
        run_id: Option<RunId>,
        control_timings: Option<ControlTimings>,
        control_observer: Option<Arc<dyn LiveViewControlObserver>>,
        run_trace: Option<goodfetch_engine::run_trace::RunTrace>,
    ) {
        lock(&self.sessions)
            .entry(session.clone())
            .or_insert_with(|| Tabs {
                shown: watch::Sender::new(Vec::new()),
                pause: watch::Sender::new(None),
                pages: BTreeMap::new(),
                run_id,
                control_timings,
                control_observer,
                run_trace,
                active_pauses: BTreeSet::new(),
            });
    }

    /// The Session `session` closed, or never opened: its watchers see it
    /// gone.
    pub(crate) fn session_closed(&self, session: &SessionId) {
        lock(&self.sessions).remove(session);
    }

    /// The Session `session` opened the tab `page`.
    pub(crate) fn page_opened(
        &self,
        session: &SessionId,
        page: &PageId,
        screencast: Arc<dyn ScreencastPage>,
        latest: LatestFrame,
    ) {
        if let Some(tabs) = lock(&self.sessions).get_mut(session) {
            tabs.pages.insert(page.clone(), (screencast, latest));
            tabs.shown.send_modify(|shown| shown.push(page.clone()));
        }
    }

    /// The tab `page` of the Session `session` closed, or crashed.
    pub(crate) fn page_closed(&self, session: &SessionId, page: &PageId) {
        if let Some(tabs) = lock(&self.sessions).get_mut(session)
            && let Some((_, latest)) = tabs.pages.remove(page)
        {
            latest.clear();
            tabs.shown
                .send_modify(|shown| shown.retain(|open| open != page));
        }
    }

    /// Announces that a Human pause started on `session`.
    pub(crate) fn pause_started(&self, session: &SessionId, pause: WatchedPause) {
        let notify = {
            let mut sessions = lock(&self.sessions);
            sessions.get_mut(session).map(|tabs| {
                tabs.active_pauses.insert(pause.id.clone());
                let count = tabs.active_pauses.len() as u64;
                tabs.pause.send_replace(Some(pause));
                (tabs.control_observer.clone(), count)
            })
        };
        if let Some((Some(observer), count)) = notify {
            observer.pauses_changed(count);
        }
    }

    /// Clears the active Human pause on `session` if its ID matches `pause_id`.
    pub(crate) fn pause_ended(&self, session: &SessionId, pause_id: &str) {
        let notify = {
            let mut sessions = lock(&self.sessions);
            sessions.get_mut(session).and_then(|tabs| {
                let removed = tabs.active_pauses.remove(pause_id);
                let count = tabs.active_pauses.len() as u64;
                tabs.pause.send_if_modified(|current| {
                    if current.as_ref().is_some_and(|p| p.id == pause_id) {
                        *current = None;
                        true
                    } else {
                        false
                    }
                });
                removed.then_some((tabs.control_observer.clone(), count))
            })
        };
        if let Some((Some(observer), count)) = notify {
            observer.pauses_changed(count);
        }
    }

    /// The tab `page`, while the Session `session` holds it open.
    fn page(
        &self,
        session: &SessionId,
        page: &PageId,
    ) -> Option<(Arc<dyn ScreencastPage>, LatestFrame)> {
        lock(&self.sessions)
            .get(session)
            .and_then(|tabs| tabs.pages.get(page))
            .cloned()
    }
}

impl WatchedSessions for WatchedTabs {
    fn watch(&self, session: &SessionId) -> Option<WatchedSession> {
        let (tabs, pause, run_id, control_timings) = {
            let sessions = lock(&self.sessions);
            let entry = sessions.get(session)?;
            (
                entry.shown.subscribe(),
                entry.pause.subscribe(),
                entry.run_id.clone(),
                entry.control_timings,
            )
        };
        let pause_responder = lock(&self.pause_answering).clone().map(|answering| {
            Arc::new(SessionPauseAdapter {
                session: session.clone(),
                answering,
            }) as Arc<dyn LiveViewPauseResponder>
        });
        let input_dispatcher: Arc<dyn LiveViewInputDispatcher> = Arc::new(SessionInputAdapter {
            session: session.clone(),
            tabs: self.clone(),
        });
        Some(WatchedSession {
            tabs,
            sources: vec![Box::new(Screencast {
                tabs: self.clone(),
                session: session.clone(),
                capturing: None,
            })],
            pause,
            pause_responder,
            input_dispatcher: Some(input_dispatcher),
            control_timings,
            run_id,
        })
    }

    fn control_observer(&self, session: &SessionId) -> Option<Arc<dyn LiveViewControlObserver>> {
        lock(&self.sessions)
            .get(session)
            .and_then(|entry| entry.control_observer.clone())
    }

    fn run_trace(&self, session: &SessionId) -> Option<goodfetch_engine::run_trace::RunTrace> {
        lock(&self.sessions)
            .get(session)
            .and_then(|entry| entry.run_trace.clone())
    }
}

/// The `screencast` tier of one Session: the browser's own screencast of
/// its shown tab, one tab at a time.
struct Screencast {
    tabs: WatchedTabs,
    session: SessionId,
    capturing: Option<Capturing>,
}

/// The tab a [`Screencast`] captures.
struct Capturing {
    page: Arc<dyn ScreencastPage>,
    /// Shared slot fed with each screencast JPEG so Timeline capture reuses it.
    latest: LatestFrame,
    /// The tab's events, taken before its screencast starts so that no
    /// frame comes before them.
    events: Subscription,
    /// The frame taken and not yet acknowledged, kept so that a `next`
    /// dropped while it acknowledges loses no frame.
    taken: Option<ScreencastFrameEvent>,
}

impl Drop for Capturing {
    fn drop(&mut self) {
        self.latest.clear();
    }
}

impl FrameSource for Screencast {
    fn tier(&self) -> LiveViewTier {
        LiveViewTier::Screencast
    }

    fn start<'a>(
        &'a mut self,
        page: &'a PageId,
        size: FrameSize,
    ) -> Watching<'a, Result<(), WatchFailure>> {
        Box::pin(async move {
            let (page, latest) = self
                .tabs
                .page(&self.session, page)
                .ok_or(WatchFailure::PageGone)?;
            let capturing = self.capturing.insert(Capturing {
                events: page.events(),
                page,
                latest,
                taken: None,
            });
            capturing
                .page
                .send(ScreencastCommand::Start(StartScreencastParams {
                    format: Some(StartScreencastFormat::Jpeg),
                    quality: Some(QUALITY),
                    max_width: Some(i64::from(size.width)),
                    max_height: Some(i64::from(size.height)),
                    every_nth_frame: Some(1),
                    ..StartScreencastParams::default()
                }))
                .await
                .map_err(|failure| watch_failure(&failure))
        })
    }

    fn next(&mut self) -> Watching<'_, Result<SourceFrame, WatchFailure>> {
        Box::pin(async move {
            let capturing = self.capturing.as_mut().ok_or(WatchFailure::PageGone)?;
            let taken = if let Some(taken) = &capturing.taken {
                taken.session_id
            } else {
                let frame = next_frame(&mut capturing.events).await?;
                capturing.taken.insert(frame).session_id
            };
            capturing
                .page
                .send(ScreencastCommand::Acknowledge(taken))
                .await
                .map_err(|failure| watch_failure(&failure))?;
            let frame = capturing
                .taken
                .take()
                .expect("invariant: the frame acknowledged is still taken");
            if capturing.latest.is_active() {
                capturing.latest.record(Arc::from(frame.data.as_str()));
            }
            Ok(SourceFrame {
                width: frame.metadata.device_width,
                height: frame.metadata.device_height,
                data: frame.data,
            })
        })
    }

    fn stop(&mut self) -> Watching<'_, ()> {
        Box::pin(async move {
            if let Some(capturing) = self.capturing.take() {
                capturing.latest.clear();
                // A tab already gone stopped its screencast with it.
                if let Err(failure) = capturing.page.send(ScreencastCommand::Stop).await {
                    tracing::debug!(%failure, "a screencast did not stop");
                }
            }
        })
    }
}

/// The next frame among `events`.
///
/// # Errors
///
/// Why no more come: the tab or its browser is gone, or its events fell
/// behind.
async fn next_frame(events: &mut Subscription) -> Result<ScreencastFrameEvent, WatchFailure> {
    loop {
        let Some(event) = events.next().await else {
            return Err(events_ended(events.ended()));
        };
        if let Some(frame) = event.read::<ScreencastFrameEvent>() {
            return Ok(frame);
        }
    }
}

/// The [`WatchFailure`] a tab's events ending by `end` is: events fallen
/// behind pass, so the same page's capture starts again.
fn events_ended(end: Option<SubscriptionEnd>) -> WatchFailure {
    match end {
        Some(SubscriptionEnd::Detached) => WatchFailure::PageGone,
        Some(SubscriptionEnd::FellBehind) => WatchFailure::FellBehind,
        Some(SubscriptionEnd::Disconnected) | None => WatchFailure::BrowserGone,
    }
}

/// The [`WatchFailure`] a failed screencast command is: where a browser's
/// failure enters the Live view.
fn watch_failure(failure: &Failure) -> WatchFailure {
    match failure {
        Failure::Refused {
            refusal: Refusal::TargetGone,
            ..
        } => WatchFailure::PageGone,
        Failure::Refused { .. } | Failure::Withheld { .. } => {
            WatchFailure::CaptureRefused(Diagnosis::new(failure.to_string()))
        }
        Failure::TimedOut { .. } => WatchFailure::CaptureTimedOut,
        Failure::Disconnected => WatchFailure::BrowserGone,
        Failure::TooLarge { .. } | Failure::Unreadable { .. } => {
            WatchFailure::Unrecognized(Diagnosis::new(failure.to_string()))
        }
    }
}
