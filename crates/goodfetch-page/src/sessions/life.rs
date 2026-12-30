//! Where each Session and page is, kept through its table (`lifecycle`,
//! ADR 0128), and what that does to the calls on it. A call asks its
//! object's table first: a refused call raises the table's code, a call
//! that must wait waits for the state to change, and a served one runs
//! until it answers or its object ends under it. An object that ends
//! (closed, closed in the browser, crashed, its browser quit or crashed)
//! ends its calls in flight with the code its effect names, and a crash
//! leaves that code for every later call (spec #594's decision 3).
//!
//! A navigation holds the gesture order (P14; ADR 0085's note accepted by
//! the owner on 2026-10-28): its call (`Goto`) leaves the page
//! `Navigating` until its document commits or fails, and a gesture sent
//! meanwhile waits behind it, except while one of the page's requests
//! waits on a route handler, when the navigation gives up its turn so the
//! handler's own gestures run. A later navigation interrupts the pending
//! one, which the engine's navigation code raises `navigation_interrupted`
//! for (#698; P37, decision 15), and the page leaves `Navigating` once the
//! latest navigation ended.

mod ending;

pub(crate) use ending::Ending;
use ending::{Admitted, InFlight, ending, kept_end};

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::transition::{InvalidTransition, Refusal};
use goodfetch_protocol::connection::{CLOSED, CancelledBy, ClosedValue};
use goodfetch_protocol::page::{BrowserExit, PAGE_CRASHED, PageId, SessionId};
use tokio::sync::watch;

use super::lifecycle::{
    self, Attributes, Owner, PageEffect, PageEvent, PageState, SessionEffect, SessionEvent,
    SessionState,
};
use super::turn::SessionTurn;
use crate::cdp::driver::ENDING_KNOWN_WITHIN;
pub(super) use crate::errors::session_closed;
use crate::errors::{
    browser_crashed, cancelled, events_lost, invalid_transition, page_closed, page_memory_exceeded,
    renderer_crashed, stopped_by_person,
};
use crate::gesture_order::GestureStop;

/// How long a call that failed as its page went waits for the page's end
/// to be known, so it raises what ended the page rather than its own
/// command's failure: the driver's [`ENDING_KNOWN_WITHIN`], and a second
/// more for the Session's own tasks to take the end.
const ENDING_WAIT: Duration = Duration::from_secs(ENDING_KNOWN_WITHIN.as_secs() + 1);

/// One page's state. Clones share it.
#[derive(Clone)]
pub(crate) struct PageLife {
    shared: Arc<PageShared>,
}

struct PageShared {
    /// Its request now: each request it serves gets a Page ID and a lease
    /// check of its own (ADR 0146).
    request: watch::Sender<LifeRequest>,
    state: watch::Sender<PageState>,
    /// What its calls in flight raise once it ended under them, and its
    /// later calls after a crash or an end past its memory cap.
    ended: watch::Sender<Option<CallError>>,
    /// How many calls on it are in flight.
    calls: watch::Sender<usize>,
    /// Set once it was found past its memory cap.
    past_cap: OnceLock<()>,
    /// Set once its lease ended it, so its target closes.
    ended_by_lease: watch::Sender<bool>,
    /// Set once the program asked it to close running its `beforeunload`
    /// handlers, so its target's end is that close's.
    close_asked: OnceLock<()>,
    /// How many of its requests wait on a route handler now, while which a
    /// pending navigation gives up its turn.
    routed: watch::Receiver<usize>,
    /// The number of its latest navigation call, which alone leaves
    /// `Navigating` when it ends.
    navigation: watch::Sender<u64>,
    /// Attended Session turn coordinator (ADR 0151); `None` when
    /// `session.attended.enabled` is off so unattended pages do zero turn work.
    turn: Option<SessionTurn>,
}

/// The request a page serves now.
struct LifeRequest {
    page_id: PageId,
    /// Its lease check, a crawl handler's request's (ADR 0087); none on a
    /// page a program opens.
    lease: Option<Arc<dyn LeaseCheck>>,
}

impl PageLife {
    /// The page `page_id`, `Open`, under the lease check `lease` when its
    /// request is a crawl handler's, `routed` counting its requests that
    /// wait on a route handler, and `turn` attaching an Attended Session's
    /// [`SessionTurn`] when `session.attended.enabled` is enabled (`None` when off,
    /// zero overhead).
    pub(crate) fn new(
        page_id: PageId,
        lease: Option<Arc<dyn LeaseCheck>>,
        routed: watch::Receiver<usize>,
        turn: Option<SessionTurn>,
    ) -> Self {
        Self {
            shared: Arc::new(PageShared {
                request: watch::Sender::new(LifeRequest { page_id, lease }),
                state: watch::Sender::new(PageState::Open),
                ended: watch::Sender::new(None),
                calls: watch::Sender::new(0),
                past_cap: OnceLock::new(),
                ended_by_lease: watch::Sender::new(false),
                close_asked: OnceLock::new(),
                routed,
                navigation: watch::Sender::new(0),
                turn,
            }),
        }
    }

    /// The Page ID of the request it serves now.
    pub(crate) fn page_id(&self) -> PageId {
        self.shared.request.borrow().page_id.clone()
    }

    /// It serves its next request as `page_id` under the lease check
    /// `lease`, its earlier ID naming nothing after and its earlier lease
    /// ending it no more (ADR 0146).
    pub(crate) fn renamed(&self, page_id: PageId, lease: Option<Arc<dyn LeaseCheck>>) {
        self.shared
            .request
            .send_replace(LifeRequest { page_id, lease });
    }

    /// Whether it is `Open`: loaded or idle, with no navigation, pause or
    /// end under way.
    pub(crate) fn open(&self) -> bool {
        *self.shared.state.borrow() == PageState::Open
    }

    /// Applies a single lifecycle `event` to this page's state table.
    fn apply_event(&self, event: PageEvent) -> Result<PageEffect, CallError> {
        let mut outcome = None;
        self.shared.state.send_if_modified(|state| {
            let next = lifecycle::page(*state, event);
            let changed = match &next {
                Ok((to, _)) if to != state => {
                    *state = *to;
                    true
                }
                Ok(_) | Err(_) => false,
            };
            outcome = Some(next);
            changed
        });
        match outcome.expect("invariant: the table was asked") {
            Ok((_, effect)) => Ok(effect),
            Err(invalid) => Err(self.refused(invalid)),
        }
    }

    /// Transitions the page from `Open` to `Spare` when released back to its
    /// Session (ADR 0143, ADR 0146).
    pub(crate) fn release_to_spare(&self) -> Result<PageEffect, CallError> {
        let effect = self.apply_event(PageEvent::Release)?;
        self.shared.request.send_modify(|r| r.lease = None);
        Ok(effect)
    }

    /// Transitions a `Spare` page back to `Open` when its Session's next
    /// request takes it (ADR 0143, ADR 0146).
    pub(crate) fn reuse_from_spare(&self) -> Result<PageEffect, CallError> {
        self.apply_event(PageEvent::Reuse)
    }

    /// Waits until the page's lease ended it (`LeaseEnded`, P31), after
    /// which the engine closes its target.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the wait.
    pub(crate) async fn ended_by_lease(&self) {
        let mut ended = self.shared.ended_by_lease.subscribe();
        let _ = ended.wait_for(|ended| *ended).await;
    }

    /// `error`, which a call on the page failed with: once its request's
    /// lease check refuses, that is the lease's end, which moves the page
    /// to `Closing` (spec #594's P31, decision 13), its calls in flight
    /// raising `error` and its later ones `closed`.
    pub(crate) fn withheld(&self, error: CallError) -> CallError {
        let Some(lease) = self.shared.request.borrow().lease.clone() else {
            return error;
        };
        if lease.check().is_ok() {
            return error;
        }
        match self.end(&Ending::LeaseEnded(error.clone())) {
            Ok(PageEffect::Close) => {
                self.shared.ended_by_lease.send_replace(true);
            }
            Ok(_) => {}
            Err(refused) => tracing::error!(%refused, "a page's lease end was refused"),
        }
        error
    }

    /// Records that the program asked the page to close running its
    /// `beforeunload` handlers, before the close is sent: the page stays
    /// where it is, since a handler may keep it, and its target's end is
    /// then that close's.
    pub(crate) fn ask_to_close(&self) {
        let _ = self.shared.close_asked.set(());
    }

    /// Applies its target's end: the confirmation of the program's close
    /// (P8, then P29) once the program asked for one, else a close in the
    /// browser (P9). Answers the last effect, or `internal` for a pair only
    /// a bug sends.
    pub(crate) fn destroyed(&self) -> Result<PageEffect, CallError> {
        if self.shared.close_asked.get().is_some() {
            self.end(&Ending::Closed(ClosedValue::Page))?;
        }
        self.end(&Ending::Destroyed)
    }

    /// Whether a navigation call on the page is pending now.
    pub(crate) fn navigating(&self) -> bool {
        *self.shared.state.borrow() == PageState::Navigating
    }

    /// Whether the page is found past its memory cap for the first time:
    /// only the first finding ends it.
    pub(crate) fn past_cap(&self) -> bool {
        self.shared.past_cap.set(()).is_ok()
    }

    /// Whether the page's later calls raise what ended it again once it
    /// left: the Resource governor ended it past its memory cap
    /// (`page_memory_exceeded`), a panic of one of its owner's tasks closed
    /// it (`engine_panicked`), or the engine did once its reader fell behind
    /// (`page_events_lost`).
    pub(crate) fn keeps_its_end(&self) -> bool {
        self.shared.ended.borrow().as_ref().is_some_and(kept_end)
    }

    /// Waits until no call on the page is in flight: its safe point, where
    /// the Resource governor ends it (ADR 0040).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the wait.
    pub(crate) async fn idle(&self) {
        let mut calls = self.shared.calls.subscribe();
        let _ = calls.wait_for(|calls| *calls == 0).await;
    }

    /// What a later call on the crashed page raises: `page_crashed` again,
    /// as its crash did.
    pub(crate) fn crashed(&self) -> CallError {
        self.shared
            .ended
            .borrow()
            .clone()
            .unwrap_or_else(renderer_crashed)
    }

    /// Waits until the page ends with a terminal error (`call_cancelled`,
    /// `page_crashed`, `closed`, etc.), answering that error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting with no side effects.
    pub(crate) async fn wait_ended(&self) -> CallError {
        let mut ended = self.shared.ended.subscribe();
        match ending(&mut ended).await {
            Some(error) => error,
            None => page_closed(&self.page_id()),
        }
    }

    /// Waits until the page is `Closed` or `Crashed`, after which every
    /// event of its target is late.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the wait.
    pub(crate) async fn terminal(&self) {
        let mut state = self.shared.state.subscribe();
        let _ = state
            .wait_for(|state| matches!(state, PageState::Closed | PageState::Crashed))
            .await;
    }

    /// Runs `work`, a call on the page that its table names `event`, once
    /// the table serves it: it answers what `work` answers, or the code
    /// of what ended the page under it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future drops `work`.
    pub(crate) fn call<'a, T: 'a>(
        &'a self,
        event: PageEvent,
        work: impl Future<Output = Result<T, CallError>> + 'a,
    ) -> impl Future<Output = Result<T, CallError>> + 'a {
        self.call_for(event, false, work)
    }

    /// Pre-flight check for an Automation call (`Goto`): refuses with
    /// `session_control_held` before navigation side effects run when a person
    /// holds control of an Attended Session (zero work when `session.attended.enabled`
    /// is off).
    pub(crate) fn check_automation_turn(&self, acts_for_model: bool) -> Result<(), CallError> {
        let Some(turn) = &self.shared.turn else {
            return Ok(());
        };
        if matches!(
            *self.shared.state.borrow(),
            PageState::Closing | PageState::Closed | PageState::Crashed
        ) {
            return Ok(());
        }
        turn.check_automation_allowed(acts_for_model)
    }

    /// Like [`Self::call`], carrying whether the caller acts for a model so an
    /// Attended Session's `session_control_held` refusal redacts person
    /// identity (ADR 0151).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future drops `work` and releases any acquired automation
    /// turn slot.
    pub(crate) fn call_for<'a, T: 'a>(
        &'a self,
        event: PageEvent,
        acts_for_model: bool,
        work: impl Future<Output = Result<T, CallError>> + 'a,
    ) -> impl Future<Output = Result<T, CallError>> + 'a {
        self.run_call(event, acts_for_model, move |_| work)
    }

    /// Runs a [`PageEvent::Gesture`] call, handing it the Attended Session's
    /// [`GestureStop`] handle so it stops cleanly at its next Safe point when
    /// a person takes control (ADR 0151, #1960).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future drops `work` and releases the automation turn slot.
    pub(crate) fn call_gesture<'a, T: 'a, F>(
        &'a self,
        acts_for_model: bool,
        work: impl FnOnce(GestureStop) -> F + 'a,
    ) -> impl Future<Output = Result<T, CallError>> + 'a
    where
        F: Future<Output = Result<T, CallError>> + 'a,
    {
        self.run_call(PageEvent::Gesture, acts_for_model, work)
    }

    async fn run_call<T, F>(
        &self,
        event: PageEvent,
        acts_for_model: bool,
        work: impl FnOnce(GestureStop) -> F,
    ) -> Result<T, CallError>
    where
        F: Future<Output = Result<T, CallError>>,
    {
        let turn = (matches!(event, PageEvent::Gesture | PageEvent::Goto)
            && !matches!(
                *self.shared.state.borrow(),
                PageState::Closing | PageState::Closed | PageState::Crashed
            ))
        .then(|| self.shared.turn.as_ref())
        .flatten();
        let pre_stop = match turn {
            Some(turn) => turn.prepare_automation(acts_for_model)?,
            None => GestureStop::none(),
        };
        let _in_flight = InFlight::new(&self.shared.calls);
        let mut request = self.shared.request.subscribe();
        let admitted = if pre_stop.is_active() {
            Box::pin(self.admit_automation(event, &pre_stop)).await?
        } else {
            self.admit(event).await?
        };
        let mut navigated = match admitted {
            Admitted::Navigation(number) => Some(Navigated {
                life: self,
                number,
                committed: false,
            }),
            Admitted::Other | Admitted::Paused => None,
        };
        let _paused = matches!(admitted, Admitted::Paused).then(|| Paused { life: self });
        let (_gesture_turn, _nav_turn, stop) = if let Some(turn) = turn {
            if let Some(stopped) = pre_stop.stopped_person() {
                return Err(stopped_by_person(stopped.0));
            }
            match event {
                PageEvent::Gesture => {
                    let (guard, stop) = turn.enter_automation(acts_for_model)?;
                    (Some(guard), None, stop)
                }
                PageEvent::Goto => {
                    let guard = turn.enter_navigation(acts_for_model)?;
                    (None, Some(guard), GestureStop::none())
                }
                _ => (None, None, GestureStop::none()),
            }
        } else {
            (None, None, GestureStop::none())
        };
        let mut ended = self.shared.ended.subscribe();
        let mut work = std::pin::pin!(work(stop));
        tokio::select! {
            biased;
            answered = &mut work => match answered {
                Ok(answer) => {
                    if let Some(navigated) = &mut navigated {
                        navigated.committed = true;
                    }
                    Ok(answer)
                }
                Err(error) => Err(self.settled(error, &mut request).await),
            },
            Some(error) = ending(&mut ended) => Err(error),
        }
    }

    async fn admit_automation(
        &self,
        event: PageEvent,
        stop: &GestureStop,
    ) -> Result<Admitted, CallError> {
        tokio::select! {
            biased;
            person = stop.stopped() => Err(stopped_by_person(person)),
            admitted = self.admit(event) => admitted,
        }
    }

    /// Waits until the page's table serves `event`, and takes the state it
    /// names: a navigation call's own number when it is one, its page
    /// `Navigating` until the latest one ends. A gesture waits behind a
    /// pending navigation (P14), which gives up its turn while one of the
    /// page's requests waits on a route handler, so a handler's gesture
    /// never deadlocks the navigation whose request it answers (ADR 0085).
    async fn admit(&self, event: PageEvent) -> Result<Admitted, CallError> {
        let mut state = self.shared.state.subscribe();
        let mut routed = self.shared.routed.clone();
        // A count no route table holds any more never changes again.
        let mut routes_live = true;
        let mut waited = false;
        loop {
            state.borrow_and_update();
            let yielded = *routed.borrow_and_update() > 0;
            let mut asked = None;
            self.shared.state.send_if_modified(|now| {
                let outcome = match lifecycle::page(*now, event) {
                    Ok((next, PageEffect::Wait))
                        if yielded
                            && *now == PageState::Navigating
                            && event == PageEvent::Gesture =>
                    {
                        Ok((next, PageEffect::Serve))
                    }
                    outcome => outcome,
                };
                let admitted = matches!(
                    outcome,
                    Ok((
                        _,
                        PageEffect::Serve | PageEffect::Interrupt | PageEffect::Pause
                    ))
                );
                let token = match outcome {
                    Ok((_, PageEffect::Pause)) => Admitted::Paused,
                    Ok((_, PageEffect::Serve | PageEffect::Interrupt))
                        if event == PageEvent::Goto =>
                    {
                        self.shared.navigation.send_modify(|latest| *latest += 1);
                        Admitted::Navigation(*self.shared.navigation.borrow())
                    }
                    _ => Admitted::Other,
                };
                let before = *now;
                let changed = match outcome {
                    Ok((next, _)) if admitted && next != *now => {
                        *now = next;
                        true
                    }
                    Ok(_) | Err(_) => false,
                };
                asked = Some((before, outcome, token));
                changed
            });
            let (now, outcome, token) = asked.expect("invariant: the table was asked");
            match outcome {
                // A second navigation runs: the engine's navigation code
                // interrupts the pending one, which raises
                // `navigation_interrupted` (P37).
                Ok((_, PageEffect::Serve | PageEffect::Interrupt | PageEffect::Pause)) => {
                    return Ok(token);
                }
                Ok((_, PageEffect::Wait)) => {
                    waited = true;
                    tokio::select! {
                        _ = state.changed() => {}
                        changed = routed.changed(), if routes_live => routes_live = changed.is_ok(),
                    }
                }
                Ok((
                    _,
                    effect @ (PageEffect::Nothing
                    | PageEffect::Commit
                    | PageEffect::FailNavigation
                    | PageEffect::Judge
                    | PageEffect::Defer
                    | PageEffect::EndPause
                    | PageEffect::Close
                    | PageEffect::ClosedInBrowser
                    | PageEffect::Quit
                    | PageEffect::RendererCrash
                    | PageEffect::BrowserCrash
                    | PageEffect::Confirm
                    | PageEffect::CloseOvertaken
                    | PageEffect::Release
                    | PageEffect::Spare
                    | PageEffect::Reuse),
                )) => {
                    return Err(invalid_transition(
                        "page",
                        &format!("{now:?}"),
                        &format!("{event:?} (effect {effect:?})"),
                    ));
                }
                // A call that waited was in flight when its page ended: it
                // raises what ended the page (P8).
                Err(invalid) => {
                    let ended = waited.then(|| self.shared.ended.borrow().clone());
                    return Err(ended.flatten().unwrap_or_else(|| self.refused(invalid)));
                }
            }
        }
    }

    /// Its Human pause ended: leaves `Paused` for `Open` (`PauseEnded`),
    /// waking any waiting Gesture, navigation or second pause.
    fn pause_ended(&self) {
        self.shared.state.send_if_modified(|state| {
            if *state != PageState::Paused {
                return false;
            }
            match lifecycle::page(*state, PageEvent::PauseEnded) {
                Ok((next, _)) if next != *state => {
                    *state = next;
                    true
                }
                Ok(_) | Err(_) => false,
            }
        });
    }

    /// Its navigation call `number` ended, `committed` or not: once it is
    /// the latest, the page leaves `Navigating` (spec #594's `Committed`
    /// and `NavFailed`); a navigation a later one interrupted leaves it to
    /// that one.
    fn navigated(&self, number: u64, committed: bool) {
        if *self.shared.navigation.borrow() != number {
            return;
        }
        let event = if committed {
            PageEvent::Committed
        } else {
            PageEvent::NavFailed
        };
        self.shared.state.send_if_modified(|state| {
            if *state != PageState::Navigating || *self.shared.navigation.borrow() != number {
                return false;
            }
            match lifecycle::page(*state, event) {
                Ok((next, _)) if next != *state => {
                    *state = next;
                    true
                }
                Ok(_) | Err(_) => false,
            }
        });
    }

    /// What a call the table refused raises.
    fn refused(&self, invalid: InvalidTransition<PageState, PageEvent>) -> CallError {
        match invalid.refusal {
            Refusal::Program(code) if code == CLOSED.name => self
                .shared
                .ended
                .borrow()
                .clone()
                .filter(kept_end)
                .unwrap_or_else(|| page_closed(&self.page_id())),
            Refusal::Program(code) if code == PAGE_CRASHED.name => self
                .shared
                .ended
                .borrow()
                .clone()
                .unwrap_or_else(renderer_crashed),
            Refusal::Program(_) | Refusal::Internal => invalid_transition(
                "page",
                &format!("{:?}", invalid.state),
                &format!("{:?}", invalid.event),
            ),
        }
    }

    /// The code a call that failed with `error` raises: what ended its page,
    /// when the failure was the page going (`page_crashed` from the driver, or
    /// `closed` when the page's owner stopped concurrently with the page's
    /// ending) and its end is known in time. When the page moved to another
    /// request or became `Spare` while the call ran, `error` is returned
    /// without waiting for a later request's end or checking its lease.
    async fn settled(
        &self,
        error: CallError,
        request: &mut watch::Receiver<LifeRequest>,
    ) -> CallError {
        if matches!(request.has_changed(), Ok(true)) {
            return error;
        }
        if error.code() != PAGE_CRASHED.name && error.code() != CLOSED.name {
            return self.withheld(error);
        }
        let mut ended = self.shared.ended.subscribe();
        tokio::select! {
            biased;
            Ok(()) = request.changed() => error,
            waited = tokio::time::timeout(ENDING_WAIT, ending(&mut ended)) => {
                self.withheld(match waited {
                    Ok(Some(ending)) => ending,
                    Ok(None) | Err(_) => error,
                })
            }
        }
    }

    /// Applies `ending` to the page: its calls in flight raise what its
    /// effect names. Answers the effect, or `internal` for a pair only a bug
    /// sends.
    pub(crate) fn end(&self, ending: &Ending) -> Result<PageEffect, CallError> {
        let event = ending.event();
        let mut applied = None;
        self.shared.state.send_if_modified(|state| {
            let outcome = lifecycle::page(*state, event);
            let changed = match outcome {
                Ok((next, _)) if next != *state => {
                    *state = next;
                    true
                }
                Ok(_) | Err(_) => false,
            };
            applied = Some(outcome);
            changed
        });
        let effect = match applied.expect("invariant: the table was asked") {
            Ok((_, effect)) => effect,
            Err(invalid) => return Err(self.refused(invalid)),
        };
        let raised = match (effect, ending) {
            (PageEffect::Close, Ending::Closed(closed)) => {
                Some(cancelled(CancelledBy::Program, closed.clone()))
            }
            (
                PageEffect::Close,
                Ending::LeaseEnded(raised) | Ending::RunStopped(raised) | Ending::Panicked(raised),
            ) => Some(raised.clone()),
            (PageEffect::Close, Ending::MemoryExceeded { memory, limit }) => Some(
                page_memory_exceeded(&self.page_id(), *memory, limit.clone()),
            ),
            (PageEffect::Close, Ending::EventsLost) => Some(events_lost(&self.page_id())),
            (PageEffect::Close, _) => Some(cancelled(CancelledBy::Program, ClosedValue::Page)),
            (PageEffect::ClosedInBrowser, _) => {
                Some(cancelled(CancelledBy::Browser, ClosedValue::Page))
            }
            (PageEffect::Quit, _) => Some(cancelled(CancelledBy::Browser, ClosedValue::Browser)),
            (PageEffect::RendererCrash, _) => Some(renderer_crashed()),
            (PageEffect::BrowserCrash, Ending::BrowserCrash(exit)) => {
                Some(browser_crashed(exit.clone()))
            }
            (PageEffect::BrowserCrash, _) => Some(browser_crashed(None)),
            (
                PageEffect::Nothing
                | PageEffect::Serve
                | PageEffect::Wait
                | PageEffect::Commit
                | PageEffect::FailNavigation
                | PageEffect::Interrupt
                | PageEffect::Judge
                | PageEffect::Defer
                | PageEffect::Pause
                | PageEffect::EndPause
                | PageEffect::Confirm
                | PageEffect::CloseOvertaken
                | PageEffect::Release
                | PageEffect::Spare
                | PageEffect::Reuse,
                _,
            ) => None,
        };
        if let Some(raised) = raised {
            self.shared.ended.send_replace(Some(raised));
        }
        Ok(effect)
    }
}

/// A navigation call on a page, which leaves the page's `Navigating` state
/// once it ends, its future dropped included.
struct Navigated<'a> {
    life: &'a PageLife,
    number: u64,
    /// Whether its navigation answered.
    committed: bool,
}

impl Drop for Navigated<'_> {
    fn drop(&mut self) {
        self.life.navigated(self.number, self.committed);
    }
}

/// A Human pause on a page, which leaves `Paused` for `Open` once it ends,
/// its future dropped included.
struct Paused<'a> {
    life: &'a PageLife,
}

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        self.life.pause_ended();
    }
}

/// One Session's state. Clones share it.
#[derive(Clone)]
pub(crate) struct SessionLife {
    shared: Arc<SessionShared>,
}

struct SessionShared {
    session: SessionId,
    attributes: Attributes,
    state: watch::Sender<SessionState>,
    /// What its later calls raise once its browser crashed.
    crashed: OnceLock<CallError>,
    /// What the calls that waited on its open raise once the open failed.
    failed: OnceLock<CallError>,
    /// What its later calls raise once a panic of one of its owner's tasks
    /// closed it (ADR 0148).
    panicked: OnceLock<CallError>,
}

impl SessionLife {
    /// The Session `session` of `attributes`, in `state`.
    pub(crate) fn new(session: SessionId, attributes: Attributes, state: SessionState) -> Self {
        Self {
            shared: Arc::new(SessionShared {
                session,
                attributes,
                state: watch::Sender::new(state),
                crashed: OnceLock::new(),
                failed: OnceLock::new(),
                panicked: OnceLock::new(),
            }),
        }
    }

    /// A panic of one of its owner's tasks closes the Session: its later
    /// calls raise `error`, the panic's `engine_panicked`, in place of
    /// `closed`.
    pub(crate) fn panicked(&self, error: CallError) {
        let _ = self.shared.panicked.set(error);
    }

    /// Where the Session is.
    pub(crate) fn state(&self) -> SessionState {
        *self.shared.state.borrow()
    }

    /// Whether a crawl's Session pool opened the Session, which its Run's
    /// run file never records.
    pub(crate) fn pooled(&self) -> bool {
        self.shared.attributes.owner == Owner::Pool
    }

    /// Waits until the Session closes or crashes.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the wait.
    pub(crate) async fn ended(&self) {
        let mut state = self.shared.state.subscribe();
        let _ = state
            .wait_for(|state| {
                matches!(
                    state,
                    SessionState::Closing | SessionState::Closed | SessionState::Crashed
                )
            })
            .await;
    }

    /// Whether the Session's table serves a program call on it now, with
    /// no wait.
    pub(crate) fn serves(&self) -> bool {
        matches!(
            lifecycle::session(self.state(), SessionEvent::Call, self.shared.attributes),
            Ok((_, SessionEffect::Serve))
        )
    }

    /// Waits until the Session's table serves a program call on it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the wait.
    pub(crate) async fn call(&self) -> Result<(), CallError> {
        let mut state = self.shared.state.subscribe();
        let mut waited = false;
        loop {
            let now = *state.borrow_and_update();
            match lifecycle::session(now, SessionEvent::Call, self.shared.attributes) {
                Ok((_, SessionEffect::Serve)) => return Ok(()),
                Ok((_, SessionEffect::Wait)) => {
                    waited = true;
                    let _ = state.changed().await;
                }
                Ok((
                    _,
                    effect @ (SessionEffect::Nothing
                    | SessionEffect::Opened
                    | SessionEffect::FailOpen
                    | SessionEffect::AbandonOpen
                    | SessionEffect::CloseChildren
                    | SessionEffect::Lend
                    | SessionEffect::EndAttach
                    | SessionEffect::EndAttachAndClose
                    | SessionEffect::Quit
                    | SessionEffect::Crash
                    | SessionEffect::Suspend
                    | SessionEffect::EndAttachAndSuspend
                    | SessionEffect::Unreachable
                    | SessionEffect::Resume
                    | SessionEffect::Reopen
                    | SessionEffect::Release),
                )) => {
                    return Err(invalid_transition(
                        "session",
                        &format!("{now:?}"),
                        &format!("Call (effect {effect:?})"),
                    ));
                }
                Err(invalid) => return Err(self.refused(&invalid, waited)),
            }
        }
    }

    /// What a call on the Session that failed with `error` raises: once the
    /// Session ended under it, such as its browser lost while the call ran,
    /// the code its table gives a call now; else `error`. A call that
    /// failed as its browser went waits for the Session to take the loss,
    /// as a page's call does for its page's.
    pub(crate) async fn settled(&self, error: CallError) -> CallError {
        if error.code() == PAGE_CRASHED.name {
            let _ = tokio::time::timeout(ENDING_WAIT, self.ended()).await;
        }
        match self.state() {
            SessionState::Closing | SessionState::Closed | SessionState::Crashed => {
                self.call().await.err().unwrap_or(error)
            }
            SessionState::Opening
            | SessionState::Open
            | SessionState::Lent
            | SessionState::Offline(_) => error,
        }
    }

    /// What a call the table refused raises: one that `waited` on the
    /// Session's open raises what ended that open (S2, S3).
    fn refused(
        &self,
        invalid: &InvalidTransition<SessionState, SessionEvent>,
        waited: bool,
    ) -> CallError {
        match invalid.refusal {
            Refusal::Program(code) if code == CLOSED.name => self
                .shared
                .panicked
                .get()
                .cloned()
                .or_else(|| waited.then(|| self.shared.failed.get().cloned()).flatten())
                .unwrap_or_else(|| session_closed(&self.shared.session)),
            Refusal::Program(code) if code == PAGE_CRASHED.name => self
                .shared
                .crashed
                .get()
                .cloned()
                .unwrap_or_else(|| browser_crashed(None)),
            Refusal::Program(code)
                if code == goodfetch_protocol::page::lend::SESSION_RESERVED.name =>
            {
                CallError::new(
                    &goodfetch_protocol::page::lend::SESSION_RESERVED,
                    format!(
                        "session `{}` already has an open lending attach",
                        self.shared.session.0
                    ),
                    &goodfetch_protocol::page::lend::SessionReservedDetails {
                        session_id: self.shared.session.clone(),
                    },
                )
            }
            Refusal::Program(_) | Refusal::Internal => invalid_transition(
                "session",
                &format!("{:?}", invalid.state),
                &format!("{:?}", invalid.event),
            ),
        }
    }

    /// Applies `OpenFailed`: the calls that waited on the open raise
    /// `error`, the open's own code (spec #594's S2 and S20).
    pub(crate) fn open_failed(&self, error: CallError) -> Result<SessionEffect, CallError> {
        if self.state() == SessionState::Opening {
            let _ = self.shared.failed.set(error);
        }
        self.apply(SessionEvent::OpenFailed, None)
    }

    /// Applies `event` to the Session, `exit` saying how its browser exited
    /// when it crashed, and emits its new state as a `tracing` event (ADR
    /// 0060). Answers the effect, or the code of a refused event.
    pub(crate) fn apply(
        &self,
        event: SessionEvent,
        mut exit: Option<BrowserExit>,
    ) -> Result<SessionEffect, CallError> {
        let mut applied = None;
        self.shared.state.send_if_modified(|state| {
            let outcome = lifecycle::session(*state, event, self.shared.attributes);
            // What the calls waiting on it raise is set before they wake:
            // an abandoned open's `call_cancelled` (S3), a crash's
            // `page_crashed` with how its browser exited (S21).
            match outcome {
                Ok((_, SessionEffect::AbandonOpen)) => {
                    let _ = self
                        .shared
                        .failed
                        .set(cancelled(CancelledBy::Program, ClosedValue::Session));
                }
                Ok((_, SessionEffect::Crash)) => {
                    let _ = self.shared.crashed.set(browser_crashed(exit.take()));
                }
                Ok(_) | Err(_) => {}
            }
            let changed = match outcome {
                Ok((next, _)) if next != *state => {
                    tracing::info!(
                        target: "goodfetch::session",
                        session_id = %self.shared.session.0,
                        from = ?*state,
                        to = ?next,
                        ?event,
                        "a Session changed state"
                    );
                    *state = next;
                    true
                }
                Ok(_) | Err(_) => false,
            };
            applied = Some(outcome);
            changed
        });
        match applied.expect("invariant: the table was asked") {
            Ok((_, effect)) => Ok(effect),
            Err(invalid) => Err(self.refused(&invalid, false)),
        }
    }
}

#[cfg(test)]
mod tests;
