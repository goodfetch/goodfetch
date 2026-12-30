//! The Human pause handlers (`page.pause`, `page.pause_answer`,
//! `human_pause.answer`, and `needs_you.answer_approval`, ADRs 0048, 0092,
//! 0100, 0102 and 0113): `page.pause` puts its page in `Paused` (waiting for
//! any pending navigation or earlier pause first), holds its browser in the
//! pool so it is recycled only after release, registers the pause in
//! `progress().pauses` (which stops enclosing clocks such as `timeout.run`
//! while Limits keep counting) and in [`ActivePauses`] ("Needs you" and the
//! Live view), dispatches `human_pause_waiting` with the CLI command and no
//! credential, waits until its `until` condition holds, a person answers via
//! `human_pause.answer`, `page.pause_answer`, or the Live view channel, its
//! `timeout.human_pause` expires, or the page/browser/Run ends, records how it
//! ended in `trace/pauses.jsonl` and (for a person's answer or a browser close)
//! in the Audit log, and runs the deferred Page check on the page left when the
//! pause ends.
//!
//! Size: the Human pause lifecycle (`page.pause`, consent-wall ask, agent
//! pause), `until` condition evaluation, and person-answer handlers share the
//! same pause-wait state machine, deadline accounting, and trace/audit records
//! as one cohesive concern.

mod registry;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::audit::Origin;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::events::ModelScopeHold;
use goodfetch_engine::governor::PageHold;
use goodfetch_engine::lease::PermitWait;
use goodfetch_engine::run_trace::TimelineRecord;
use goodfetch_engine::runs::PauseHeld;
use goodfetch_engine::{CallContext, CallError, ConnectionClosing, Contribution, Handler};
use goodfetch_protocol::audit::{Actor, HUMAN_PAUSE_ENDED};
use goodfetch_protocol::connection::{
    CALL_CANCELLED, CallCancelledDetails, CancelledBy, Form, WaitedFor,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::naming;
use goodfetch_protocol::page::functions::World;
use goodfetch_protocol::page::pause::{
    ApprovalAnswered, HUMAN_PAUSE_ANSWER, HUMAN_PAUSE_DECLINED, HumanPauseAnswerChoice,
    HumanPauseAnswerParams, HumanPauseAnswered, HumanPauseDeclinedDetails, HumanPauseResult,
    NEEDS_YOU_ANSWER_APPROVAL, NeedsYouAnswerApprovalParams, PAGE_PAUSE, PAGE_PAUSE_ANSWER,
    PagePauseAnswerParams, PagePauseAnswered, PagePauseParams, PauseAnswer, PauseResolvedBy,
    PauseUntil,
};
use goodfetch_protocol::page::waits::{ElementState, LoadState};
use goodfetch_protocol::page::{LocatorQuery, PageId, SessionId};
use goodfetch_protocol::run::{EngineStep, HumanPause, PauseOrigin};
use goodfetch_protocol::run_trace::{TimelineKind, TimelinePauseEnded};
use goodfetch_protocol::schedule::{SCHEDULE_PAUSE_TIMEOUT, SchedulePauseTimeout};
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_HUMAN_PAUSE};
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::sync::oneshot;

pub(crate) use registry::ActivePauses;
use registry::{AnswerReply, AnswerRequest, PauseRegistration, condition_unmet};

use super::{Pages, in_call, pattern_of};
use crate::browser_run::BrowserRun;
use crate::cdp::CdpPage;
use crate::cdp::live_view::WatchedTabs;
use crate::guard::{self, Awaited, Wait, Window};
use crate::page_events::HumanPauseEventHold;
use crate::page_functions::{self, Returned};
use crate::sessions::{OpenPage, PageEvent};
use crate::sync::Mutex;
use crate::url_pattern::UrlPattern;

/// What an Agent's own Human pause returns to its model as that action's
/// outcome, failing no call on answer, decline, or timeout (ADR 0100).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Agent pause outcome entry point exercised by pause::tests until #976 wires agent.human_pause (ADR 0100)"
    )
)]
pub(crate) enum AgentPauseOutcome {
    /// A person answered "Done" / "Hand back" or the `until` condition held.
    Answered {
        /// Whether `until` or a person ended the pause.
        resolved_by: PauseResolvedBy,
        /// Who answered, when a person ended it.
        person: Option<String>,
        /// How long the pause waited, in milliseconds.
        waited: u64,
    },
    /// A person declined the pause, with an optional note.
    Declined {
        /// Who declined the pause.
        person: Option<String>,
        /// Why, when given.
        note: Option<String>,
        /// How long the pause waited, in milliseconds.
        waited: u64,
    },
    /// `timeout.human_pause` elapsed without an answer.
    TimedOut {
        /// How long the pause waited, in milliseconds.
        waited: u64,
    },
}

/// Whether `finish_pause` runs `judge_after_pause` when a person ends the
/// pause, or lets the caller (such as the Challenge ladder) judge the page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PauseJudge {
    AfterPause,
    CallerJudges,
}

/// Adds the handlers of `page.pause`, `page.pause_answer`,
/// `human_pause.answer`, and `needs_you.answer_approval`.
pub(super) fn with_pause_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let (pausing, answering, human_answering, approving) =
        (pages.clone(), pages.clone(), pages.clone(), pages.clone());
    contribution
        .with_handler(Handler::new(
            &PAGE_PAUSE,
            move |params: PagePauseParams, context: CallContext| {
                let pages = pausing.clone();
                in_call((PAGE_PAUSE.name, context.form()), async move {
                    Box::pin(pages.pause(params, context)).await
                })
            },
        ))
        .with_handler(Handler::new(
            &PAGE_PAUSE_ANSWER,
            move |params: PagePauseAnswerParams, context: CallContext| {
                let pages = answering.clone();
                async move { pages.answer_pause(params, context).await }
            },
        ))
        .with_handler(Handler::new(
            &HUMAN_PAUSE_ANSWER,
            move |params: HumanPauseAnswerParams, context: CallContext| {
                let pages = human_answering.clone();
                async move { pages.answer_human_pause(params, context).await }
            },
        ))
        .with_handler(Handler::new(
            &NEEDS_YOU_ANSWER_APPROVAL,
            move |params: NeedsYouAnswerApprovalParams, context: CallContext| {
                let pages = approving.clone();
                async move { pages.answer_approval(params, &context) }
            },
        ))
}

/// Compiled `until` condition for a Human pause.
enum CompiledUntil {
    Visible { locator: Box<LocatorQuery> },
    Url { pattern: UrlPattern, text: String },
}

impl CompiledUntil {
    fn compile(until: PauseUntil) -> Result<Self, CallError> {
        match until {
            PauseUntil::Visible { locator } => {
                crate::locator::validate(crate::locator::LocatorRef::of_query(&locator))?;
                Ok(Self::Visible {
                    locator: Box::new(locator),
                })
            }
            PauseUntil::Url { url } => {
                let text = format!("{url:?}");
                let pattern = pattern_of(&url)?;
                Ok(Self::Url { pattern, text })
            }
        }
    }

    fn description(&self, form: Form) -> String {
        match self {
            Self::Visible { locator } => format!(
                "visible: {}",
                crate::locator::render(form, crate::locator::LocatorRef::of_query(locator), None)
            ),
            Self::Url { text, .. } => format!("url: {text}"),
        }
    }

    /// Returns whether this condition currently holds on `page` right now.
    async fn holds_now(&self, page: &OpenPage, form: Form) -> bool {
        match self {
            Self::Visible { locator } => {
                let wait = Wait {
                    operation: PAGE_PAUSE.name,
                    locator: crate::locator::LocatorRef::of_query(locator),
                    awaited: Awaited::State(ElementState::Visible),
                    window: Some(Window {
                        limit: page.action_timeout.0.clone(),
                        duration: Duration::from_millis(50),
                        spent: Duration::ZERO,
                        progress: None,
                    }),
                    form,
                    owner: &page.owner,
                    test_id_attribute: &page.test_id_attribute,
                };
                guard::wait(&page.driver, wait, &page.clock).await.is_ok()
            }
            Self::Url { pattern, .. } => {
                let prepared =
                    page_functions::prepare("window.location.href", None, World::Isolated);
                let Ok(reads) = page.owner.reads().await else {
                    return false;
                };
                let Ok(returned) = reads.evaluate(&prepared, PAGE_PAUSE.name).await else {
                    return false;
                };
                matches!(
                    returned,
                    Returned::Walked(Value::String(ref current)) if pattern.matches(current)
                )
            }
        }
    }

    /// Waits until this condition holds on `page`, returning `Ok(())` once it
    /// does or `Err(CallError)` if the wait cannot continue.
    async fn wait(&self, page: &OpenPage, form: Form) -> Result<(), CallError> {
        match self {
            Self::Visible { locator } => {
                let wait = Wait {
                    operation: PAGE_PAUSE.name,
                    locator: crate::locator::LocatorRef::of_query(locator),
                    awaited: Awaited::State(ElementState::Visible),
                    window: None,
                    form,
                    owner: &page.owner,
                    test_id_attribute: &page.test_id_attribute,
                };
                guard::wait(&page.driver, wait, &page.clock).await?;
                Ok(())
            }
            Self::Url { pattern, .. } => {
                if self.holds_now(page, form).await {
                    return Ok(());
                }
                let deadline = page.owner.wait_deadline(Some(None))?;
                page.owner
                    .wait_for_url(pattern.clone(), LoadState::DomContentLoaded, deadline)
                    .await?;
                Ok(())
            }
        }
    }
}

/// How the inner pause loop ended.
enum PauseOutcome {
    Condition {
        waited: u64,
    },
    Person {
        answer: PauseAnswer,
        person: String,
        waited: u64,
    },
    Declined {
        person: String,
        note: Option<String>,
        waited: u64,
    },
    Timeout {
        error: CallError,
        waited: u64,
    },
}

/// Tracks the start time and count of events withheld from model Clients
/// across a Human pause, shared between `wait_for_resolution`, `finish_pause`,
/// and `CancelTrace` so every exit path marks the gap in `trace/pauses.jsonl`
/// (ADR 0092).
#[derive(Clone)]
struct PauseGap {
    since: Timestamp,
    withheld: Arc<Mutex<u64>>,
}

impl PauseGap {
    fn new(since: std::time::SystemTime) -> Self {
        Self {
            since: Timestamp::try_from(since).unwrap_or(Timestamp::UNIX_EPOCH),
            withheld: Arc::new(Mutex::new(0)),
        }
    }

    fn withheld(&self) -> u64 {
        self.withheld.lock_on_drop().map_or(0, |guard| *guard)
    }
}

/// Releases both event holds when `wait_for_resolution` exits (normally or by
/// cancellation) and records the total withheld count on [`PauseGap`].
struct ReleaseGap {
    page_events: Option<HumanPauseEventHold>,
    stream: Option<ModelScopeHold>,
    withheld: Arc<Mutex<u64>>,
}

impl Drop for ReleaseGap {
    fn drop(&mut self) {
        let page_count = self
            .page_events
            .take()
            .map_or(0, HumanPauseEventHold::finish);
        let stream_count = self.stream.take().map_or(0, ModelScopeHold::finish);
        if let Some(mut total) = self.withheld.lock_on_drop() {
            *total += page_count + stream_count;
        }
    }
}

/// Typed ending of a Human pause, shared between `trace/pauses.jsonl` and the
/// Run trace Timeline without serializing into and re-deserializing from
/// `serde_json::Value`.
enum PauseEnd<'a> {
    Condition,
    Done {
        person: &'a str,
    },
    HandBack {
        person: &'a str,
    },
    Declined {
        person: &'a str,
        note: Option<&'a str>,
    },
    Timeout,
    Cancelled,
    CallCancelled {
        details: CallCancelledDetails,
    },
    Error {
        code: &'a str,
    },
}

impl PauseEnd<'_> {
    fn pauses_log_fields(&self) -> (&'static str, Value) {
        match self {
            Self::Condition => ("condition", json!({})),
            Self::Done { person } => ("done", json!({ "person": person })),
            Self::HandBack { person } => ("hand_back", json!({ "person": person })),
            Self::Declined { person, note } => match note {
                Some(note) => ("declined", json!({ "person": person, "note": note })),
                None => ("declined", json!({ "person": person })),
            },
            Self::Timeout => ("timeout", json!({})),
            Self::Cancelled => ("cancelled", json!({})),
            Self::CallCancelled { details } => (
                "stopped",
                json!({
                    "by": details.by,
                    "closed": details.closed,
                    "person": details.person,
                }),
            ),
            Self::Error { code } => ("stopped", json!({ "error": code })),
        }
    }

    fn into_timeline_record(
        self,
        session: &SessionId,
        page_id: &PageId,
        form: Form,
        reason: Option<&str>,
        until: Option<&str>,
        waited: u64,
    ) -> TimelineRecord {
        let (pause_ended, cancelled, call_cancelled, outcome, actor, message) = match self {
            Self::Condition => (
                Some(TimelinePauseEnded::Condition),
                None,
                None,
                "ok",
                None,
                until.map(str::to_owned),
            ),
            Self::Done { person } => (
                Some(TimelinePauseEnded::Done),
                None,
                None,
                "ok",
                Some(person.to_owned()),
                until.map(str::to_owned),
            ),
            Self::HandBack { person } => (
                Some(TimelinePauseEnded::HandBack),
                None,
                None,
                "ok",
                Some(person.to_owned()),
                until.map(str::to_owned),
            ),
            Self::Declined { person, note } => (
                Some(TimelinePauseEnded::Declined),
                None,
                None,
                HUMAN_PAUSE_DECLINED.name,
                Some(person.to_owned()),
                note.or(until).map(str::to_owned),
            ),
            Self::Timeout => (
                Some(TimelinePauseEnded::Timeout),
                None,
                None,
                "deadline_exceeded",
                None,
                until.map(str::to_owned),
            ),
            Self::Cancelled => (
                Some(TimelinePauseEnded::Cancelled),
                Some(true),
                None,
                "cancelled",
                None,
                until.map(str::to_owned),
            ),
            Self::CallCancelled { details } => {
                let actor = details.person.clone();
                (
                    Some(TimelinePauseEnded::CallCancelled),
                    None,
                    Some(details),
                    CALL_CANCELLED.name,
                    actor,
                    until.map(str::to_owned),
                )
            }
            Self::Error { code } => (None, None, None, code, None, until.map(str::to_owned)),
        };
        TimelineRecord {
            page_id: Some(page_id.0.clone()),
            session_id: Some(session.0.clone()),
            name: Some(naming::timeline_call(form, PAGE_PAUSE.name)),
            operation: Some(PAGE_PAUSE.name.to_owned()),
            client_form: Some(form),
            duration_ms: Some(waited),
            outcome: Some(outcome.to_owned()),
            cancelled,
            call_cancelled,
            pause_ended,
            reason: reason.map(str::to_owned),
            actor,
            message,
            ..TimelineRecord::new(TimelineKind::HumanPause)
        }
    }
}

/// Writes a `cancelled` or Connection-close `call_cancelled` entry to
/// `trace/pauses.jsonl` and the Timeline if the `page.pause` future is dropped
/// before `finish_pause` writes its outcome.
struct CancelTrace {
    run: Arc<BrowserRun>,
    session: SessionId,
    page_id: PageId,
    form: Form,
    reason: Option<String>,
    until: Option<String>,
    started: tokio::time::Instant,
    gap: PauseGap,
    closing: Option<ConnectionClosing>,
    pause_recorded: bool,
    timeline_recorded: bool,
}

impl Drop for CancelTrace {
    fn drop(&mut self) {
        if self.pause_recorded && self.timeline_recorded {
            return;
        }
        let waited = millis(self.run.identity.clock().now() - self.started);
        let ended_at =
            Timestamp::try_from(self.run.identity.point_in_time()).unwrap_or(Timestamp::UNIX_EPOCH);
        let close_error = self.closing.as_ref().and_then(ConnectionClosing::error);
        let end = match close_error.as_ref() {
            Some(error) => pause_end_for_error(error).0,
            None => PauseEnd::Cancelled,
        };
        let entry = if self.pause_recorded {
            None
        } else {
            let (ended, extra) = end.pauses_log_fields();
            Some(trace_entry(
                &self.session,
                &self.page_id,
                self.reason.as_deref(),
                self.until.as_deref(),
                ended,
                waited,
                (&self.gap, ended_at),
                extra,
            ))
        };
        if !self.timeline_recorded {
            self.run
                .trace
                .timeline_try_enqueue(end.into_timeline_record(
                    &self.session,
                    &self.page_id,
                    self.form,
                    self.reason.as_deref(),
                    self.until.as_deref(),
                    waited,
                ));
        }
        if let Some(entry) = entry {
            let trace = self.run.trace.clone();
            self.run.identity.spawn(async move {
                if let Err(error) = trace.pause(entry).await {
                    tracing::warn!(%error, "could not record cancelled Human pause in Run trace");
                }
            });
        }
    }
}

/// Output of `run_pause_wait`, keeping `cancel_trace` armed until
/// `finish_pause` / `pause_for_agent` finishes writing both `trace/pauses.jsonl`
/// and the Timeline.
struct PauseWaitOutput {
    page: OpenPage,
    page_id: PageId,
    reason: Option<String>,
    until_text: Option<String>,
    started: tokio::time::Instant,
    gap: PauseGap,
    call_result: Result<PauseOutcome, CallError>,
    cancel_trace: CancelTrace,
}

impl Pages {
    /// Waits for a person on `params.page_id` (ADRs 0092 and 0113).
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_PAUSE.name, run_id = tracing::field::Empty))]
    pub(super) async fn pause(
        &self,
        params: PagePauseParams,
        context: CallContext,
    ) -> Result<HumanPauseResult, CallError> {
        let recorded = context.timeline_recorded_flag();
        let closing = Some(context.connection_closing());
        Box::pin(self.pause_with_details(
            params,
            context.form(),
            PauseOrigin::Program,
            None,
            PauseJudge::AfterPause,
            recorded,
            closing,
        ))
        .await
    }

    /// Waits for a person on `params.page_id` using the caller's [`Form`],
    /// explicit [`PauseOrigin`], and optional calling Connection's
    /// [`ConnectionClosing`] handle so Connection close or `daemon.stop`
    /// records `call_cancelled` rather than program cancel.
    pub(super) async fn pause_with_origin_closing(
        &self,
        params: PagePauseParams,
        form: Form,
        raised_by: PauseOrigin,
        closing: Option<ConnectionClosing>,
    ) -> Result<HumanPauseResult, CallError> {
        Box::pin(self.pause_with_details(
            params,
            form,
            raised_by,
            None,
            PauseJudge::AfterPause,
            None,
            closing,
        ))
        .await
    }

    /// Waits for a person on `params.page_id` without running
    /// `judge_after_pause` when the pause ends, leaving the Page check to the
    /// caller (used by the Challenge ladder, #1067).
    pub(super) async fn pause_without_rejudge(
        &self,
        params: PagePauseParams,
        form: Form,
        raised_by: PauseOrigin,
    ) -> Result<HumanPauseResult, CallError> {
        Box::pin(self.pause_with_details(
            params,
            form,
            raised_by,
            None,
            PauseJudge::CallerJudges,
            None,
            None,
        ))
        .await
    }

    /// Waits for a person on a `consent.on_wall: ask` Human pause for `domain`,
    /// exposing `this_run` and `always` in `human_pause.answer` and
    /// `needs-you answer` (ADR 0048).
    pub(super) async fn pause_consent_wall(
        &self,
        params: PagePauseParams,
        form: Form,
        domain: String,
        closing: Option<ConnectionClosing>,
    ) -> Result<HumanPauseResult, CallError> {
        Box::pin(self.pause_with_details(
            params,
            form,
            PauseOrigin::Engine {
                step: EngineStep::Approval,
            },
            Some(domain),
            PauseJudge::AfterPause,
            None,
            closing,
        ))
        .await
    }

    /// Waits for a person on an Agent's own Human pause (`agent.human_pause`,
    /// ADR 0100): answer, decline with note, and timeout return as
    /// [`AgentPauseOutcome`] and fail no call. Only a closed page/browser/Run
    /// returns `Err(CallError)` (`call_cancelled`).
    ///
    /// # Errors
    ///
    /// Returns `Err(CallError)` if `params` are invalid, the page is closed,
    /// or the browser/Run closes while waiting.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future unregisters the pause from "Needs you" and the Live
    /// view and records a `cancelled` entry in the Run trace.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Agent pause entry point exercised by pause::tests until #976 wires agent.human_pause (ADR 0100)"
        )
    )]
    pub(crate) async fn pause_for_agent(
        &self,
        params: PagePauseParams,
        form: Form,
    ) -> Result<AgentPauseOutcome, CallError> {
        let PauseWaitOutput {
            page,
            page_id,
            reason,
            until_text,
            started,
            gap,
            call_result,
            mut cancel_trace,
        } = self
            .run_pause_wait(params, form, PauseOrigin::Agent, None, None, None)
            .await?;
        let ctx = PauseTraceCtx {
            page: &page,
            page_id: &page_id,
            form,
            reason: reason.as_deref(),
            until: until_text.as_deref(),
            gap: &gap,
        };
        match call_result {
            Ok(PauseOutcome::Condition { waited }) => {
                record_trace(ctx, PauseEnd::Condition, waited, &mut cancel_trace).await;
                self.judge_after_pause(&page, &page_id).await?;
                Ok(AgentPauseOutcome::Answered {
                    resolved_by: PauseResolvedBy::Condition,
                    person: None,
                    waited,
                })
            }
            Ok(PauseOutcome::Person {
                answer,
                person,
                waited,
            }) => {
                let end = match answer {
                    PauseAnswer::Done => PauseEnd::Done { person: &person },
                    PauseAnswer::HandBack => PauseEnd::HandBack { person: &person },
                    PauseAnswer::Decline => PauseEnd::Declined {
                        person: &person,
                        note: None,
                    },
                };
                self.record_person_end(ctx, end, waited, &person, None, &mut cancel_trace)
                    .await;
                self.judge_after_pause(&page, &page_id).await?;
                Ok(AgentPauseOutcome::Answered {
                    resolved_by: PauseResolvedBy::Person,
                    person: Some(person),
                    waited,
                })
            }
            Ok(PauseOutcome::Declined {
                person,
                note,
                waited,
            }) => {
                self.record_person_end(
                    ctx,
                    PauseEnd::Declined {
                        person: &person,
                        note: note.as_deref(),
                    },
                    waited,
                    &person,
                    note.as_deref(),
                    &mut cancel_trace,
                )
                .await;
                Ok(AgentPauseOutcome::Declined {
                    person: Some(person),
                    note,
                    waited,
                })
            }
            Ok(PauseOutcome::Timeout { waited, .. }) => {
                record_trace(ctx, PauseEnd::Timeout, waited, &mut cancel_trace).await;
                Ok(AgentPauseOutcome::TimedOut { waited })
            }
            Err(error) => {
                record_stopped_error(ctx, started, &error, &mut cancel_trace).await;
                Err(error)
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper sharing pause lifecycle parameters across pause entry points"
    )]
    async fn pause_with_details(
        &self,
        params: PagePauseParams,
        form: Form,
        raised_by: PauseOrigin,
        consent_domain: Option<String>,
        judge: PauseJudge,
        timeline_recorded: Option<Arc<crate::sync::AtomicBool>>,
        closing: Option<ConnectionClosing>,
    ) -> Result<HumanPauseResult, CallError> {
        let PauseWaitOutput {
            page,
            page_id,
            reason,
            until_text,
            started,
            gap,
            call_result,
            mut cancel_trace,
        } = self
            .run_pause_wait(
                params,
                form,
                raised_by,
                consent_domain,
                timeline_recorded,
                closing,
            )
            .await?;
        let ctx = PauseTraceCtx {
            page: &page,
            page_id: &page_id,
            form,
            reason: reason.as_deref(),
            until: until_text.as_deref(),
            gap: &gap,
        };
        self.finish_pause(ctx, started, call_result, judge, &mut cancel_trace)
            .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper assembling wait state and armed CancelTrace"
    )]
    async fn run_pause_wait(
        &self,
        params: PagePauseParams,
        form: Form,
        raised_by: PauseOrigin,
        consent_domain: Option<String>,
        timeline_recorded: Option<Arc<crate::sync::AtomicBool>>,
        closing: Option<ConnectionClosing>,
    ) -> Result<PauseWaitOutput, CallError> {
        let compiled_until = params.until.map(CompiledUntil::compile).transpose()?;
        let page = self.sessions.page(&params.page_id).await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let deadline = pause_deadline(&page, params.timeout)?;
        let until_text = compiled_until.as_ref().map(|until| until.description(form));

        if let Some(reason) = &params.reason {
            tracing::info!(
                run_id = %page.run.identity.id().as_str(),
                page_id = %params.page_id.0,
                %reason,
                "Human pause waiting for a person"
            );
        }

        page.run.trace.ensure_timeline_writer().await;
        if page.run.trace.is_timeline_active()
            && let Some(flag) = timeline_recorded
        {
            flag.store(true, crate::sync::Ordering::Release);
        }

        let started = page.clock.now();
        let gap = PauseGap::new(page.run.identity.point_in_time());
        let cancel_trace = CancelTrace {
            run: Arc::clone(&page.run),
            session: page.session.clone(),
            page_id: params.page_id.clone(),
            form,
            reason: params.reason.clone(),
            until: until_text.clone(),
            started,
            gap: gap.clone(),
            closing,
            pause_recorded: false,
            timeline_recorded: false,
        };

        let pauses = self.pauses.clone();
        let watched = self.sessions.watched();
        let page_id = params.page_id.clone();
        let reason = params.reason.clone();
        let until_for_progress = until_text.clone();
        let withheld = Arc::clone(&gap.withheld);

        let call_result = Box::pin(page.life.call(
            PageEvent::Pause,
            Box::pin(wait_for_resolution(
                &page,
                &pauses,
                watched,
                &page_id,
                reason,
                until_for_progress,
                compiled_until.as_ref(),
                deadline.as_ref(),
                form,
                raised_by,
                consent_domain,
                withheld,
                self.blocks.as_ref(),
            )),
        ))
        .await;

        Ok(PauseWaitOutput {
            page,
            page_id: params.page_id,
            reason: params.reason,
            until_text,
            started,
            gap,
            call_result,
            cancel_trace,
        })
    }

    async fn record_person_end(
        &self,
        ctx: PauseTraceCtx<'_>,
        end: PauseEnd<'_>,
        waited: u64,
        person: &str,
        note: Option<&str>,
        cancel_trace: &mut CancelTrace,
    ) {
        let ended = end.pauses_log_fields().0;
        let mut audit_details = json!({
            "session": ctx.page.session.0,
            "page": ctx.page_id.0,
            "ended": ended,
            "person": person,
        });
        if let Some(note) = note {
            audit_details["note"] = json!(note);
        }
        record_trace(ctx, end, waited, cancel_trace).await;
        record_audit(
            ctx.page,
            ctx.page_id,
            Actor::Person {
                name: person.to_owned(),
            },
            audit_details,
        )
        .await;
    }

    async fn finish_pause(
        &self,
        ctx: PauseTraceCtx<'_>,
        started: tokio::time::Instant,
        call_result: Result<PauseOutcome, CallError>,
        judge: PauseJudge,
        cancel_trace: &mut CancelTrace,
    ) -> Result<HumanPauseResult, CallError> {
        match call_result {
            Ok(PauseOutcome::Condition { waited }) => {
                record_trace(ctx, PauseEnd::Condition, waited, cancel_trace).await;
                if judge == PauseJudge::AfterPause {
                    self.judge_after_pause(ctx.page, ctx.page_id).await?;
                }
                Ok(HumanPauseResult {
                    resolved_by: PauseResolvedBy::Condition,
                    person: None,
                    waited: Duration::from_millis(waited),
                })
            }
            Ok(PauseOutcome::Person {
                answer,
                person,
                waited,
            }) => {
                let end = match answer {
                    PauseAnswer::Done => PauseEnd::Done { person: &person },
                    PauseAnswer::HandBack => PauseEnd::HandBack { person: &person },
                    PauseAnswer::Decline => PauseEnd::Declined {
                        person: &person,
                        note: None,
                    },
                };
                self.record_person_end(ctx, end, waited, &person, None, cancel_trace)
                    .await;
                if judge == PauseJudge::AfterPause {
                    self.judge_after_pause(ctx.page, ctx.page_id).await?;
                }
                Ok(HumanPauseResult {
                    resolved_by: PauseResolvedBy::Person,
                    person: Some(person),
                    waited: Duration::from_millis(waited),
                })
            }
            Ok(PauseOutcome::Declined {
                person,
                note,
                waited,
            }) => {
                self.record_person_end(
                    ctx,
                    PauseEnd::Declined {
                        person: &person,
                        note: note.as_deref(),
                    },
                    waited,
                    &person,
                    note.as_deref(),
                    cancel_trace,
                )
                .await;
                Err(declined(Some(person), note))
            }
            Ok(PauseOutcome::Timeout { error, waited }) => {
                record_trace(ctx, PauseEnd::Timeout, waited, cancel_trace).await;
                Err(error)
            }
            Err(error) => {
                record_stopped_error(ctx, started, &error, cancel_trace).await;
                Err(error)
            }
        }
    }

    /// Runs the deferred Page check on the page left after a Human pause ends
    /// (ADR 0092).
    async fn judge_after_pause(&self, page: &OpenPage, page_id: &PageId) -> Result<(), CallError> {
        self.judge_unjudged_once(page, page_id, Some(PAGE_PAUSE.name))
            .await
            .map_err(|outcome| match outcome {
                super::UnjudgedOutcome::Error(error)
                | super::UnjudgedOutcome::Recoverable { error, .. } => error,
                super::UnjudgedOutcome::Challenge { initial, .. } => {
                    let received = page
                        .owner
                        .response_answered_at(&initial.response.request_id)
                        .unwrap_or_else(|| page.clock.wall());
                    super::blocked::blocked(initial.block, &initial.response, received)
                }
            })
    }

    /// Delivers a person's answer (`Done`, `HandBack`, or `Decline`) to the
    /// Human pause waiting on `params.page_id`.
    async fn answer_pause(
        &self,
        params: PagePauseAnswerParams,
        context: CallContext,
    ) -> Result<PagePauseAnswered, CallError> {
        if params.note.as_deref().is_some_and(|note| {
            note.contains(goodfetch_protocol::settings::WALL_REFETCH_DOMAINS.name)
        }) {
            return Err(crate::walls::refuse_refetch_answer_widening(
                SettingsLayer::Run,
            ));
        }
        if let Some(answered) = self.approvals.answer_for_page(
            &params.page_id,
            params.answer,
            context.person(),
            params.note.clone(),
        ) {
            return Ok(answered);
        }
        let Some((_, sender)) = self.pauses.by_page(&params.page_id) else {
            return Ok(PagePauseAnswered {
                accepted: false,
                reason: Some(format!(
                    "no Human pause is waiting on page `{}`",
                    params.page_id.0
                )),
            });
        };
        let (reply, answered) = oneshot::channel();
        let request = AnswerRequest {
            answer: params.answer,
            person: context.person(),
            note: params.note,
            require_condition_or_page_check: false,
            reply,
        };
        if sender.send(request).await.is_err() {
            return Ok(PagePauseAnswered {
                accepted: false,
                reason: Some("the Human pause already ended".to_owned()),
            });
        }
        Ok(match answered.await {
            Ok(AnswerReply::Accepted) => PagePauseAnswered {
                accepted: true,
                reason: None,
            },
            Ok(AnswerReply::ConditionUnmet { .. }) => PagePauseAnswered {
                accepted: false,
                reason: Some("the pause's `until` condition does not hold yet".to_owned()),
            },
            Ok(AnswerReply::PageCheckFailed) => PagePauseAnswered {
                accepted: false,
                reason: Some("the Session's Page check does not pass yet".to_owned()),
            },
            Err(_) => PagePauseAnswered {
                accepted: false,
                reason: Some("the Human pause ended before accepting the answer".to_owned()),
            },
        })
    }

    /// Delivers a person's answer through `human_pause.answer` (ADRs 0048,
    /// 0056 and 0092): `done` returns `human_pause_condition_unmet` while
    /// `until` does not hold; `always` writes `consent.domains` in user
    /// configuration before resolving a consent-wall pause; `this_run` resolves
    /// it without modifying user configuration.
    async fn answer_human_pause(
        &self,
        params: HumanPauseAnswerParams,
        context: CallContext,
    ) -> Result<HumanPauseAnswered, CallError> {
        if params.note.as_deref().is_some_and(|note| {
            note.contains(goodfetch_protocol::settings::WALL_REFETCH_DOMAINS.name)
        }) {
            return Err(crate::walls::refuse_refetch_answer_widening(
                SettingsLayer::Run,
            ));
        }
        let Some((consent_domain, sender)) = self.pauses.by_id(&params.pause) else {
            if let Some(result) = self.approvals.answer_human_pause(
                &params.pause,
                params.answer,
                context.person(),
                params.note,
            ) {
                return result;
            }
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("no Human pause `{}` is waiting", params.pause),
            ));
        };
        let (pause_answer, persisted_domain) =
            resolve_human_pause_choice(&params.pause, params.answer, consent_domain, &context)
                .await?;
        let (reply, answered) = oneshot::channel();
        let request = AnswerRequest {
            answer: pause_answer,
            person: context.person(),
            note: params.note,
            require_condition_or_page_check: false,
            reply,
        };
        if sender.send(request).await.is_err() {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("Human pause `{}` already ended", params.pause),
            ));
        }
        match answered.await {
            Ok(AnswerReply::Accepted) => Ok(HumanPauseAnswered {
                pause: params.pause,
                accepted: true,
                persisted_domain,
            }),
            Ok(AnswerReply::ConditionUnmet { until }) => {
                Err(condition_unmet(&params.pause, &until))
            }
            Ok(AnswerReply::PageCheckFailed) => Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "Human pause `{}` cannot end yet: the Session's Page check does not pass",
                    params.pause
                ),
            )),
            Err(_) => Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "Human pause `{}` ended before accepting the answer",
                    params.pause
                ),
            )),
        }
    }

    /// Delivers a person's answer to a pending `approval_requested` Human pause.
    fn answer_approval(
        &self,
        params: NeedsYouAnswerApprovalParams,
        context: &CallContext,
    ) -> Result<ApprovalAnswered, CallError> {
        if params.note.as_deref().is_some_and(|note| {
            note.contains(goodfetch_protocol::settings::WALL_REFETCH_DOMAINS.name)
        }) {
            return Err(crate::walls::refuse_refetch_answer_widening(
                SettingsLayer::Run,
            ));
        }
        Ok(self
            .approvals
            .answer(&params.id, params.approve, context.person(), params.note))
    }
}

/// Holds the page's lease wait and progress entry together for an active Human
/// pause so `lease` always drops before `progress` (ADRs 0092 and 0102): on
/// entry `lease` is acquired before `progress` is published, and on every exit
/// path (Done, `HandBack`, Decline, Timeout, page/browser close, or `$/cancel`)
/// `lease` clears `in_human_pause` and renews the lease before `progress`
/// removes the pause and wakes `run.progress` readers.
struct ActivePauseHold<P = PauseHeld> {
    lease: Option<PermitWait>,
    _progress: P,
}

impl<P> Drop for ActivePauseHold<P> {
    fn drop(&mut self) {
        // Explicit drop order: clear `in_human_pause` and end the lease hold
        // before `self._progress` drops and wakes `run.progress` readers.
        drop(self.lease.take());
    }
}

/// Maps a `human_pause.answer` choice to a `PauseAnswer` and persists
/// `consent.domains` when `always` is selected for a consent-wall pause.
async fn resolve_human_pause_choice(
    pause: &str,
    choice: HumanPauseAnswerChoice,
    consent_domain: Option<String>,
    context: &CallContext,
) -> Result<(PauseAnswer, Option<String>), CallError> {
    match choice {
        HumanPauseAnswerChoice::Done => Ok((PauseAnswer::Done, None)),
        HumanPauseAnswerChoice::Decline => Ok((PauseAnswer::Decline, None)),
        HumanPauseAnswerChoice::ThisRun => {
            if consent_domain.is_none() {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "Human pause `{pause}` is not a consent-wall pause and does not accept `this_run`"
                    ),
                ));
            }
            Ok((PauseAnswer::Done, None))
        }
        HumanPauseAnswerChoice::Always => {
            let Some(domain) = consent_domain else {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "Human pause `{pause}` is not a consent-wall pause and does not accept `always`"
                    ),
                ));
            };
            let allowed =
                goodfetch_engine::allow_consent_domain_for_context(&domain, context).await?;
            Ok((PauseAnswer::Done, Some(allowed.domain)))
        }
        HumanPauseAnswerChoice::Approve
        | HumanPauseAnswerChoice::AddDomain
        | HumanPauseAnswerChoice::ApproveReimport => Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "Human pause `{pause}` is not an approval pause and does not accept `{choice:?}`"
            ),
        )),
    }
}

/// Holds the page's browser, lease, and progress entry while waiting for
/// `until`, a person's answer, or `deadline`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper splitting the pause wait loop out of `Pages::pause`"
)]
async fn wait_for_resolution(
    page: &OpenPage,
    pauses: &ActivePauses,
    watched: WatchedTabs,
    page_id: &PageId,
    reason: Option<String>,
    until_for_progress: Option<String>,
    compiled_until: Option<&CompiledUntil>,
    deadline: Option<&Deadline>,
    form: Form,
    raised_by: PauseOrigin,
    consent_domain: Option<String>,
    withheld: Arc<Mutex<u64>>,
    blocks: &dyn crate::blocks::BlockClassifier,
) -> Result<PauseOutcome, CallError> {
    let _pool_hold = page.hold(PageHold::Held);
    let lease_hold = page.lease().map(|lease| lease.pause_wait());
    let (page_events_hold, stream_hold) = page.owner.hold_for_human_pause(page_id);
    let _gap_hold = ReleaseGap {
        page_events: Some(page_events_hold),
        stream: Some(stream_hold),
        withheld,
    };
    let since = page.run.identity.point_in_time();
    let pause_started = page.clock.now();
    let deadline_at = deadline.map(|limit| since + limit.duration());
    let progress_held = page.run.progress.pause(HumanPause {
        session: page.session.0.clone(),
        page: page_id.0.clone(),
        reason: reason.clone(),
        until: until_for_progress.clone(),
        raised_by: raised_by.clone(),
        since,
        deadline: deadline_at,
    });
    let _active_pause = ActivePauseHold {
        lease: lease_hold,
        _progress: progress_held,
    };
    let (pause_id, mut answers, _slot) = pauses.register(
        PauseRegistration {
            run_id: page.run.identity.id().clone(),
            session_id: page.session.clone(),
            page_id: page_id.clone(),
            reason: reason.clone(),
            until: until_for_progress.clone(),
            raised_by,
            since,
            deadline: deadline_at,
            consent_domain,
        },
        watched,
    );
    dispatch_pause_waiting_notification(
        page,
        page_id,
        &pause_id,
        reason.as_deref(),
        until_for_progress.as_deref(),
        since,
    );

    let mut until_fut = std::pin::pin!(wait_until_opt(page, form, compiled_until));
    let mut timer_fut = std::pin::pin!(wait_deadline_opt(page, deadline));

    loop {
        tokio::select! {
            biased;
            matched = &mut until_fut => {
                matched?;
                let waited = millis(page.clock.now() - pause_started);
                return Ok(PauseOutcome::Condition { waited });
            }
            Some(req) = answers.recv() => {
                if let Some(outcome) = handle_answer_request(
                    page,
                    page_id,
                    form,
                    compiled_until,
                    pause_started,
                    blocks,
                    req,
                )
                .await
                {
                    return Ok(outcome);
                }
            }
            () = &mut timer_fut => {
                let elapsed = page.clock.now() - pause_started;
                let waited = millis(elapsed);
                let limit = deadline
                    .expect("invariant: timer fired only when deadline is Some");
                return Ok(PauseOutcome::Timeout {
                    error: limit.exceeded(WaitedFor::ANSWER, elapsed),
                    waited,
                });
            }
        }
    }
}

async fn wait_until_opt(
    page: &OpenPage,
    form: Form,
    compiled_until: Option<&CompiledUntil>,
) -> Result<(), CallError> {
    match compiled_until {
        Some(until) => until.wait(page, form).await,
        None => std::future::pending().await,
    }
}

async fn wait_deadline_opt(page: &OpenPage, deadline: Option<&Deadline>) {
    match deadline {
        Some(limit) => page.clock.sleep(limit.duration()).await,
        None => std::future::pending().await,
    }
}

#[derive(Clone, Copy)]
struct PauseTraceCtx<'a> {
    page: &'a OpenPage,
    page_id: &'a PageId,
    form: Form,
    reason: Option<&'a str>,
    until: Option<&'a str>,
    gap: &'a PauseGap,
}

async fn record_stopped_error(
    ctx: PauseTraceCtx<'_>,
    started: tokio::time::Instant,
    error: &CallError,
    cancel_trace: &mut CancelTrace,
) {
    let waited = millis(ctx.page.clock.now() - started);
    let (end, browser_closed) = pause_end_for_error(error);
    let closed_value = match &end {
        PauseEnd::CallCancelled { details } => details.closed.clone(),
        _ => None,
    };
    record_trace(ctx, end, waited, cancel_trace).await;
    if browser_closed {
        let audit_details = json!({
            "session": ctx.page.session.0,
            "page": ctx.page_id.0,
            "ended": "stopped",
            "by": "browser",
            "closed": closed_value,
        });
        record_audit(ctx.page, ctx.page_id, Actor::Engine, audit_details).await;
    }
}

fn dispatch_pause_waiting_notification(
    page: &OpenPage,
    page_id: &PageId,
    pause_id: &str,
    reason: Option<&str>,
    until: Option<&str>,
    since: std::time::SystemTime,
) {
    let notification = goodfetch_engine::notification::human_pause_waiting_notification(
        pause_id,
        page.run.identity.id(),
        page.run.engine.product(),
        &page.session,
        page_id,
        reason,
        until,
        since,
    );
    let engine = page.run.engine.clone();
    page.run.identity.spawn(async move {
        let _ = engine.dispatch_notification(notification).await;
    });
}

/// Handles one person's answer to an active Human pause, returning `Some`
/// when the answer resolves the pause or `None` when `until` or the Session's
/// Page check still fails.
async fn handle_answer_request(
    page: &OpenPage,
    page_id: &PageId,
    form: Form,
    compiled_until: Option<&CompiledUntil>,
    pause_started: tokio::time::Instant,
    blocks: &dyn crate::blocks::BlockClassifier,
    req: registry::AnswerRequest,
) -> Option<PauseOutcome> {
    match req.answer {
        PauseAnswer::Decline => {
            let _ = req.reply.send(AnswerReply::Accepted);
            let waited = millis(page.clock.now() - pause_started);
            Some(PauseOutcome::Declined {
                person: req.person,
                note: req.note,
                waited,
            })
        }
        PauseAnswer::Done | PauseAnswer::HandBack => {
            let holds = match compiled_until {
                Some(until) => until.holds_now(page, form).await,
                None => true,
            };
            if !holds {
                let until = compiled_until
                    .map(|until| until.description(form))
                    .unwrap_or_default();
                let _ = req.reply.send(AnswerReply::ConditionUnmet { until });
                return None;
            }
            if req.answer == PauseAnswer::HandBack {
                let status = page_check_status_now(page, page_id, blocks).await;
                let allowed = hand_back_allowed(
                    compiled_until.is_some(),
                    status,
                    req.require_condition_or_page_check,
                );
                if !allowed {
                    let _ = req.reply.send(AnswerReply::PageCheckFailed);
                    return None;
                }
            }
            let _ = req.reply.send(AnswerReply::Accepted);
            let waited = millis(page.clock.now() - pause_started);
            Some(PauseOutcome::Person {
                answer: req.answer,
                person: req.person,
                waited,
            })
        }
    }
}

/// Decides whether a `hand_back` whose `until` (when present) already holds
/// may resolve the waiting Human pause (ADRs 0031, 0092; F-03).
const fn hand_back_allowed(
    has_until: bool,
    page_check: crate::recovery::DeclaredPageCheckStatus,
    require_condition_or_page_check: bool,
) -> bool {
    use crate::recovery::DeclaredPageCheckStatus;
    match page_check {
        DeclaredPageCheckStatus::Failed => false,
        DeclaredPageCheckStatus::Passed => true,
        DeclaredPageCheckStatus::NotDeclared => !require_condition_or_page_check || has_until,
    }
}

/// Evaluates `page`'s current document against its Session's declared
/// `session.page_check` (ADRs 0031 and 0092; F-03, F-04).
///
/// Returns `NotDeclared` without touching CDP when no active check is declared,
/// and fails closed (`Failed`) when an active check is declared and
/// `document_url` cannot be read.
async fn page_check_status_now(
    page: &OpenPage,
    page_id: &PageId,
    blocks: &dyn crate::blocks::BlockClassifier,
) -> crate::recovery::DeclaredPageCheckStatus {
    let has_active = page.page_check.has_active_declared();
    let url = if has_active {
        crate::page_reads::document_url(&CdpPage::of(&page.driver))
            .await
            .ok()
    } else {
        None
    };
    let Some(url) = resolve_page_check_url(has_active, url) else {
        return if has_active {
            crate::recovery::DeclaredPageCheckStatus::Failed
        } else {
            crate::recovery::DeclaredPageCheckStatus::NotDeclared
        };
    };
    let response = goodfetch_protocol::page::PageResponse {
        url: url.clone(),
        status: 200,
        status_text: "OK".to_owned(),
        headers: std::collections::BTreeMap::new(),
        encoding: None,
        from_service_worker: false,
        request_id: format!("hand-back-{}", page_id.0),
        redirect_chain: Vec::new(),
    };
    let judging =
        super::arrival::judging_unsent(page, page_id, &url, Some(PAGE_PAUSE.name), blocks);
    crate::recovery::declared_page_check_status(&judging, &response).await
}

fn resolve_page_check_url(has_active_check: bool, url: Option<String>) -> Option<String> {
    if !has_active_check {
        return None;
    }
    url
}

/// Resolves the deadline for `page.pause` from the call's `timeout` argument,
/// the Run's `timeout.human_pause` setting, and (when configured for a
/// scheduled run) `schedule.pause_timeout` (ADRs 0036, 0080 and 0092).
#[expect(
    clippy::option_option,
    reason = "three states (ADR 0080): absent for `timeout.human_pause`, `null` for none, a value"
)]
fn pause_deadline(
    page: &OpenPage,
    timeout: Option<Option<u64>>,
) -> Result<Option<Deadline>, CallError> {
    /// Fallback cap for `schedule.pause_timeout: "next_occurrence"` when the
    /// Schedule does not supply a closer due timestamp (24 hours, ADR 0036).
    const AFTER_RUN_PAUSE_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1_000;

    let resolved = page
        .run
        .identity
        .settings()
        .map(goodfetch_engine::settings::RunSettings::resolved);
    let base = match timeout {
        Some(None) => None,
        Some(Some(ms)) => Some(Deadline::argument(&TIMEOUT_HUMAN_PAUSE, ms)?),
        None => match resolved {
            None => Some(Deadline::declared(&TIMEOUT_HUMAN_PAUSE)),
            Some(resolved) => match resolved.effective(&TIMEOUT_HUMAN_PAUSE) {
                // `timeout.human_pause` is clearable: `null` means wait without limit.
                Some(effective) if effective.value.is_null() => None,
                Some(_) => Deadline::of(resolved, &TIMEOUT_HUMAN_PAUSE),
                None => Some(Deadline::declared(&TIMEOUT_HUMAN_PAUSE)),
            },
        },
    };
    let schedule_cap = resolved.and_then(|resolved| {
        let effective = resolved.effective(&SCHEDULE_PAUSE_TIMEOUT)?;
        if effective.layer == SettingsLayer::Default || effective.value.is_null() {
            return None;
        }
        let parsed = SchedulePauseTimeout::read(&effective.value).ok()?;
        let millis = match parsed {
            SchedulePauseTimeout::Duration(ms) => ms.get(),
            SchedulePauseTimeout::NextOccurrence => AFTER_RUN_PAUSE_TIMEOUT_MS,
        };
        Some(Deadline::given(
            &SCHEDULE_PAUSE_TIMEOUT,
            millis,
            effective.layer,
        ))
    });
    Ok(match (base, schedule_cap) {
        (Some(a), Some(b)) => Some(if b.duration() < a.duration() { b } else { a }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    })
}

fn declined(person: Option<String>, note: Option<String>) -> CallError {
    let message = match (&person, &note) {
        (Some(who), Some(why)) => {
            format!("Human pause was declined by `{who}`: {why}")
        }
        (Some(who), None) => format!("Human pause was declined by `{who}`."),
        (None, Some(why)) => format!("Human pause was declined: {why}"),
        (None, None) => "Human pause was declined by a person.".to_owned(),
    };
    CallError::new(
        &HUMAN_PAUSE_DECLINED,
        message,
        &HumanPauseDeclinedDetails { person, note },
    )
}

fn pause_end_for_error(error: &CallError) -> (PauseEnd<'_>, bool) {
    if error.code() == CALL_CANCELLED.name
        && let Some(details) = error.details().and_then(|value| {
            serde_json::from_value::<CallCancelledDetails>(Value::Object(value.clone())).ok()
        })
    {
        let browser_closed = details.by == CancelledBy::Browser;
        return (PauseEnd::CallCancelled { details }, browser_closed);
    }
    (PauseEnd::Error { code: error.code() }, false)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal trace entry builder combining pause metadata and gap fields"
)]
fn trace_entry(
    session: &SessionId,
    page_id: &PageId,
    reason: Option<&str>,
    until: Option<&str>,
    ended: &str,
    waited: u64,
    (gap, ended_at): (&PauseGap, Timestamp),
    extra: Value,
) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("session".to_owned(), json!(session.0));
    object.insert("page".to_owned(), json!(page_id.0));
    if let Some(reason) = reason {
        object.insert("reason".to_owned(), json!(reason));
    }
    if let Some(until) = until {
        object.insert("until".to_owned(), json!(until));
    }
    object.insert("ended".to_owned(), json!(ended));
    object.insert("waited".to_owned(), json!(waited));
    object.insert("since".to_owned(), json!(gap.since.to_string()));
    object.insert("ended_at".to_owned(), json!(ended_at.to_string()));
    object.insert("model_observation_gap".to_owned(), json!(true));
    object.insert(
        "events_withheld_from_models".to_owned(),
        json!(gap.withheld()),
    );
    if let Value::Object(fields) = extra {
        for (key, value) in fields {
            if !value.is_null() {
                object.insert(key, value);
            }
        }
    }
    Value::Object(object)
}

async fn record_trace(
    ctx: PauseTraceCtx<'_>,
    end: PauseEnd<'_>,
    waited: u64,
    cancel_trace: &mut CancelTrace,
) {
    let ended_at =
        Timestamp::try_from(ctx.page.run.identity.point_in_time()).unwrap_or(Timestamp::UNIX_EPOCH);
    let (ended, extra) = end.pauses_log_fields();
    let entry = trace_entry(
        &ctx.page.session,
        ctx.page_id,
        ctx.reason,
        ctx.until,
        ended,
        waited,
        (ctx.gap, ended_at),
        extra,
    );
    if let Err(error) = ctx.page.run.trace.pause(entry).await {
        tracing::warn!(%error, "could not record Human pause in Run trace");
    }
    cancel_trace.pause_recorded = true;
    record_pause_timeline(ctx, end, waited).await;
    cancel_trace.timeline_recorded = true;
}

async fn record_pause_timeline(ctx: PauseTraceCtx<'_>, end: PauseEnd<'_>, waited: u64) {
    if !ctx.page.run.trace.is_timeline_active() {
        return;
    }
    let record = end.into_timeline_record(
        &ctx.page.session,
        ctx.page_id,
        ctx.form,
        ctx.reason,
        ctx.until,
        waited,
    );
    if let Err(error) = ctx.page.run.trace.timeline_append(record).await {
        tracing::warn!(%error, "could not record Human pause on Timeline");
    }
}

async fn record_audit(page: &OpenPage, page_id: &PageId, actor: Actor, details: Value) {
    let origin = Origin {
        actor,
        surface: None,
        layer: None,
        run_id: Some(page.run.identity.id().clone()),
    };
    let now =
        Timestamp::try_from(page.run.identity.point_in_time()).unwrap_or(Timestamp::UNIX_EPOCH);
    if let Err(error) = page
        .run
        .engine
        .audit()
        .record(&origin, &HUMAN_PAUSE_ENDED, details, now)
        .await
    {
        tracing::warn!(%error, page_id = %page_id.0, "could not record Human pause end in Audit log");
    }
}

fn millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod page_check_tests {
    use std::sync::Arc;

    use goodfetch_engine::lease::PermitWait;
    use goodfetch_protocol::connection::Form;
    use goodfetch_protocol::page::pause::PauseUntil;
    use goodfetch_protocol::page::{
        AriaRole, LocatorBy, LocatorQuery, LocatorStep, LocatorText, SessionId,
    };

    use super::{
        ActivePauseHold, ActivePauses, CompiledUntil, hand_back_allowed, registry::PauseSlot,
        resolve_page_check_url,
    };
    use crate::cdp::live_view::WatchedTabs;
    use crate::recovery::DeclaredPageCheckStatus;
    use crate::sync::Mutex;

    #[test]
    fn compiled_until_accepts_semantic_and_chained_locators_and_refuses_invalid_selectors() {
        let mut semantic = LocatorQuery::by(LocatorBy::Role {
            role: AriaRole::Button,
            name: Some(LocatorText::Text("Continue".to_owned())),
            exact: None,
            checked: None,
            disabled: None,
            expanded: None,
            include_hidden: None,
            level: None,
            pressed: None,
            selected: None,
        });
        semantic.steps.push(LocatorStep::First);

        let compiled = CompiledUntil::compile(PauseUntil::Visible { locator: semantic }).unwrap();
        assert_eq!(
            compiled.description(Form::Typescript),
            "visible: page.getByRole('button', { name: 'Continue' }).first()"
        );
        assert_eq!(
            compiled.description(Form::Python),
            "visible: page.get_by_role(\"button\", name=\"Continue\").first"
        );

        let empty = CompiledUntil::compile(PauseUntil::Visible {
            locator: LocatorQuery::new("   "),
        });
        assert_eq!(empty.err().unwrap().code(), "selector_invalid");

        let playwright_engine = CompiledUntil::compile(PauseUntil::Visible {
            locator: LocatorQuery::new("text=Continue"),
        });
        assert_eq!(playwright_engine.err().unwrap().code(), "selector_invalid");
    }

    #[test]
    fn pause_slot_drop_does_not_abort_when_unwinding_with_poisoned_state_mutex() {
        let pauses = ActivePauses::default();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = pauses.inner.entries.lock();
            panic!("poison ActivePausesInner::entries");
        }));
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _slot = PauseSlot {
                pauses: pauses.clone(),
                pause_id: "human-pause:page-1:1".to_owned(),
                session_id: SessionId("session-1".to_owned()),
                watched: WatchedTabs::default(),
            };
            panic!("unwind while dropping PauseSlot");
        }));
        assert!(
            unwound.is_err(),
            "outer panic should unwind cleanly without aborting"
        );
    }

    #[test]
    fn active_pause_hold_drops_lease_before_progress() {
        struct RecordOnDrop {
            label: &'static str,
            order: Arc<Mutex<Vec<&'static str>>>,
        }
        impl Drop for RecordOnDrop {
            fn drop(&mut self) {
                self.order.lock().push(self.label);
            }
        }

        let order = Arc::new(Mutex::new(Vec::new()));
        let hold = ActivePauseHold {
            lease: Some(PermitWait::holding(RecordOnDrop {
                label: "lease",
                order: Arc::clone(&order),
            })),
            _progress: RecordOnDrop {
                label: "progress",
                order: Arc::clone(&order),
            },
        };
        drop(hold);
        assert_eq!(*order.lock(), vec!["lease", "progress"]);
    }

    #[test]
    fn active_page_check_fails_closed_when_document_url_cannot_be_read() {
        // Active check declared + document_url read failed (None) -> no URL,
        // so page_check_status_now returns Failed (never Passed/NotDeclared).
        assert_eq!(resolve_page_check_url(true, None), None);
        assert_eq!(
            resolve_page_check_url(true, Some("https://example.test/dashboard".to_owned())),
            Some("https://example.test/dashboard".to_owned())
        );
        // No active check declared -> skips URL read cleanly.
        assert_eq!(
            resolve_page_check_url(false, Some("https://example.test".to_owned())),
            None
        );
    }

    #[test]
    fn hand_back_allowed_enforces_control_grant_and_page_check_rules() {
        // Any Failed page check blocks hand_back regardless of caller or until.
        for has_until in [false, true] {
            for require_check in [false, true] {
                assert!(!hand_back_allowed(
                    has_until,
                    DeclaredPageCheckStatus::Failed,
                    require_check
                ));
            }
        }
        // Any Passed page check allows hand_back even for ControlGrant with until: None.
        assert!(hand_back_allowed(
            false,
            DeclaredPageCheckStatus::Passed,
            true
        ));
        // Bare pause (no until, no declared page check): allowed for Member/Operator,
        // refused for ControlGrant.
        assert!(hand_back_allowed(
            false,
            DeclaredPageCheckStatus::NotDeclared,
            false
        ));
        assert!(!hand_back_allowed(
            false,
            DeclaredPageCheckStatus::NotDeclared,
            true
        ));
        // Pause with `until` already holding and no declared page check: allowed for ControlGrant.
        assert!(hand_back_allowed(
            true,
            DeclaredPageCheckStatus::NotDeclared,
            true
        ));
    }

    #[test]
    fn pause_end_for_non_call_cancelled_stops_omits_pause_ended() {
        use goodfetch_engine::CallError;
        use goodfetch_protocol::page::events::PAGE_EVENTS_LOST;
        use goodfetch_protocol::page::{PAGE_CRASHED, PageId};
        use goodfetch_protocol::usage::LIMIT_REACHED;

        for (error, expected_code) in [
            (
                CallError::new(&PAGE_CRASHED, "page crashed", &serde_json::json!({})),
                PAGE_CRASHED.name,
            ),
            (
                CallError::new(&LIMIT_REACHED, "limit reached", &serde_json::json!({})),
                LIMIT_REACHED.name,
            ),
            (
                CallError::new(&PAGE_EVENTS_LOST, "events lost", &serde_json::json!({})),
                PAGE_EVENTS_LOST.name,
            ),
        ] {
            let (end, browser_closed) = super::pause_end_for_error(&error);
            assert!(!browser_closed);
            assert_eq!(
                end.pauses_log_fields(),
                ("stopped", serde_json::json!({ "error": expected_code }))
            );
            let record = end.into_timeline_record(
                &SessionId("sess-1".to_owned()),
                &PageId("page-1".to_owned()),
                Form::Typescript,
                Some("reason"),
                None,
                42,
            );
            assert_eq!(record.pause_ended, None);
            assert_eq!(record.cancelled, None);
            assert_eq!(record.call_cancelled, None);
            assert_eq!(record.outcome.as_deref(), Some(expected_code));
        }
    }

    #[test]
    fn cancel_trace_drop_records_call_cancelled_on_connection_close_and_cancelled_on_program_cancel()
     {
        use goodfetch_engine::run_trace::{TimelineRead, read_timeline};
        use goodfetch_engine::{CallError, ConnectionClosing};
        use goodfetch_protocol::connection::{
            CALL_CANCELLED, CallCancelledDetails, CancelledBy, ClosedValue,
        };
        use goodfetch_protocol::page::PageId;
        use goodfetch_protocol::run_trace::{TimelineKind, TimelinePauseEnded};
        use goodfetch_test_support::{TestEnv, runtime};
        use serde_json::json;

        let env = TestEnv::new();
        let run_folder = runtime().block_on(async {
            let mut settings = serde_json::Map::new();
            settings.insert(
                "trace".to_owned(),
                json!({ "keep": "always", "frame_interval": 0 }),
            );
            let (live, engine) =
                crate::live_run::LiveRun::start_with_settings(&env, settings).await;
            live.run.trace.ensure_timeline_writer().await;
            let folder = live.run.identity.folder().to_path_buf();
            let make_trace =
                |reason: &str, closing: Option<ConnectionClosing>| super::CancelTrace {
                    run: Arc::clone(&live.run),
                    session: SessionId("sess-pause".to_owned()),
                    page_id: PageId("page-pause".to_owned()),
                    form: Form::Typescript,
                    reason: Some(reason.to_owned()),
                    until: None,
                    started: live.run.identity.clock().now(),
                    gap: super::PauseGap::new(live.run.identity.point_in_time()),
                    closing,
                    pause_recorded: false,
                    timeline_recorded: false,
                };

            // 1. Daemon stop by person -> `pause_ended: CallCancelled`, `cancelled: None`, `person: Some("alice")`.
            let person_handle = ConnectionClosing::closed(CallError::new(
                &CALL_CANCELLED,
                "daemon stopped",
                &CallCancelledDetails {
                    by: CancelledBy::Person,
                    closed: Some(ClosedValue::Connection),
                    person: Some("alice".to_owned()),
                },
            ));
            drop(make_trace("daemon-stop", Some(person_handle)));

            // 2. Client disconnect -> `pause_ended: CallCancelled`, `cancelled: None`, `by: Client`.
            let disconnect_handle = ConnectionClosing::closed(CallError::new(
                &CALL_CANCELLED,
                "connection closed",
                &CallCancelledDetails {
                    by: CancelledBy::Client,
                    closed: Some(ClosedValue::Connection),
                    person: None,
                },
            ));
            drop(make_trace("client-disconnect", Some(disconnect_handle)));

            // 3. Program `$/cancel` (connection still open) -> `pause_ended: Cancelled`, `cancelled: Some(true)`.
            drop(make_trace(
                "program-cancel",
                Some(ConnectionClosing::default()),
            ));

            // 4. Cancel window closed: `pause_recorded = true, timeline_recorded = false` still writes Timeline
            //    without duplicating `pauses.jsonl`; fully recorded is a complete no-op.
            let mut partial = make_trace("cancel-window", None);
            partial.pause_recorded = true;
            drop(partial);

            let mut done = make_trace("already-recorded", None);
            done.pause_recorded = true;
            done.timeline_recorded = true;
            drop(done);

            let _ = live.run.trace.flush_segments_snapshot().await;
            drop(live);
            engine.await;
            folder
        });

        let timeline = read_timeline(TimelineRead {
            run_folder: &run_folder,
            indexed_segments: &[],
            no_trace: None,
            run_ended: true,
            after: None,
            limit: Some(50),
            kinds: Some(&[TimelineKind::HumanPause]),
        })
        .expect("read pause timeline");

        let find = |reason: &str| {
            timeline
                .steps
                .iter()
                .find(|s| s.reason.as_deref() == Some(reason))
                .unwrap_or_else(|| panic!("missing pause `{reason}`: {:?}", timeline.steps))
        };

        let daemon = find("daemon-stop");
        assert_eq!(daemon.pause_ended, Some(TimelinePauseEnded::CallCancelled));
        assert_eq!(daemon.cancelled, None);
        let daemon_cc = daemon.call_cancelled.as_ref().expect("call_cancelled");
        assert_eq!(daemon_cc.by, CancelledBy::Person);
        assert_eq!(daemon_cc.closed, Some(ClosedValue::Connection));
        assert_eq!(daemon_cc.person.as_deref(), Some("alice"));
        assert_eq!(daemon.actor.as_deref(), Some("alice"));

        let disc = find("client-disconnect");
        assert_eq!(disc.pause_ended, Some(TimelinePauseEnded::CallCancelled));
        assert_eq!(disc.cancelled, None);
        let disc_cc = disc.call_cancelled.as_ref().expect("call_cancelled");
        assert_eq!(disc_cc.by, CancelledBy::Client);
        assert_eq!(disc_cc.closed, Some(ClosedValue::Connection));
        assert_eq!(disc_cc.person, None);

        let prog = find("program-cancel");
        assert_eq!(prog.pause_ended, Some(TimelinePauseEnded::Cancelled));
        assert_eq!(prog.cancelled, Some(true));
        assert_eq!(prog.call_cancelled, None);

        let partial = find("cancel-window");
        assert_eq!(partial.pause_ended, Some(TimelinePauseEnded::Cancelled));

        assert!(
            timeline
                .steps
                .iter()
                .all(|s| s.reason.as_deref() != Some("already-recorded")),
            "fully recorded CancelTrace drop must be a no-op"
        );

        #[expect(
            clippy::disallowed_methods,
            reason = "synchronous test reads pauses.jsonl after engine exit"
        )]
        let pauses_text =
            std::fs::read_to_string(run_folder.join(goodfetch_protocol::home::RUN_TRACE_PAUSES))
                .expect("pauses.jsonl written");
        let reasons: Vec<String> = pauses_text
            .lines()
            .filter_map(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .and_then(|v| v["reason"].as_str().map(str::to_owned))
            })
            .collect();
        assert!(reasons.iter().any(|r| r == "daemon-stop"));
        assert!(reasons.iter().any(|r| r == "client-disconnect"));
        assert!(reasons.iter().any(|r| r == "program-cancel"));
        assert!(
            !reasons.iter().any(|r| r == "cancel-window"),
            "pause_recorded=true must not duplicate pauses.jsonl: {reasons:?}"
        );
    }
}
