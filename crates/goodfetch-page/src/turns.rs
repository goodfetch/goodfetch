//! Turn-taking main-frame navigation watch on pages other code also drives
//! (ADR 0114; ticket #752).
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
//! On a page only the engine drives, [`TurnWatch`] stays inactive and never
//! reports a navigation. Nothing holds or queues a borrowed or lent page.

use goodfetch_engine::CallError;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::naming;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::ai_work::{
    PAGE_NAVIGATED_DURING_CALL, PageNavigatedDuringCallDetails,
};
use serde_json::{Value, json};

use crate::trace;

/// Non-blocking source of raw `(method, params)` CDP events for [`TurnWatch`].
pub(crate) trait NavigationEvents: Send {
    fn try_next(&mut self) -> Option<(String, Value)>;
}

/// A cross-document main-frame navigation committed while a watched call ran
/// (ADR 0114).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavigatedDuringCall {
    /// The document URL the call read when it started.
    pub url: String,
    /// The document URL that replaced it.
    pub navigated_to: String,
}

/// Main-frame navigation event kind parsed from CDP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FrameNavigation {
    /// `Page.frameNavigated` on the main frame (cross-document commit).
    CrossDocument(String),
    /// `Page.navigatedWithinDocument` on the main frame (same-document; ignored).
    SameDocument(String),
}

/// Main-frame watch held by an AI verb or `page.agent` step (ADR 0114).
pub struct TurnWatch {
    page_id: Option<String>,
    initial_url: String,
    main_frame_id: String,
    active: bool,
    disarmed: bool,
    subscription: Option<Box<dyn NavigationEvents>>,
    detected: Option<NavigatedDuringCall>,
}

impl TurnWatch {
    /// Starts a main-frame watch backed by a live page event source when
    /// `active` is true; returns an inactive watch on an engine-only page.
    pub(crate) fn start(
        page_id: PageId,
        initial_url: impl Into<String>,
        main_frame_id: impl Into<String>,
        active: bool,
        subscription: Option<Box<dyn NavigationEvents>>,
    ) -> Self {
        Self {
            page_id: Some(page_id.0),
            initial_url: initial_url.into(),
            main_frame_id: main_frame_id.into(),
            active,
            disarmed: false,
            subscription,
            detected: None,
        }
    }

    /// Creates a watch driven by explicit CDP event observations (for unit
    /// tests and protocol-level seams).
    pub fn detached(
        initial_url: impl Into<String>,
        main_frame_id: impl Into<String>,
        other_code_may_read: bool,
    ) -> Self {
        Self {
            page_id: None,
            initial_url: initial_url.into(),
            main_frame_id: main_frame_id.into(),
            active: other_code_may_read,
            disarmed: false,
            subscription: None,
            detected: None,
        }
    }

    /// Attaches the owning `page_id` so Timeline `navigation` steps recorded
    /// beside `page_navigated_during_call` carry their Page ID.
    #[must_use]
    pub fn with_page_id(mut self, page_id: impl Into<String>) -> Self {
        self.page_id = Some(page_id.into());
        self
    }

    /// Whether this watch is active (other code may drive the page).
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active && !self.disarmed
    }

    /// Disarms the watch once an `act` sends its first input; navigations
    /// committed afterwards count as the action's own (ADR 0114).
    pub fn disarm_on_input(&mut self) {
        self.drain();
        self.disarmed = true;
    }

    /// Feeds a single CDP `(method, params)` event into the watch.
    pub fn observe_cdp_event(&mut self, method: &str, params: &Value) {
        if !self.active || self.disarmed || self.detected.is_some() {
            return;
        }
        if let Some(FrameNavigation::CrossDocument(navigated_to)) =
            parse_main_frame_navigation(&self.main_frame_id, method, params)
        {
            self.detected = Some(NavigatedDuringCall {
                url: self.initial_url.clone(),
                navigated_to,
            });
        }
    }

    /// Drains any buffered CDP events from the page's subscription without
    /// blocking.
    pub fn drain(&mut self) {
        if !self.active || self.disarmed || self.detected.is_some() {
            return;
        }
        let Some(sub) = self.subscription.as_mut() else {
            return;
        };
        while let Some((method, params)) = sub.try_next() {
            if let Some(FrameNavigation::CrossDocument(navigated_to)) =
                parse_main_frame_navigation(&self.main_frame_id, &method, &params)
            {
                self.detected = Some(NavigatedDuringCall {
                    url: self.initial_url.clone(),
                    navigated_to,
                });
                break;
            }
        }
    }

    /// Returns the detected cross-document navigation, if any, for `page.agent`
    /// step outcomes (ADR 0100, ADR 0114).
    pub fn take_navigation(&mut self) -> Option<NavigatedDuringCall> {
        self.drain();
        self.detected.take()
    }

    /// Checks whether a cross-document navigation replaced the document; if so,
    /// records it in the Run trace beside `operation` and returns the typed
    /// `page_navigated_during_call` error (ADR 0114).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after a navigation was taken may skip recording the
    /// Provenance entry in the Run trace; the navigation itself has already
    /// been drained from the watch.
    pub async fn check(
        &mut self,
        run_trace: &RunTrace,
        operation: &str,
        form: Form,
    ) -> Result<(), CallError> {
        let Some(nav) = self.take_navigation() else {
            return Ok(());
        };
        record_in_trace(run_trace, self.page_id.as_deref(), operation, form, &nav).await;
        Err(page_navigated_during_call_error(&nav))
    }

    /// Evaluates a `page.agent` step outcome: returns `Ok(Some(nav))` when the
    /// agent's live loop should observe the new page, or `Err(CallError)` when
    /// `plan_frozen_or_no_model` is true (ADR 0100, ADR 0114).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after a navigation was taken may skip recording the
    /// Provenance entry in the Run trace; the navigation itself has already
    /// been drained from the watch.
    pub async fn check_agent_step(
        &mut self,
        run_trace: &RunTrace,
        form: Form,
        plan_frozen_or_no_model: bool,
    ) -> Result<Option<NavigatedDuringCall>, CallError> {
        let Some(nav) = self.take_navigation() else {
            return Ok(None);
        };
        record_in_trace(run_trace, self.page_id.as_deref(), "page.agent", form, &nav).await;
        if plan_frozen_or_no_model {
            return Err(page_navigated_during_call_error(&nav));
        }
        Ok(Some(nav))
    }
}

/// Parses `Page.frameNavigated` and `Page.navigatedWithinDocument` for
/// `main_frame_id`.
pub(crate) fn parse_main_frame_navigation(
    main_frame_id: &str,
    method: &str,
    params: &Value,
) -> Option<FrameNavigation> {
    match method {
        "Page.frameNavigated" => {
            let frame = params.get("frame")?;
            if frame.get("parentId").and_then(Value::as_str).is_some() {
                return None;
            }
            let id = frame.get("id").and_then(Value::as_str)?;
            if !main_frame_id.is_empty() && id != main_frame_id {
                return None;
            }
            let url = frame.get("url").and_then(Value::as_str)?;
            Some(FrameNavigation::CrossDocument(url.to_owned()))
        }
        "Page.navigatedWithinDocument" => {
            let id = params.get("frameId").and_then(Value::as_str)?;
            if !main_frame_id.is_empty() && id != main_frame_id {
                return None;
            }
            let url = params.get("url").and_then(Value::as_str)?;
            Some(FrameNavigation::SameDocument(url.to_owned()))
        }
        _ => None,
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

async fn record_in_trace(
    run_trace: &RunTrace,
    page_id: Option<&str>,
    operation: &str,
    form: Form,
    nav: &NavigatedDuringCall,
) {
    trace::provenance(
        run_trace,
        json!({
            "action": "page_navigated_during_call",
            "page_id": page_id,
            "operation": operation,
            "url": nav.url,
            "navigated_to": nav.navigated_to,
        }),
    )
    .await;
    if run_trace.is_timeline_active() {
        let _ = run_trace
            .timeline_append(goodfetch_engine::run_trace::TimelineRecord {
                page_id: page_id.map(str::to_owned),
                name: Some(naming::timeline_call(form, operation)),
                operation: Some(operation.to_owned()),
                client_form: Some(form),
                url: Some(nav.url.clone()),
                navigated_to: Some(nav.navigated_to.clone()),
                outcome: Some(PAGE_NAVIGATED_DURING_CALL.name.to_owned()),
                ..goodfetch_engine::run_trace::TimelineRecord::new(
                    goodfetch_protocol::run_trace::TimelineKind::Navigation,
                )
            })
            .await;
    }
}

#[cfg(test)]
mod tests;
