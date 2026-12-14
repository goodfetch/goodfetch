//! A locator action's wait for the navigation of the page it starts (ADR
//! 0085), as Playwright's actions wait: the main frame's events are read
//! from just before the action's input, and a navigation of the main frame
//! the input requested in the page's own tab is waited for until its
//! document committed and the browser finished the navigation, or until it
//! ended without one. The wait holds neither the page's turn nor its
//! pointer, so that the engine's own clicks and a dialog the navigation
//! opens are handled meanwhile.
//!
//! The pinned Chromium's signals: the input's acknowledgement can come
//! before the main frame's `Page.frameRequestedNavigation`, which a round
//! trip into the renderer after the input orders before its answer, a
//! form's submission's included (Blink sends its request as it queues the
//! submission's task, in the input's own task), so the watch reads every
//! event the connection holds before it takes that answer; and the
//! renderer's `Page.frameNavigated` can come before the browser made the
//! new document the page's active one, which a round trip into the renderer
//! after the commit waits for, since the browser holds the commands it
//! sends the renderer from a navigation's start until it finished it.

use goodfetch_cdp::generated::runtime;
use goodfetch_cdp::{Failure, Subscription};
use goodfetch_engine::CallError;
use goodfetch_protocol::connection::WaitedFor;

use super::PageDriver;
use super::navigation::{Navigation, RequestedEnd};
use super::page_reader::PageReader;
use crate::errors::{self, Call};

/// How a gesture-initiated navigation settled (#4783).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GestureSettled {
    /// No navigation was requested, or the requested navigation ended without
    /// replacing the current document (same-document navigation, download,
    /// dismissed `beforeunload`, aborted/stopped load).
    SameDocument,
    /// A cross-document navigation committed a new document.
    Committed,
}

/// The main frame's events from just before a gesture's input on.
pub(crate) struct GestureWatch {
    /// The page's reader, which hands them on.
    reader: PageReader,
    events: Subscription,
    navigation: Navigation,
    /// Snapshot of `PageDriver::started` when the gesture began, so a later
    /// engine navigation (`page.goto`, `page.reload`, history) that supersedes
    /// the gesture's uncommitted navigation is detected (#4783).
    navigation_generation: u64,
    /// Snapshot of `PageDriver::cross_document_started` when the gesture began,
    /// so `superseded_before_start` triggers only on a confirmed cross-document
    /// engine navigation (never `#hash`, `javascript:`, or refused `goto`).
    cross_document_generation: u64,
    /// Whether the connection ended, which sends no more events.
    ended: bool,
}

impl GestureWatch {
    /// Runs `gesture`, the input and what follows it in the page, while
    /// reading the main frame's events, so that the browser's connection
    /// never waits on this watch's unread ones. Every event the browser
    /// sent before the answer that ends `gesture` is read before it
    /// returns: the connection hands an event to its subscribers before it
    /// hands over a later answer, and the page's reader hands it on before
    /// it answers an ask after that answer, so the events are polled first
    /// (#1766).
    pub(crate) async fn during<T>(&mut self, gesture: impl Future<Output = T>) -> T {
        let reader = self.reader.clone();
        let mut gesture = std::pin::pin!(reader.after_events(gesture));
        loop {
            tokio::select! {
                biased;
                event = self.events.next(), if !self.ended => match event {
                    Some(event) => self.navigation.feed(&event),
                    None => self.ended = true,
                },
                done = &mut gesture => return done,
            }
        }
    }

    /// Runs the post-input renderer epilogue (`disarm` / `settled`) while
    /// reading main-frame navigation events. Returns `Some(done)` when the
    /// epilogue answers first, or `None` once the main frame has already
    /// started a requested cross-document navigation: Chromium holds
    /// renderer-bound CDP commands from a navigation's start until it
    /// finishes, so awaiting the epilogue further would block inside
    /// `timeout.action` and hold the page's turn instead of handing off to
    /// `settle_gesture` (#4783).
    pub(crate) async fn during_epilogue<T>(
        &mut self,
        epilogue: impl Future<Output = T>,
    ) -> Option<T> {
        let reader = self.reader.clone();
        let mut epilogue = std::pin::pin!(reader.after_events(epilogue));
        loop {
            if self.navigation.requested().is_some() && self.navigation.has_started_cross_document()
            {
                return None;
            }
            tokio::select! {
                biased;
                event = self.events.next(), if !self.ended => match event {
                    Some(event) => self.navigation.feed(&event),
                    None => self.ended = true,
                },
                done = &mut epilogue => return Some(done),
            }
        }
    }

    /// Whether the main frame showed any navigation signal during this watch.
    pub(crate) fn has_navigated(&self) -> bool {
        self.navigation.has_navigated()
    }

    /// Whether the page's renderer crashed during this watch.
    pub(crate) fn crashed(&self) -> bool {
        self.navigation.crashed()
    }
}

impl PageDriver {
    /// Starts watching the main frame for a navigation the gesture about to
    /// be sent requests.
    pub(crate) fn watch_gesture(&self) -> GestureWatch {
        GestureWatch {
            reader: self.page_reader.clone(),
            events: self.events(),
            navigation: Navigation::of(self.frame.clone()),
            navigation_generation: *self.started.borrow(),
            cross_document_generation: *self.cross_document_started.borrow(),
            ended: false,
        }
    }

    /// Completes the renderer active-page barrier (`Runtime.getIsolateId`)
    /// once a gesture-initiated navigation committed or stopped/aborted.
    async fn finish_gesture_barrier(
        &self,
        watch: &mut GestureWatch,
        call: &Call,
    ) -> Result<(), CallError> {
        // The main frame's document commits in its renderer before the browser
        // has made it the page's active one: until then the browser refuses
        // its own history commands for the page ("Not attached to an active
        // page"), and DevTools holds back what it sends the renderer from the
        // navigation's start until the browser finished it. One round trip
        // into the renderer thus answers once the browser finished it.
        let finished = self
            .browser
            .try_send(Some(&self.session), &runtime::GetIsolateIdParams {});
        match watch.during(finished).await {
            Ok(_) => Ok(()),
            Err(failure) => {
                if watch.navigation.crashed() {
                    Err(errors::renderer_crashed().non_retryable())
                } else {
                    Err(self.raised(call, &failure).await.non_retryable())
                }
            }
        }
    }

    /// Waits until the navigation of the main frame that the gesture `watch`
    /// watched requested has committed its document and the browser finished
    /// it, or ended without a document, within the page's navigation deadline
    /// (`timeout.navigation`, waits for gate permits excluded); at once when
    /// the gesture requested none.
    ///
    /// # Errors
    ///
    /// - `navigation_interrupted` when another navigation superseded the
    ///   gesture's navigation before it committed;
    /// - non-retryable `deadline_exceeded` (naming `timeout.navigation` and
    ///   carrying delivery evidence in `observed`) when the navigation neither
    ///   committed nor ended before `timeout.navigation`;
    /// - non-retryable `page_crashed` / browser disconnect failure when the
    ///   renderer or browser died during settlement (#4783).
    pub(crate) async fn settle_gesture(
        &self,
        mut watch: GestureWatch,
        operation: &'static str,
    ) -> Result<GestureSettled, CallError> {
        let Some(url) = watch.navigation.requested().map(str::to_owned) else {
            return Ok(GestureSettled::SameDocument);
        };
        let call = Call::Action { operation };
        let mut cross_started = self.cross_document_started.subscribe();
        let settled = async {
            // Drain any events already received by `PageReader` / `watch.events`
            // before evaluating `superseded_before_start`, so a navigation that
            // already started or committed before a concurrent engine `goto` is
            // never misclassified as superseded before start (#4783).
            watch.during(std::future::ready(())).await;
            let mut superseded_before_start = *cross_started.borrow()
                > watch.cross_document_generation
                && !watch.navigation.has_started_cross_document();
            let end = loop {
                let superseded = *self.started.borrow() > watch.navigation_generation;
                if let Some(end) = watch
                    .navigation
                    .requested_end(superseded, superseded_before_start)
                {
                    break end;
                }
                if watch.ended {
                    return Err(self
                        .raised(&call, &Failure::Disconnected)
                        .await
                        .non_retryable());
                }
                tokio::select! {
                    biased;
                    event = watch.events.next() => if let Some(event) = event {
                        watch.navigation.feed(&event);
                    } else {
                        watch.ended = true;
                        if watch.navigation.crashed() {
                            break RequestedEnd::Crashed;
                        }
                        return Err(self
                            .raised(&call, &Failure::Disconnected)
                            .await
                            .non_retryable());
                    },
                    changed = cross_started.changed(), if !superseded_before_start => {
                        if changed.is_ok() {
                            watch.during(std::future::ready(())).await;
                            if !watch.navigation.has_started_cross_document() {
                                superseded_before_start = true;
                            }
                        }
                    }
                }
            };
            match end {
                RequestedEnd::Crashed => Err(errors::renderer_crashed().non_retryable()),
                RequestedEnd::Interrupted => Err(errors::interrupted(&url)),
                RequestedEnd::EndedWithoutDocument => Ok(GestureSettled::SameDocument),
                RequestedEnd::Committed => self
                    .finish_gesture_barrier(&mut watch, &call)
                    .await
                    .map(|()| GestureSettled::Committed),
                RequestedEnd::AbortedOrStopped => {
                    self.finish_gesture_barrier(&mut watch, &call).await?;
                    let superseded = *self.started.borrow() > watch.navigation_generation;
                    match watch
                        .navigation
                        .requested_end(superseded, superseded_before_start)
                    {
                        Some(RequestedEnd::Crashed) => {
                            Err(errors::renderer_crashed().non_retryable())
                        }
                        Some(RequestedEnd::Interrupted) => Err(errors::interrupted(&url)),
                        Some(RequestedEnd::Committed) => Ok(GestureSettled::Committed),
                        _ => Ok(GestureSettled::SameDocument),
                    }
                }
            }
        };
        if let Ok(result) = self
            .within_navigation_deadline(WaitedFor::NAVIGATION, Box::pin(settled))
            .await
        {
            result
        } else {
            let elapsed = self.browser.deadlines.navigation.duration();
            let observed = format!(
                "input was dispatched and started a navigation to {url}, which neither committed nor ended within `timeout.navigation`"
            );
            Err(self
                .browser
                .deadlines
                .navigation
                .exceeded_seeing(WaitedFor::NAVIGATION, elapsed, Some(observed))
                .non_retryable())
        }
    }
}

#[cfg(test)]
mod tests;
