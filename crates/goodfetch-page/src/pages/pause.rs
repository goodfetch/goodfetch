//! The Human pause handlers (`page.pause` and `page.pause_answer`, ADRs 0092,
//! 0102 and 0113): `page.pause` puts its page in `Paused` (waiting for any
//! pending navigation or earlier pause first), holds its browser in the pool
//! so it is recycled only after release, registers the pause in
//! `progress().pauses` (which stops enclosing clocks such as `timeout.run`
//! while Limits keep counting), waits until its `until` condition holds, a
//! person answers `page.pause_answer`, its `timeout.human_pause` expires, or
//! the page/browser/Run ends, records how it ended in `trace/pauses.jsonl`
//! and (for a person's answer or a browser close) in the Audit log, and runs
//! the deferred Page check on the page left when the pause ends.
//!
//! Size: one concern — the `page.pause` and `page.pause_answer` handlers, their
//! active-pause Needs you registry, wait/resolution loop, and Run trace / Audit
//! recording all share `ActivePauses`, `CompiledUntil`, and `PauseGap`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::audit::Origin;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::events::ModelScopeHold;
use goodfetch_engine::governor::PageHold;
use goodfetch_engine::lease::PermitWait;
use goodfetch_engine::needs_you::{Answering, Changes, NeedsYouSource, Primitives, SourceContext};
use goodfetch_engine::runs::PauseHeld;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::audit::{Actor, HUMAN_PAUSE_ENDED};
use goodfetch_protocol::connection::{
    CALL_CANCELLED, CallCancelledDetails, CancelledBy, Form, WaitedFor,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::needs_you::NeedsYouItem;
use goodfetch_protocol::page::functions::World;
use goodfetch_protocol::page::pause::{
    ApprovalAnswered, HUMAN_PAUSE_DECLINED, HUMAN_PAUSE_KIND, HumanPauseDeclinedDetails,
    HumanPauseResult, NEEDS_YOU_ANSWER_APPROVAL, NeedsYouAnswerApprovalParams, PAGE_PAUSE,
    PAGE_PAUSE_ANSWER, PagePauseAnswerParams, PagePauseAnswered, PagePauseParams, PauseAnswer,
    PauseResolvedBy, PauseUntil,
};
use goodfetch_protocol::page::waits::{ElementState, LoadState};
use goodfetch_protocol::page::{LocatorQuery, PageId, SessionId};
use goodfetch_protocol::run::{EngineStep, HumanPause, PauseOrigin};
use goodfetch_protocol::schedule::{SCHEDULE_PAUSE_TIMEOUT, SchedulePauseTimeout};
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_HUMAN_PAUSE};
use jiff::Timestamp;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use super::{Pages, in_call, pattern_of};
use crate::browser_run::BrowserRun;
use crate::guard::{self, Awaited, Wait, Window};
use crate::page_events::HumanPauseEventHold;
use crate::page_functions::{self, Returned};
use crate::sessions::{OpenPage, PageEvent};
use crate::sync::{Mutex, MutexGuard};
use crate::url_pattern::UrlPattern;

/// One person's answer sent to a waiting Human pause.
struct AnswerRequest {
    answer: PauseAnswer,
    person: String,
    note: Option<String>,
    reply: oneshot::Sender<PagePauseAnswered>,
}

/// One active Human pause waiting on a page, held both to deliver
/// `page.pause_answer` and to list the pause in "Needs you" (ADRs 0031, 0092
/// and 0102; ticket #1067).
struct ActivePauseEntry {
    sender: mpsc::Sender<AnswerRequest>,
    item: NeedsYouItem,
}

struct ActivePausesState {
    pending: BTreeMap<PageId, ActivePauseEntry>,
    next_id: u64,
}

struct ActivePausesShared {
    state: Mutex<ActivePausesState>,
    changed: watch::Sender<u64>,
}

impl Default for ActivePausesShared {
    fn default() -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            state: Mutex::new(ActivePausesState {
                pending: BTreeMap::new(),
                next_id: 1,
            }),
            changed,
        }
    }
}

/// The Human pauses currently waiting on open pages, by Page ID, so
/// `page.pause_answer` can deliver a person's answer directly to the waiting
/// pause and `needs_you.list` / `needs_you.changed` list every active pause.
/// Clones share the table.
#[derive(Clone, Default)]
pub(super) struct ActivePauses(Arc<ActivePausesShared>);

impl ActivePauses {
    /// Registers this table as a "Needs you" source so every active Human pause
    /// appears in `needs_you.list` and emits `needs_you.changed` (#1067).
    pub(crate) fn needs_you_source(&self) -> NeedsYouSource {
        NeedsYouSource::new(PauseNeedsYou(Arc::clone(&self.0)))
    }

    fn lock(&self) -> MutexGuard<'_, ActivePausesState> {
        self.0.state.lock()
    }

    fn notify_changed(&self) {
        self.0.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Registers a waiting pause for `page_id` until the returned guard drops.
    fn register(
        &self,
        page_id: PageId,
        mut item: NeedsYouItem,
    ) -> (mpsc::Receiver<AnswerRequest>, PauseSlot) {
        let (tx, rx) = mpsc::channel(8);
        {
            let mut state = self.lock();
            let seq = state.next_id;
            state.next_id = state.next_id.wrapping_add(1);
            item.id = format!("human-pause-{seq}");
            state
                .pending
                .insert(page_id.clone(), ActivePauseEntry { sender: tx, item });
        }
        self.notify_changed();
        (
            rx,
            PauseSlot {
                pauses: self.clone(),
                page_id,
            },
        )
    }

    /// Finds the sender for the pause waiting on `page_id`, if any.
    fn sender(&self, page_id: &PageId) -> Option<mpsc::Sender<AnswerRequest>> {
        self.lock()
            .pending
            .get(page_id)
            .map(|entry| entry.sender.clone())
    }
}

struct PauseNeedsYou(Arc<ActivePausesShared>);

impl Primitives for PauseNeedsYou {
    fn dismissable(&self) -> bool {
        false
    }

    fn items<'a>(
        &'a self,
        _context: &'a SourceContext,
    ) -> Answering<'a, Result<Vec<NeedsYouItem>, goodfetch_engine::needs_you::SourceError>> {
        let items = {
            let state = self.0.state.lock();
            state
                .pending
                .values()
                .map(|entry| entry.item.clone())
                .collect::<Vec<_>>()
        };
        Box::pin(async move { Ok(items) })
    }

    fn changes(&self, _context: &SourceContext) -> Changes {
        Changes::of(self.0.changed.subscribe())
    }
}

/// Removes the page's entry from [`ActivePauses`] when the pause ends or is
/// cancelled.
struct PauseSlot {
    pauses: ActivePauses,
    page_id: PageId,
}

impl Drop for PauseSlot {
    fn drop(&mut self) {
        let removed = self
            .pauses
            .0
            .state
            .lock_on_drop()
            .is_some_and(|mut state| state.pending.remove(&self.page_id).is_some());
        if removed {
            self.pauses.notify_changed();
        }
    }
}

/// Whether `finish_pause` runs `judge_after_pause` when a person ends the
/// pause, or lets the caller (such as the Challenge ladder) judge the page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PauseJudge {
    AfterPause,
    CallerJudges,
}

/// The `details.step` value shown in "Needs you" for an engine-raised Human
/// pause (spec #599, ticket #1067).
const fn needs_you_step(raised_by: &PauseOrigin) -> Option<&'static str> {
    match raised_by {
        PauseOrigin::Program => None,
        PauseOrigin::Engine { step } => Some(match step {
            EngineStep::LoginRecovery => "login_recovery",
            EngineStep::ChallengeLadder => "challenge",
            EngineStep::Approval => "approval",
            EngineStep::BrowserOffline => "browser_offline",
        }),
    }
}

/// Fields assembled into a [`NeedsYouItem`] for a Human pause.
struct PauseItemArgs<'a> {
    id: String,
    page: &'a OpenPage,
    page_id: &'a PageId,
    reason: Option<&'a str>,
    until: Option<&'a str>,
    raised_by: &'a PauseOrigin,
    since: SystemTime,
    deadline: Option<SystemTime>,
}

fn pause_needs_you_item(args: PauseItemArgs<'_>) -> NeedsYouItem {
    let PauseItemArgs {
        id,
        page,
        page_id,
        reason,
        until,
        raised_by,
        since,
        deadline,
    } = args;
    let summary = reason.map_or_else(
        || {
            format!(
                "Page `{}` of Session `{}` waits in a Human pause.",
                page_id.0, page.session.0
            )
        },
        str::to_owned,
    );
    let mut details = Map::new();
    details.insert("session".to_owned(), json!(page.session.0));
    details.insert("page".to_owned(), json!(page_id.0));
    details.insert("raised_by".to_owned(), json!(raised_by));
    if let Some(step) = needs_you_step(raised_by) {
        details.insert("step".to_owned(), json!(step));
    }
    if let Some(until) = until {
        details.insert("until".to_owned(), json!(until));
    }
    if let Some(deadline) = deadline {
        let formatted = Timestamp::try_from(deadline)
            .map_or_else(|_| Timestamp::UNIX_EPOCH.to_string(), |ts| ts.to_string());
        details.insert("deadline".to_owned(), json!(formatted));
    }
    NeedsYouItem {
        id,
        kind: HUMAN_PAUSE_KIND.to_owned(),
        since,
        run: Some(page.run.identity.id().clone()),
        schedule: None,
        summary,
        actions: vec![PAGE_PAUSE_ANSWER.name.to_owned()],
        details,
    }
}

/// Adds the handlers of `page.pause`, `page.pause_answer`, and
/// `needs_you.answer_approval`.
pub(super) fn with_pause_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let (pausing, answering, approving) = (pages.clone(), pages.clone(), pages.clone());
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

/// Writes a `cancelled` entry to `trace/pauses.jsonl` if the `page.pause`
/// future is dropped by `$/cancel` before its outcome is recorded.
struct CancelTrace {
    run: Arc<BrowserRun>,
    session: SessionId,
    page_id: PageId,
    reason: Option<String>,
    until: Option<String>,
    started: tokio::time::Instant,
    gap: PauseGap,
    recorded: bool,
}

impl Drop for CancelTrace {
    fn drop(&mut self) {
        if self.recorded {
            return;
        }
        let waited = millis(self.run.identity.clock().now() - self.started);
        let ended_at =
            Timestamp::try_from(self.run.identity.point_in_time()).unwrap_or(Timestamp::UNIX_EPOCH);
        let entry = trace_entry(
            &self.session,
            &self.page_id,
            self.reason.as_deref(),
            self.until.as_deref(),
            "cancelled",
            waited,
            (&self.gap, ended_at),
            json!({}),
        );
        let trace = self.run.trace.clone();
        self.run.identity.spawn(async move {
            if let Err(error) = trace.pause(entry).await {
                tracing::warn!(%error, "could not record cancelled Human pause in Run trace");
            }
        });
    }
}

impl Pages {
    /// Waits for a person on `params.page_id` (ADRs 0092 and 0113).
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_PAUSE.name, run_id = tracing::field::Empty))]
    pub(super) async fn pause(
        &self,
        params: PagePauseParams,
        context: CallContext,
    ) -> Result<HumanPauseResult, CallError> {
        loop {
            let page = self.sessions.page(&params.page_id).await?;
            if self
                .sessions
                .is_authorized_challenge_solver_in_session(&page.session, context.client())
            {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidRequest,
                    "cannot call `page.pause` while acting as the Step 4 Challenge solver; return `needs_human: true` so the engine verifies page identity before opening a Human pause",
                ));
            }
            let Some(blocking) = self
                .sessions
                .active_challenge_blocker(&page.session, context.client())
            else {
                break;
            };
            page.life
                .call(PageEvent::Read, async {
                    super::check_lease(&page, PAGE_PAUSE.name)
                })
                .await?;
            tokio::select! {
                biased;
                () = context.cancelled() => {
                    return Err(crate::errors::cancelled_by_client());
                }
                () = blocking.owner.wait_until_challenge_idle() => {}
                () = page.life.terminal() => {}
            }
        }
        self.pause_with_origin(params, context.form(), PauseOrigin::Program)
            .await
    }

    /// Waits for a person on `params.page_id` using the caller's [`Form`] and
    /// explicit [`PauseOrigin`], shared by `page.pause`, `code_source` fallback
    /// pauses (#734), `consent.on_wall: ask` (#2380), and recovery ladder Step 5
    /// (#747).
    pub(super) async fn pause_with_origin(
        &self,
        params: PagePauseParams,
        form: Form,
        raised_by: PauseOrigin,
    ) -> Result<HumanPauseResult, CallError> {
        Box::pin(self.pause_inner(params, form, raised_by, PauseJudge::AfterPause)).await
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
        Box::pin(self.pause_inner(params, form, raised_by, PauseJudge::CallerJudges)).await
    }

    async fn pause_inner(
        &self,
        params: PagePauseParams,
        form: Form,
        raised_by: PauseOrigin,
        judge: PauseJudge,
    ) -> Result<HumanPauseResult, CallError> {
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

        let started = page.clock.now();
        let gap = PauseGap::new(page.run.identity.point_in_time());
        let mut cancel_trace = CancelTrace {
            run: Arc::clone(&page.run),
            session: page.session.clone(),
            page_id: params.page_id.clone(),
            reason: params.reason.clone(),
            until: until_text.clone(),
            started,
            gap: gap.clone(),
            recorded: false,
        };

        let pauses = self.pauses.clone();
        let page_id = params.page_id.clone();
        let reason = params.reason.clone();
        let until_for_progress = until_text.clone();
        let withheld = Arc::clone(&gap.withheld);

        let call_result = Box::pin(page.life.call(
            PageEvent::Pause,
            Box::pin(wait_for_resolution(
                &page,
                &pauses,
                &page_id,
                reason,
                until_for_progress,
                compiled_until.as_ref(),
                deadline.as_ref(),
                form,
                raised_by,
                withheld,
            )),
        ))
        .await;

        cancel_trace.recorded = true;
        self.finish_pause(
            &page,
            &params.page_id,
            params.reason.as_deref(),
            until_text.as_deref(),
            started,
            &gap,
            call_result,
            judge,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper recording both Run trace and Audit log entries for a person's answer"
    )]
    async fn record_person_end(
        &self,
        page: &OpenPage,
        page_id: &PageId,
        (reason, until_text): (Option<&str>, Option<&str>),
        ended: &str,
        waited: u64,
        gap: &PauseGap,
        (person, note): (&str, Option<&str>),
    ) {
        let mut trace_extra = json!({ "person": person });
        let mut audit_details = json!({
            "session": page.session.0,
            "page": page_id.0,
            "ended": ended,
            "person": person,
        });
        if let Some(note) = note {
            trace_extra["note"] = json!(note);
            audit_details["note"] = json!(note);
        }
        record_trace(
            page,
            page_id,
            reason,
            until_text,
            ended,
            waited,
            gap,
            trace_extra,
        )
        .await;
        record_audit(
            page,
            page_id,
            Actor::Person {
                name: person.to_owned(),
            },
            audit_details,
        )
        .await;
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "internal helper finishing a Human pause and recording its trace and audit entries across all five PauseOutcome variants"
    )]
    async fn finish_pause(
        &self,
        page: &OpenPage,
        page_id: &PageId,
        reason: Option<&str>,
        until_text: Option<&str>,
        started: tokio::time::Instant,
        gap: &PauseGap,
        call_result: Result<PauseOutcome, CallError>,
        judge: PauseJudge,
    ) -> Result<HumanPauseResult, CallError> {
        match call_result {
            Ok(PauseOutcome::Condition { waited }) => {
                record_trace(
                    page,
                    page_id,
                    reason,
                    until_text,
                    "condition",
                    waited,
                    gap,
                    json!({}),
                )
                .await;
                if judge == PauseJudge::AfterPause {
                    self.judge_after_pause(page, page_id).await?;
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
                self.record_person_end(
                    page,
                    page_id,
                    (reason, until_text),
                    match answer {
                        PauseAnswer::Done => "done",
                        PauseAnswer::HandBack => "hand_back",
                        PauseAnswer::Decline => "decline",
                    },
                    waited,
                    gap,
                    (&person, None),
                )
                .await;
                if judge == PauseJudge::AfterPause {
                    self.judge_after_pause(page, page_id).await?;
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
                    page,
                    page_id,
                    (reason, until_text),
                    "declined",
                    waited,
                    gap,
                    (&person, note.as_deref()),
                )
                .await;
                Err(declined(Some(person), note))
            }
            Ok(PauseOutcome::Timeout { error, waited }) => {
                record_trace(
                    page,
                    page_id,
                    reason,
                    until_text,
                    "timeout",
                    waited,
                    gap,
                    json!({}),
                )
                .await;
                Err(error)
            }
            Err(error) => {
                let waited = millis(page.clock.now() - started);
                let (ended, extra, browser_closed) = stopped_details(&error);
                record_trace(
                    page,
                    page_id,
                    reason,
                    until_text,
                    ended,
                    waited,
                    gap,
                    extra.clone(),
                )
                .await;
                if browser_closed {
                    let audit_details = json!({ "session": page.session.0, "page": page_id.0, "ended": "stopped", "by": "browser", "closed": extra.get("closed") });
                    record_audit(page, page_id, Actor::Engine, audit_details).await;
                }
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
        let Some(sender) = self.pauses.sender(&params.page_id) else {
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
            reply,
        };
        if sender.send(request).await.is_err() {
            return Ok(PagePauseAnswered {
                accepted: false,
                reason: Some("the Human pause already ended".to_owned()),
            });
        }
        Ok(answered.await.unwrap_or_else(|_| PagePauseAnswered {
            accepted: false,
            reason: Some("the Human pause ended before accepting the answer".to_owned()),
        }))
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

/// Holds the page's browser, lease, and progress entry while waiting for
/// `until`, a person's answer, or `deadline`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper splitting the pause wait loop out of `Pages::pause`"
)]
async fn wait_for_resolution(
    page: &OpenPage,
    pauses: &ActivePauses,
    page_id: &PageId,
    reason: Option<String>,
    until_for_progress: Option<String>,
    compiled_until: Option<&CompiledUntil>,
    deadline: Option<&Deadline>,
    form: Form,
    raised_by: PauseOrigin,
    withheld: Arc<Mutex<u64>>,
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
    let needs_you_item = pause_needs_you_item(PauseItemArgs {
        id: String::new(),
        page,
        page_id,
        reason: reason.as_deref(),
        until: until_for_progress.as_deref(),
        raised_by: &raised_by,
        since,
        deadline: deadline_at,
    });
    let progress_held = page.run.progress.pause(HumanPause {
        session: page.session.0.clone(),
        page: page_id.0.clone(),
        reason,
        until: until_for_progress,
        raised_by,
        since,
        deadline: deadline_at,
    });
    let _active_pause = ActivePauseHold {
        lease: lease_hold,
        _progress: progress_held,
    };
    let (mut answers, _slot) = pauses.register(page_id.clone(), needs_you_item);

    let mut until_fut = std::pin::pin!(async {
        if let Some(until) = compiled_until {
            until.wait(page, form).await
        } else {
            std::future::pending::<Result<(), CallError>>().await
        }
    });
    let mut timer_fut = std::pin::pin!(async {
        if let Some(limit) = deadline {
            page.clock.sleep(limit.duration()).await;
        } else {
            std::future::pending::<()>().await;
        }
    });

    loop {
        tokio::select! {
            biased;
            matched = &mut until_fut => {
                matched?;
                let waited = millis(page.clock.now() - pause_started);
                return Ok(PauseOutcome::Condition { waited });
            }
            Some(req) = answers.recv() => {
                if let Some(outcome) =
                    handle_pause_answer(req, page, compiled_until, form, pause_started).await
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

/// Handles one person's answer to an active Human pause, returning `Some`
/// when the answer resolves the pause or `None` when `until` still fails.
async fn handle_pause_answer(
    req: AnswerRequest,
    page: &OpenPage,
    compiled_until: Option<&CompiledUntil>,
    form: Form,
    pause_started: tokio::time::Instant,
) -> Option<PauseOutcome> {
    match req.answer {
        PauseAnswer::Decline => {
            let _ = req.reply.send(PagePauseAnswered {
                accepted: true,
                reason: None,
            });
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
            if holds {
                let _ = req.reply.send(PagePauseAnswered {
                    accepted: true,
                    reason: None,
                });
                let waited = millis(page.clock.now() - pause_started);
                return Some(PauseOutcome::Person {
                    answer: req.answer,
                    person: req.person,
                    waited,
                });
            }
            let _ = req.reply.send(PagePauseAnswered {
                accepted: false,
                reason: Some("the pause's `until` condition does not hold yet".to_owned()),
            });
            None
        }
    }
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

fn stopped_details(error: &CallError) -> (&'static str, Value, bool) {
    if error.code() == CALL_CANCELLED.name
        && let Some(details) = error.details().and_then(|value| {
            serde_json::from_value::<CallCancelledDetails>(Value::Object(value.clone())).ok()
        })
    {
        let browser_closed = details.by == CancelledBy::Browser;
        return (
            "stopped",
            json!({
                "by": details.by,
                "closed": details.closed,
                "person": details.person,
            }),
            browser_closed,
        );
    }
    ("stopped", json!({ "error": error.code() }), false)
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

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper recording one Human pause entry in `trace/pauses.jsonl`"
)]
async fn record_trace(
    page: &OpenPage,
    page_id: &PageId,
    reason: Option<&str>,
    until: Option<&str>,
    ended: &str,
    waited: u64,
    gap: &PauseGap,
    extra: Value,
) {
    let ended_at =
        Timestamp::try_from(page.run.identity.point_in_time()).unwrap_or(Timestamp::UNIX_EPOCH);
    let entry = trace_entry(
        &page.session,
        page_id,
        reason,
        until,
        ended,
        waited,
        (gap, ended_at),
        extra,
    );
    if let Err(error) = page.run.trace.pause(entry).await {
        tracing::warn!(%error, "could not record Human pause in Run trace");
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
mod tests {
    use goodfetch_protocol::page::{AriaRole, LocatorBy, LocatorStep, LocatorText};

    use super::*;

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
            let _guard = pauses.0.state.lock();
            panic!("poison ActivePausesShared::state");
        }));
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _slot = PauseSlot {
                pauses: pauses.clone(),
                page_id: PageId("page-1".to_owned()),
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
}
