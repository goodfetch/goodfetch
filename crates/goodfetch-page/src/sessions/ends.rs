//! How a page's end, and its browser's, reaches its Session and its program
//! (spec #594; ADRs 0040 and 0113): each page is followed until it ends
//! without the engine closing its browser, each browser of the Run's pool
//! until it is lost, and what their end did is acted on.
//!
//! A browser that quit or crashed leaves its Run's pool at once, and every
//! Session seated in it takes the loss, one that holds no page included:
//! a quit ends it, a crash crashes it (S8, S9). A crash counts once in
//! Usage, a renderer's for its page and a browser's for the browser,
//! however many pages it held (ADR 0040's note on #731, accepted
//! 2026-10-28). A page's `crash` goes out once its crash is counted, so a
//! program that read it reads the count in its Run's Usage: a browser's
//! crash, counted by the first of its Sessions and pages to take it, is
//! waited on by every other.

use std::sync::Arc;

use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::outcome::record_outcome;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_protocol::connection::{ClosedValue, ENGINE_PANICKED};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::events::{PAGE_CLOSE, PAGE_CRASH, PAGE_EVENTS_LOST, PageEventName};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::usage::PAGE_CRASHES;
use tokio::sync::mpsc;
use tracing::Instrument as _;

use super::life::Ending;
use super::lifecycle::{PageEffect, SessionEffect, SessionEvent};
use super::{OpenPage, PageLife, Session, Sessions};
use crate::browser_run::BrowserRun;
use crate::cdp::driver::{BorrowedCloseBudget, Lost, PageDriver};
use crate::errors::{run_stopped, session_panicked};
use crate::pool::{BorrowedQuitDecision, BrowserLoss, LostAt};

impl Sessions {
    /// Acts on what the end of the page whose state `life` is did
    /// (`effect`): a crash emits `crash`, a renderer's once counted in
    /// Usage (ADR 0040), a browser's once its caller counted it; a page that
    /// closed emits `close`, then leaves with its events and routes, so later
    /// calls raise `closed`, or `page_memory_exceeded` again for one ended
    /// past its memory cap, `engine_panicked` again for one a panic of its
    /// owner's tasks closed and `page_events_lost` again for one whose
    /// reader fell behind; a page whose browser crashed leaves its browser,
    /// as a released one does.
    pub(super) async fn page_ended(&self, run: &BrowserRun, life: &PageLife, effect: PageEffect) {
        match effect {
            PageEffect::RendererCrash | PageEffect::BrowserCrash => {
                if effect == PageEffect::RendererCrash {
                    charge_a_crash(run).await;
                }
                if let Some(owner) = self.page_owner(&life.page_id()) {
                    owner.close_consent_walls();
                    owner.publish_end_event(PageEventName::Crash, &PAGE_CRASH);
                }
                if effect == PageEffect::BrowserCrash {
                    // Its browser is gone: nothing is left to release, and
                    // the page no longer holds the dead browser in its pool.
                    self.release(run, life).await;
                }
            }
            PageEffect::ClosedInBrowser
            | PageEffect::Confirm
            | PageEffect::CloseOvertaken
            | PageEffect::Quit => {
                let page_id = life.page_id();
                // One the Resource governor ended past its memory cap, or a
                // panic of one of its owner's tasks or its reader fallen
                // behind closed, goes into the ended pages atomically while
                // leaving open-page membership, so a call finds it in one or
                // the other and raises `page_memory_exceeded`,
                // `engine_panicked`, or `page_events_lost` again until its
                // Run stops; once the Run's clean-up took it out, nothing
                // keeps it.
                let record_ended = life.keeps_its_end().then_some((run.identity.id(), life));
                if let Some(removed) = self.index.end_page(&page_id, record_ended) {
                    if effect != PageEffect::Quit {
                        removed
                            .owner
                            .publish_end_event(PageEventName::Close, &PAGE_CLOSE);
                    }
                    removed.owner.close_parts();
                    drop(removed);
                }
                crate::recovery::flush_and_prune_page_provenance(run, &page_id).await;
            }
            // A crashed page releases what is left, its admission and its
            // place in its browser, and stays `Crashed`: its later calls
            // raise `page_crashed` again (P33).
            PageEffect::Release => self.release(run, life).await,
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
            | PageEffect::Close
            | PageEffect::Spare
            | PageEffect::Reuse => {}
        }
    }

    /// The crashed page of `run`, whose state `life` is, gives back its
    /// admission and its place in its browser, its events, dialogs and routes,
    /// and stays `Crashed` for its later calls.
    async fn release(&self, run: &BrowserRun, life: &PageLife) {
        let page_id = life.page_id();
        // Atomically insert into `crashed` while leaving open-page membership.
        if let Some(removed) = self
            .index
            .release_crashed_page(run.identity.id(), &page_id, life)
        {
            removed.owner.close_parts();
            drop(removed);
        }
        crate::recovery::flush_and_prune_page_provenance(run, &page_id).await;
    }

    /// The Session `open` takes the loss `lost` of its browser `browser`: a
    /// quit ends it, which its caller records, and a crash crashes it,
    /// counted once for its browser. Answers whether it quit.
    async fn session_lost(&self, open: &Session, browser: u64, lost: &Lost) -> bool {
        let (event, exit) = match lost {
            Lost::BrowserQuit => (SessionEvent::BrowserQuit, None),
            Lost::BrowserCrashed(exit) => (SessionEvent::BrowserCrash, exit.clone()),
            Lost::RendererCrashed | Lost::Destroyed | Lost::EngineClosed | Lost::FellBehind => {
                return false;
            }
        };
        let applied = open.seat.seal_relayed_with(|| open.life.apply(event, exit));
        match applied {
            Ok(SessionEffect::Quit) => true,
            Ok(SessionEffect::Crash) => {
                count_browser_crash(open, browser).await;
                false
            }
            Ok(_) => false,
            Err(error) => {
                tracing::error!(%error, "a Session's browser loss was refused");
                false
            }
        }
    }

    /// Follows the Session `open`, named `session`, as a task of its Run,
    /// until it ends or its Run stops: a panic of one of its owner's
    /// tasks, its seat's actor, its egress relay's or its pages' watches,
    /// closes it alone, with its pages, which raise the panic's
    /// `engine_panicked`, as its later calls do; its Run goes on (ADRs 0146,
    /// 0148). A page's own panic is its page owner's, which closes the page
    /// alone.
    pub(super) fn watch_session(&self, session: SessionId, open: &Arc<Session>) {
        let (sessions, open) = (self.clone(), Arc::clone(open));
        let (run, stopping) = (
            Arc::clone(&open.run),
            open.run.identity.owner().child_token(),
        );
        let span = run.identity.span().clone();
        let task = async move {
            tokio::select! {
                () = open.owner.panicked() => {}
                () = open.life.ended() => return,
                () = stopping.cancelled() => return,
            }
            tracing::error!(
                session_id = %session.0,
                "a task of the Session's owner panicked: the engine closes the Session alone"
            );
            let error = session_panicked(
                open.run.identity.metrics(),
                &session,
                open.owner.panicked_crash_report(),
            );
            // Record the panic before transitioning `life` and sealing the seat
            // atomically via `seal_relayed_with` so a call that no longer finds
            // the Session raises the panic and no concurrent join or
            // `BrowserQuit` can observe an unsealed closing Session.
            open.life.panicked(error.clone());
            sessions.index.panicked(&session, &open, error.clone());
            let ended = match open
                .seat
                .seal_relayed_with(|| open.life.apply(SessionEvent::Close, None))
            {
                Ok(effect) => {
                    sessions
                        .end_session_with(&open, &session, effect, &Ending::Panicked(error))
                        .await
                }
                Err(error) => Err(error),
            };
            match ended {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "a Session a panic closed is not recorded closed");
                }
                Err(error) => tracing::error!(%error, "a Session's end after a panic was refused"),
            }
        };
        run.identity.spawn(task.instrument(span));
    }

    /// Follows the losses of the browsers of the pool of the Run `identity`
    /// names, `losses`, until the Run stops: every Session of the Run
    /// seated in a lost browser takes its loss, one that holds no page
    /// included (spec #594's S8 and S9).
    pub(super) fn follow_losses(
        &self,
        identity: &RunIdentity,
        mut losses: mpsc::Receiver<BrowserLoss>,
    ) {
        let sessions = self.clone();
        let stopping = identity.owner().child_token();
        let run_id = identity.id().clone();
        identity.spawn(async move {
            loop {
                let loss = tokio::select! {
                    () = stopping.cancelled() => return,
                    loss = losses.recv() => match loss {
                        Some(loss) => loss,
                        None => return,
                    },
                };
                sessions.browser_lost(&run_id, &loss).await;
            }
        });
    }

    /// Every Session of the Run `run_id` seated where `loss` happened takes
    /// it.
    pub(super) async fn browser_lost(&self, run_id: &RunId, loss: &BrowserLoss) {
        for (session, open) in self.index.sessions_of(run_id) {
            if !open.seat.was_at(&loss.at).await {
                continue;
            }
            if matches!(loss.at, LostAt::Borrowed { .. }) && matches!(loss.lost, Lost::BrowserQuit)
            {
                if open
                    .seat
                    .release_and_try_seal_for_quit(None, || apply_browser_quit(&open))
                    == BorrowedQuitDecision::WonQuit
                {
                    self.session_quit(open, &session).await;
                }
                continue;
            }
            if self
                .session_lost(&open, loss.at.browser(), &loss.lost)
                .await
            {
                self.session_quit(open, &session).await;
            }
        }
    }

    /// Ends a relayed borrowed Session when its last active relay closed via
    /// `browser_closed` and no sibling relay remains, atomically releasing
    /// `browser`, sealing `Open -> Quit`, and applying `BrowserQuit` under the
    /// `relayed_browsers` lock (#1329).
    pub(crate) async fn quit_if_borrowed_stopped(
        &self,
        session: &SessionId,
        browser: Option<&Arc<crate::cdp::driver::BorrowedBrowser>>,
    ) {
        let Some(open) = self.index.session(session) else {
            return;
        };
        if open
            .seat
            .release_and_try_seal_for_quit(browser, || apply_browser_quit(&open))
            == BorrowedQuitDecision::WonQuit
        {
            self.session_quit(open, session).await;
        }
    }

    /// Cleanly closes a relayed borrowed Session when its last active relay
    /// ended via `$/cancel` and no sibling relay remains, leaving sibling-backed
    /// Sessions untouched, closing any Collie-opened tabs with
    /// `ClosedValue::Session`, and removing the Session from `entries.sessions`
    /// and `borrowed_contexts` so zero zombie Sessions leak.
    pub(crate) async fn close_if_borrowed_stopped(&self, session: &SessionId) {
        let Some(open) = self.index.session(session) else {
            return;
        };
        let Some(applied) = open
            .seat
            .release_and_try_seal_for_close(None, || open.life.apply(SessionEvent::Close, None))
        else {
            return;
        };
        let ended = match applied {
            Ok(effect) => {
                self.end_session_with(
                    &open,
                    session,
                    effect,
                    &Ending::Closed(ClosedValue::Session),
                )
                .await
            }
            Err(error) => Err(error),
        };
        match ended {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "a borrowed Session closed by cancel is not recorded closed");
            }
            Err(error) => {
                tracing::error!(%error, "a borrowed Session's close after cancel was refused");
            }
        }
    }

    /// Cleanly closes a relayed borrowed Session when its last active relay
    /// ended via `$/cancel` while `browser` is still connected so Collie-opened
    /// tabs receive `Target.closeTarget`, bounded by `relay_ended` and
    /// `close_limit` on `clock` via one shared [`BorrowedCloseBudget`] so an
    /// unresponsive client or `place.at` never hangs `CancelMode::Settle`.
    /// Atomically releases `browser`, seals `Open -> Closing`, and transitions
    /// `SessionLife` synchronously before the first `.await`. Returns `true`
    /// when `browser.stop().await` was already called to break an unresponsive
    /// or closed relay.
    pub(crate) async fn close_if_borrowed_stopped_bounded(
        &self,
        session: &SessionId,
        browser: &Arc<crate::cdp::driver::BorrowedBrowser>,
        relay_ended: &tokio_util::sync::CancellationToken,
        clock: goodfetch_engine::clock::Clock,
        close_limit: std::time::Duration,
    ) -> bool {
        let Some(open) = self.index.session(session) else {
            return false;
        };
        let Some(applied) = open.seat.release_and_try_seal_for_close(Some(browser), || {
            open.life.apply(SessionEvent::Close, None)
        }) else {
            return false;
        };
        let effect = match applied {
            Ok(effect) => effect,
            Err(error) => {
                tracing::error!(%error, "a borrowed Session's close after cancel was refused");
                return false;
            }
        };
        let owns_close = !matches!(effect, SessionEffect::Nothing);
        let deadline_at = clock.now() + close_limit;
        let stop_targets = relay_ended.child_token();
        let budget = BorrowedCloseBudget::new(deadline_at, stop_targets.clone());
        let mut closing = std::pin::pin!(async {
            let ended = self
                .end_session_with_borrowed(
                    &open,
                    session,
                    effect,
                    &Ending::Closed(ClosedValue::Session),
                    Some(browser),
                    Some(budget),
                )
                .await;
            match ended {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "a borrowed Session closed by cancel is not recorded closed");
                }
                Err(error) => {
                    tracing::error!(%error, "a borrowed Session's close after cancel was refused");
                }
            }
        });
        let deadline = clock.sleep_until(deadline_at);
        tokio::select! {
            biased;
            () = &mut closing => {
                if relay_ended.is_cancelled() || clock.now() >= deadline_at {
                    stop_targets.cancel();
                    relay_ended.cancel();
                    browser.stop().await;
                    true
                } else {
                    false
                }
            }
            () = relay_ended.cancelled() => {
                stop_targets.cancel();
                browser.stop().await;
                if owns_close {
                    closing.await;
                } else {
                    let remaining = deadline_at.saturating_duration_since(clock.now());
                    let drain = std::time::Duration::from_millis(250).min(remaining);
                    tokio::select! {
                        biased;
                        () = closing => {}
                        () = clock.sleep(drain) => {}
                    }
                }
                true
            }
            () = deadline => {
                stop_targets.cancel();
                relay_ended.cancel();
                browser.stop().await;
                if owns_close {
                    closing.await;
                } else {
                    let drain = std::time::Duration::from_millis(250).min(close_limit);
                    tokio::select! {
                        biased;
                        () = closing => {}
                        () = clock.sleep(drain) => {}
                    }
                }
                true
            }
        }
    }

    async fn page_destroyed(&self, run: &BrowserRun, life: &PageLife) {
        match life.destroyed() {
            Ok(effect) => self.page_ended(run, life, effect).await,
            Err(error) => tracing::error!(%error, "a page's end was refused"),
        }
    }

    /// Ends every remaining page of `open` with its browser's quit before
    /// recording the Session closed and stopping its owner, so a page whose
    /// watcher lost the race to `browser_lost` or a sibling page still resolves
    /// its calls in flight with `BrowserQuit` rather than stalling on `closed`.
    async fn session_quit(&self, open: Arc<Session>, session: &SessionId) {
        open.seat.seal_relayed();
        for (_, page) in open.pages.all() {
            match page.life.end(&Ending::BrowserQuit) {
                Ok(effect) => self.page_ended(&open.run, &page.life, effect).await,
                Err(error) => {
                    tracing::error!(%error, "a page's end with its browser's quit was refused");
                }
            }
        }
        if let Err(error) = self.session_ended(&open, session).await {
            tracing::warn!(%error, "a Session its browser's quit ended is not recorded closed");
        }
        stop_after_its_quit(open);
    }

    /// Follows the page `page`, of the Session `open`, whatever request it
    /// serves, as a task of the Session's owner, in its Run's browser `browser`,
    /// until it ends or its Session does: its lease ended, a
    /// panic of one of its owner's tasks (ADR 0148) or its reader fallen
    /// 4,096 events behind (ADR 0146), each of which closes its target, a
    /// target the browser destroyed, a renderer that
    /// crashed, or its browser lost, which ends its Session too when the
    /// Session is seated there. Once its Run stops, or the engine closes
    /// its browser, its calls in flight end with the Run's close (ADR
    /// 0113), with no wait for an end that never comes.
    pub(super) fn watch(&self, page: &OpenPage, open: Arc<Session>, browser: u64) {
        let sessions = self.clone();
        let (driver, owner, life, run, session) = (
            page.driver.clone(),
            page.owner.clone(),
            page.life.clone(),
            Arc::clone(&page.run),
            page.session.clone(),
        );
        // Subscribe synchronously before spawning so an immediate renderer
        // crash or target detach cannot arrive before the watcher task polls.
        let page_events = driver.events();
        let (stopping, ended) = (run.identity.owner().child_token(), open.owner.child_token());
        let (open_owner, span) = (TaskStarter::clone(&open.owner), run.identity.span().clone());
        let task = async move {
            let closed_by_the_engine = || {
                if let Err(error) = life.end(&Ending::RunStopped(run_stopped(&run.identity))) {
                    tracing::error!(%error, "a page's end with its Run was refused");
                }
            };
            let lost = tokio::select! {
                lost = driver.lost_on(page_events) => lost,
                () = life.terminal() => return,
                () = stopping.cancelled() => return closed_by_the_engine(),
                // Its Session's end stops it, once that end ended the page,
                // unless its Run's stop is what ended the Session.
                () = ended.cancelled() => {
                    if stopping.is_cancelled() {
                        closed_by_the_engine();
                    }
                    return;
                }
                () = life.ended_by_lease() => {
                    // Its lease ended it (P31): the engine closes its target,
                    // whatever the lease, and the close is confirmed (P29).
                    driver.close().await;
                    match life.end(&Ending::Destroyed) {
                        Ok(effect) => sessions.page_ended(&run, &life, effect).await,
                        Err(error) => tracing::error!(%error, "a page's end was refused"),
                    }
                    return;
                }
                panicked = owner.panicked() => {
                    tracing::error!(
                        page_id = %life.page_id().0,
                        "a task of the page's owner panicked: the engine closes the page alone"
                    );
                    open.spares.drop_dead_target(&driver.target());
                    let ending = (Ending::Panicked(panicked), ENGINE_PANICKED.name);
                    return sessions.close_alone(&run, &life, &driver, ending).await;
                }
            };
            sessions
                .handle_page_lost(
                    LostPage {
                        open,
                        run: &run,
                        session: &session,
                        browser,
                        driver: &driver,
                        life: &life,
                        stopping: &stopping,
                    },
                    lost,
                )
                .await;
        };
        open_owner.spawn(task.instrument(span));
    }

    async fn handle_page_lost(&self, page: LostPage<'_>, lost: Lost) {
        let LostPage {
            open,
            run,
            session,
            browser,
            driver,
            life,
            stopping,
        } = page;
        open.spares.drop_dead_target(&driver.target());
        let mut borrowed_won_quit = false;
        let ending = match &lost {
            Lost::RendererCrashed => Ending::RendererCrash,
            Lost::Destroyed => {
                self.page_destroyed(run, life).await;
                return;
            }
            Lost::BrowserQuit => {
                if open.seat.is_borrowed() {
                    match open
                        .seat
                        .release_and_try_seal_for_quit(None, || apply_browser_quit(&open))
                    {
                        BorrowedQuitDecision::KeepSession => {
                            self.page_destroyed(run, life).await;
                            return;
                        }
                        BorrowedQuitDecision::AlreadyQuitting => Ending::BrowserQuit,
                        BorrowedQuitDecision::WonQuit => {
                            borrowed_won_quit = true;
                            Ending::BrowserQuit
                        }
                    }
                } else {
                    Ending::BrowserQuit
                }
            }
            Lost::BrowserCrashed(exit) => Ending::BrowserCrash(exit.clone()),
            Lost::EngineClosed => {
                if open.seat.is_borrowed() && !stopping.is_cancelled() {
                    self.page_destroyed(run, life).await;
                    return;
                }
                if let Err(error) = life.end(&Ending::RunStopped(run_stopped(&run.identity))) {
                    tracing::error!(%error, "a page's end with its Run was refused");
                }
                return;
            }
            Lost::FellBehind => {
                tracing::warn!(
                    page_id = %life.page_id().0,
                    "the page's reader fell 4,096 events behind: the engine closes the page alone"
                );
                let ending = (Ending::EventsLost, PAGE_EVENTS_LOST.name);
                self.close_alone(run, life, driver, ending).await;
                return;
            }
        };
        // The Session takes its browser's loss before the page's calls
        // answer, so a call the program makes next finds it ended.
        let quit = if open.seat.is_borrowed() && matches!(lost, Lost::BrowserQuit) {
            borrowed_won_quit
        } else {
            open.seat.is_in(browser).await && self.session_lost(&open, browser, &lost).await
        };
        match life.end(&ending) {
            Ok(effect) => {
                // Its browser's crash is counted before its `crash`
                // goes out, by whichever of the browser's Sessions and
                // pages took it first.
                if effect == PageEffect::BrowserCrash {
                    count_browser_crash(&open, browser).await;
                }
                self.page_ended(run, life, effect).await;
            }
            Err(error) => tracing::error!(%error, "a page's end was refused"),
        }
        if quit {
            self.session_quit(open, session).await;
        }
    }

    /// Closes the page of `run` whose state `life` is, through
    /// `driver`, as `ending` asks: a panic of one of its owner's tasks (ADR
    /// 0148), or its reader fallen behind (ADR 0146). Its calls in flight
    /// and its later calls raise what `ending` names, its Run trace records
    /// that code, `recorded`, and its target closes, the close confirmed,
    /// which ends every request it paused; its Session and its Run go on.
    async fn close_alone(
        &self,
        run: &BrowserRun,
        life: &PageLife,
        driver: &PageDriver,
        (ending, recorded): (Ending, &str),
    ) {
        // The Run trace holds the Error code no reply may carry (ADR 0072).
        record_outcome(&run.identity, recorded);
        match life.end(&ending) {
            Ok(PageEffect::Close) => {}
            // Something else ended it first, which its own end acts on.
            Ok(_) => return,
            Err(error) => {
                tracing::error!(%error, "a page's end the engine makes was refused");
                return;
            }
        }
        driver.close().await;
        match life.end(&Ending::Destroyed) {
            Ok(effect) => self.page_ended(run, life, effect).await,
            Err(error) => tracing::error!(%error, "a page's end was refused"),
        }
    }
}

struct LostPage<'a> {
    open: Arc<Session>,
    run: &'a BrowserRun,
    session: &'a SessionId,
    browser: u64,
    driver: &'a PageDriver,
    life: &'a PageLife,
    stopping: &'a tokio_util::sync::CancellationToken,
}

/// Applies `SessionEvent::BrowserQuit` synchronously inside
/// `Seat::release_and_try_seal_for_quit` (which only locks `SessionLife`'s
/// leaf `watch::Sender`), returning `true` iff this call transitioned the
/// Session into `SessionEffect::Quit` (#1329).
fn apply_browser_quit(open: &Session) -> bool {
    match open.life.apply(SessionEvent::BrowserQuit, None) {
        Ok(SessionEffect::Quit) => true,
        Ok(_) => false,
        Err(error) => {
            tracing::error!(%error, "a Session's browser loss was refused");
            false
        }
    }
}

/// Stops the owner of the Session `open`, which its browser's quit ended,
/// as a task of its Run: the task that took the quit may be one of the
/// Session's own, which its stop waits for.
fn stop_after_its_quit(open: Arc<Session>) {
    let run = Arc::clone(&open.run);
    run.identity.spawn(async move { open.owner.stop().await });
}

/// Counts the crash of the browser `browser`, where a page of `open` was,
/// in its Run's Usage once for the browser (ADR 0040), or waits until the
/// first of the browser's Sessions and pages to take it counted it.
async fn count_browser_crash(open: &Session, browser: u64) {
    open.seat
        .crash_count_of(browser)
        .get_or_init(|| charge_a_crash(&open.run))
        .await;
}

/// Counts one crash in `run`'s Usage (ADR 0040).
async fn charge_a_crash(run: &BrowserRun) {
    if let Err(error) = run.charging.charge(PAGE_CRASHES, 1).await {
        tracing::warn!(%error, "a crash was not counted in Usage");
    }
}
