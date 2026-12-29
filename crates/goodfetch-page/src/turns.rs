//! Turn-taking main-frame navigation watch on pages other code also drives
//! (ADR 0114, ADR 0146; ticket #752, #5214).
//!
//! On a page of a shared Borrowed browser (`client_browser`,
//! `running_browser`, or a `cdp_url` not declared `exclusive`), a Lent page
//! while a library is attached, or a page with an open CDP session, an AI
//! verb (`act`, `observe`, `extract`) or `page.agent` step starts a
//! [`TurnWatch`]. Any cross-document main-frame navigation (`Page.frameNavigated`
//! without `parentId`) committed between the call's first read and its return
//! (for `act`, until its first input is sent via [`TurnWatch::disarm_on_input`])
//! is surfaced to area 9's verbs with both addresses so they raise
//! `page_navigated_during_call` (or hand it to `page.agent` as a step outcome)
//! and record it in the Run trace beside the failed call.
//!
//! Live watches subscribe to the page's single `PageEvents` reader through
//! `PageOwner`, adding zero extra CDP subscriptions or JSON decodes (ADR 0140,
//! ADR 0146). When the reader falls behind (`SubscriptionEnd::FellBehind`) and
//! no cross-document navigation was already captured, `check` and
//! `check_agent_step` surface `page_events_lost`; normal `Detached` and
//! `Disconnected` endings are left to the page's `closed` and `page_crashed`
//! lifecycle handling.
//!
//! On a page only the engine drives, [`TurnWatch`] stays inactive and never
//! reports a navigation. Nothing holds or queues a borrowed or lent page.

use goodfetch_engine::CallError;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::ai_work::{
    PAGE_NAVIGATED_DURING_CALL, PageNavigatedDuringCallDetails,
};
use goodfetch_protocol::page::events::PAGE_EVENTS_LOST;
use serde_json::json;
use tokio::sync::watch;

use crate::trace;

/// A cross-document main-frame navigation committed while a watched call ran
/// (ADR 0114).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavigatedDuringCall {
    /// The document URL the call read when it started.
    pub url: String,
    /// The document URL that replaced it.
    pub navigated_to: String,
}

/// Typed frame navigation observed by [`TurnWatch`] (ADR 0114, ADR 0146).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameNavigation {
    /// Cross-document navigation committed on the main frame.
    CrossDocument(String),
    /// Same-document navigation on the main frame (ignored).
    SameDocument(String),
    /// Navigation on a subframe (ignored).
    Subframe(String),
}

/// Typed cross-document main-frame navigation stream `(generation, url)`.
pub(crate) type NavigationStream = watch::Receiver<Option<(u64, String)>>;

/// Navigation and event-loss streams backing a live [`TurnWatch`].
pub(crate) type TurnWatchStreams = (NavigationStream, watch::Receiver<bool>);

struct WatchStreams {
    navigations: NavigationStream,
    lost: watch::Receiver<bool>,
}

/// Main-frame watch held by an AI verb or `page.agent` step (ADR 0114).
pub struct TurnWatch {
    initial_url: String,
    page_id: PageId,
    active: bool,
    disarmed: bool,
    baseline_generation: u64,
    streams: Option<WatchStreams>,
    detected: Option<NavigatedDuringCall>,
    events_lost: bool,
}

impl TurnWatch {
    /// Starts a main-frame watch backed by the page's single-reader typed
    /// navigation and event-loss streams when `active` is true; returns an
    /// inactive watch on an engine-only page.
    pub(crate) fn start(
        initial_url: impl Into<String>,
        page_id: PageId,
        active: bool,
        streams: Option<TurnWatchStreams>,
    ) -> Self {
        let (baseline_generation, events_lost, streams) = match streams {
            Some((mut navigations, mut lost)) if active => {
                let baseline = navigations
                    .borrow_and_update()
                    .as_ref()
                    .map_or(0, |(generation, _)| *generation);
                let already_lost = *lost.borrow_and_update();
                (
                    baseline,
                    already_lost,
                    Some(WatchStreams { navigations, lost }),
                )
            }
            _ => (0, false, None),
        };
        Self {
            initial_url: initial_url.into(),
            page_id,
            active,
            disarmed: false,
            baseline_generation,
            streams,
            detected: None,
            events_lost,
        }
    }

    /// Creates a watch driven by explicit typed navigation observations (for
    /// unit tests and protocol-level seams).
    pub fn detached(initial_url: impl Into<String>, other_code_may_read: bool) -> Self {
        Self {
            initial_url: initial_url.into(),
            page_id: PageId(String::new()),
            active: other_code_may_read,
            disarmed: false,
            baseline_generation: 0,
            streams: None,
            detected: None,
            events_lost: false,
        }
    }

    /// Whether this watch is active (other code may drive the page).
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active && !self.disarmed
    }

    /// Whether the page's event reader fell behind while this watch was active
    /// (`page_events_lost`, ADR 0146).
    #[must_use]
    pub fn is_events_lost(&self) -> bool {
        if self.events_lost {
            return true;
        }
        if !self.active || self.disarmed {
            return false;
        }
        self.streams
            .as_ref()
            .is_some_and(|streams| *streams.lost.borrow())
    }

    /// Disarms the watch once an `act` sends its first input; navigations
    /// committed afterwards count as the action's own (ADR 0114).
    pub fn disarm_on_input(&mut self) {
        self.drain();
        self.disarmed = true;
    }

    /// Feeds a typed frame navigation event into the watch.
    pub fn observe_navigation(&mut self, navigation: FrameNavigation) {
        if !self.active || self.disarmed || self.detected.is_some() {
            return;
        }
        match navigation {
            FrameNavigation::CrossDocument(navigated_to) => {
                self.detected = Some(NavigatedDuringCall {
                    url: self.initial_url.clone(),
                    navigated_to,
                });
            }
            FrameNavigation::SameDocument(_) | FrameNavigation::Subframe(_) => {}
        }
    }

    /// Polls the page's typed navigation and event-loss streams without
    /// blocking.
    pub fn drain(&mut self) {
        if !self.active || self.disarmed {
            return;
        }
        let Some(streams) = self.streams.as_mut() else {
            return;
        };
        if self.detected.is_none()
            && let Some((generation, navigated_to)) =
                streams.navigations.borrow_and_update().as_ref()
            && *generation > self.baseline_generation
        {
            self.baseline_generation = *generation;
            self.detected = Some(NavigatedDuringCall {
                url: self.initial_url.clone(),
                navigated_to: navigated_to.clone(),
            });
        }
        if *streams.lost.borrow_and_update() {
            self.events_lost = true;
        }
    }

    /// Returns the detected cross-document navigation, if any, for `page.agent`
    /// step outcomes (ADR 0100, ADR 0114).
    pub fn take_navigation(&mut self) -> Option<NavigatedDuringCall> {
        self.drain();
        self.detected.take()
    }

    /// Checks whether a cross-document navigation replaced the document or the
    /// page's event reader fell behind; if a navigation was captured, records
    /// it in the Run trace beside `operation` and returns
    /// `page_navigated_during_call`; otherwise returns `page_events_lost` if
    /// the page's events were lost (ADR 0114, ADR 0146).
    ///
    /// # Errors
    ///
    /// Returns `page_navigated_during_call` if a cross-document main-frame
    /// navigation replaced the document while active, or `page_events_lost` if
    /// the page event reader fell behind before any navigation was captured.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after a navigation was taken may skip recording the
    /// Provenance entry in the Run trace; the navigation itself has already
    /// been drained from the watch.
    pub async fn check(&mut self, run_trace: &RunTrace, operation: &str) -> Result<(), CallError> {
        if let Some(nav) = self.take_navigation() {
            record_in_trace(run_trace, operation, &nav).await;
            return Err(page_navigated_during_call_error(&nav));
        }
        if self.events_lost {
            return Err(page_events_lost_error(&self.page_id));
        }
        Ok(())
    }

    /// Evaluates a `page.agent` step outcome: returns `Ok(Some(nav))` when the
    /// agent's live loop should observe the new page, or `Err(CallError)` when
    /// `plan_frozen_or_no_model` is true or when the page's event reader fell
    /// behind with no cross-document navigation already captured (ADR 0100,
    /// ADR 0114, ADR 0146).
    ///
    /// # Errors
    ///
    /// Returns `page_navigated_during_call` if a cross-document main-frame
    /// navigation replaced the document while `plan_frozen_or_no_model` is
    /// true, or `page_events_lost` if the page event reader fell behind before
    /// any navigation was captured.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after a navigation was taken may skip recording the
    /// Provenance entry in the Run trace; the navigation itself has already
    /// been drained from the watch.
    pub async fn check_agent_step(
        &mut self,
        run_trace: &RunTrace,
        plan_frozen_or_no_model: bool,
    ) -> Result<Option<NavigatedDuringCall>, CallError> {
        if let Some(nav) = self.take_navigation() {
            record_in_trace(run_trace, "page.agent", &nav).await;
            if plan_frozen_or_no_model {
                return Err(page_navigated_during_call_error(&nav));
            }
            return Ok(Some(nav));
        }
        if self.events_lost {
            return Err(page_events_lost_error(&self.page_id));
        }
        Ok(None)
    }
}

/// Builds the typed `page_navigated_during_call` error naming both addresses
/// and the turn-taking fix (ADR 0114).
#[must_use]
pub fn page_navigated_during_call_error(nav: &NavigatedDuringCall) -> CallError {
    CallError::new(
        &PAGE_NAVIGATED_DURING_CALL,
        format!(
            "the page navigated from {} to {} while the call ran: await each Collie call before your own driver acts on the page (the page may also have navigated on its own)",
            nav.url, nav.navigated_to
        ),
        &PageNavigatedDuringCallDetails {
            url: nav.url.clone(),
            navigated_to: nav.navigated_to.clone(),
        },
    )
}

fn page_events_lost_error(page_id: &PageId) -> CallError {
    CallError::new(
        &PAGE_EVENTS_LOST,
        format!(
            "the engine fell too far behind the events of the page `{}` and closed it: open another page and act again",
            page_id.0
        ),
        &json!({ "page_id": page_id }),
    )
}

async fn record_in_trace(run_trace: &RunTrace, operation: &str, nav: &NavigatedDuringCall) {
    trace::provenance(
        run_trace,
        json!({
            "action": "page_navigated_during_call",
            "operation": operation,
            "url": nav.url,
            "navigated_to": nav.navigated_to,
        }),
    )
    .await;
}

#[cfg(test)]
mod tests;
