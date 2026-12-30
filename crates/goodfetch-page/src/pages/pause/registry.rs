//! Registry of currently waiting Human pauses (ADRs 0031, 0048, 0092 and 0113):
//! gives each occurrence a unique ID, publishes all active pauses as the
//! `human_pause` "Needs you" source, mirrors the active pause onto
//! [`WatchedTabs`] for Live view channels, and routes answers from
//! `human_pause.answer`, `page.pause_answer`, and `LiveViewViewerMessage::Pause`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_engine::CallError;
use goodfetch_engine::live_view::{HandBackOutcome, WatchedPause, Watching};
use goodfetch_engine::needs_you::{Answering, Changes, NeedsYouSource, Primitives, SourceContext};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::live_view::LiveViewPauseAnswer;
use goodfetch_protocol::needs_you::NeedsYouItem;
use goodfetch_protocol::page::pause::{
    HUMAN_PAUSE_ANSWER, HUMAN_PAUSE_CONDITION_UNMET, HUMAN_PAUSE_KIND,
    HumanPauseConditionUnmetDetails, PauseAnswer,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::point_in_time;
use goodfetch_protocol::run::{EngineStep, PauseOrigin, RunId};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use crate::cdp::live_view::{SessionPauseAnswering, WatchedTabs};
use crate::sync::{AtomicU64, Mutex, Ordering};

/// Outcome returned by the waiting pause loop to the caller that delivered an
/// answer.
pub(super) enum AnswerReply {
    /// The pause accepted the answer and is ending.
    Accepted,
    /// `done` / `hand_back` arrived while `until` does not hold yet.
    ConditionUnmet { until: String },
    /// `hand_back` arrived while the Session's declared Page check still fails.
    PageCheckFailed,
}

/// One person's answer sent to a waiting Human pause.
pub(super) struct AnswerRequest {
    pub(super) answer: PauseAnswer,
    pub(super) person: String,
    pub(super) note: Option<String>,
    pub(super) require_condition_or_page_check: bool,
    pub(super) reply: oneshot::Sender<AnswerReply>,
}

/// Metadata recorded when a Human pause begins waiting.
pub(super) struct PauseRegistration {
    pub(super) run_id: RunId,
    pub(super) session_id: SessionId,
    pub(super) page_id: PageId,
    pub(super) reason: Option<String>,
    pub(super) until: Option<String>,
    pub(super) raised_by: PauseOrigin,
    pub(super) since: SystemTime,
    pub(super) deadline: Option<SystemTime>,
    pub(super) consent_domain: Option<String>,
    pub(super) run: RunIdentity,
}

pub(super) struct ActivePauseEntry {
    id: String,
    run_id: RunId,
    session_id: SessionId,
    page_id: PageId,
    reason: Option<String>,
    until: Option<String>,
    raised_by: PauseOrigin,
    since: SystemTime,
    deadline: Option<SystemTime>,
    consent_domain: Option<String>,
    run: RunIdentity,
    sender: mpsc::Sender<AnswerRequest>,
}

/// The `details.step` value shown in "Needs you" for an engine-raised Human
/// pause (spec #599, ticket #1067).
const fn needs_you_step(raised_by: &PauseOrigin) -> Option<&'static str> {
    match raised_by {
        PauseOrigin::Program | PauseOrigin::Agent => None,
        PauseOrigin::Engine { step } => Some(match step {
            EngineStep::LoginRecovery => "login_recovery",
            EngineStep::ChallengeLadder => "challenge",
            EngineStep::Approval => "approval",
            EngineStep::BrowserOffline => "browser_offline",
        }),
    }
}

impl ActivePauseEntry {
    fn to_needs_you_item(&self) -> NeedsYouItem {
        let mut details = Map::new();
        details.insert("session".to_owned(), json!(self.session_id.0));
        details.insert("page".to_owned(), json!(self.page_id.0));
        details.insert("raised_by".to_owned(), json!(self.raised_by));
        if let Some(step) = needs_you_step(&self.raised_by) {
            details.insert("step".to_owned(), json!(step));
        }
        if let Ok(since) = point_in_time::to_rfc3339(self.since) {
            details.insert("since".to_owned(), Value::String(since));
        }
        if let Some(reason) = &self.reason {
            details.insert("reason".to_owned(), json!(reason));
        }
        if let Some(until) = &self.until {
            details.insert("until".to_owned(), json!(until));
        }
        if let Some(deadline) = self.deadline
            && let Ok(formatted) = point_in_time::to_rfc3339(deadline)
        {
            details.insert("deadline".to_owned(), Value::String(formatted));
        }
        if let Some(domain) = &self.consent_domain {
            details.insert("consent_domain".to_owned(), json!(domain));
        }
        let summary = match (&self.reason, &self.until) {
            (Some(reason), Some(until)) => format!(
                "Human pause on Session `{}` (page `{}`): {reason} (until {until})",
                self.session_id.0, self.page_id.0
            ),
            (Some(reason), None) => format!(
                "Human pause on Session `{}` (page `{}`): {reason}",
                self.session_id.0, self.page_id.0
            ),
            (None, Some(until)) => format!(
                "Human pause on Session `{}` (page `{}`), until {until}",
                self.session_id.0, self.page_id.0
            ),
            (None, None) => format!(
                "Human pause waiting on Session `{}` (page `{}`)",
                self.session_id.0, self.page_id.0
            ),
        };
        NeedsYouItem {
            id: self.id.clone(),
            kind: HUMAN_PAUSE_KIND.to_owned(),
            since: self.since,
            run: Some(self.run_id.clone()),
            schedule: None,
            summary,
            actions: vec![HUMAN_PAUSE_ANSWER.name.to_owned()],
            details,
        }
    }
}

pub(super) struct ActivePausesInner {
    next_id: AtomicU64,
    pub(super) entries: Mutex<BTreeMap<String, ActivePauseEntry>>,
    revision: watch::Sender<u64>,
}

/// The Human pauses currently waiting on open pages, indexed by unique pause
/// ID so `human_pause.answer`, `page.pause_answer`, "Needs you", and the Live
/// view share one canonical registry. Clones share the table.
#[derive(Clone)]
pub(crate) struct ActivePauses {
    pub(super) inner: Arc<ActivePausesInner>,
}

impl Default for ActivePauses {
    fn default() -> Self {
        let (revision, _) = watch::channel(0);
        Self {
            inner: Arc::new(ActivePausesInner {
                next_id: AtomicU64::new(1),
                entries: Mutex::new(BTreeMap::new()),
                revision,
            }),
        }
    }
}

impl ActivePauses {
    /// Registers a waiting Human pause, announcing it to "Needs you" and
    /// `watched` until the returned [`PauseSlot`] drops.
    pub(super) fn register(
        &self,
        registration: PauseRegistration,
        watched: WatchedTabs,
    ) -> (String, mpsc::Receiver<AnswerRequest>, PauseSlot) {
        let seq = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let pause_id = format!("human-pause:{}:{seq}", registration.page_id.0);
        let (tx, rx) = mpsc::channel(8);
        let watched_pause = WatchedPause {
            id: pause_id.clone(),
            page: registration.page_id.clone(),
            reason: registration.reason.clone(),
            until: registration.until.clone(),
            raised_by: registration.raised_by.clone(),
            since: registration.since,
            deadline: registration.deadline,
        };
        let session_id = registration.session_id.clone();
        let entry = ActivePauseEntry {
            id: pause_id.clone(),
            run_id: registration.run_id,
            session_id: registration.session_id,
            page_id: registration.page_id,
            reason: registration.reason,
            until: registration.until,
            raised_by: registration.raised_by,
            since: registration.since,
            deadline: registration.deadline,
            consent_domain: registration.consent_domain,
            run: registration.run,
            sender: tx,
        };
        self.inner.entries.lock().insert(pause_id.clone(), entry);
        self.bump();
        watched.pause_started(&session_id, watched_pause);
        let slot = PauseSlot {
            pauses: self.clone(),
            pause_id: pause_id.clone(),
            session_id,
            watched,
        };
        (pause_id, rx, slot)
    }

    /// Finds the active pause on `page_id`, if any.
    pub(super) fn by_page(
        &self,
        page_id: &PageId,
    ) -> Option<(String, mpsc::Sender<AnswerRequest>)> {
        self.inner
            .entries
            .lock()
            .values()
            .find(|entry| entry.page_id == *page_id)
            .map(|entry| (entry.id.clone(), entry.sender.clone()))
    }

    /// Finds the active pause with ID `pause_id`, returning its consent domain
    /// (when raised by `consent.on_wall: ask`) and answer channel.
    pub(super) fn by_id(
        &self,
        pause_id: &str,
    ) -> Option<(Option<String>, mpsc::Sender<AnswerRequest>)> {
        self.inner
            .entries
            .lock()
            .get(pause_id)
            .map(|entry| (entry.consent_domain.clone(), entry.sender.clone()))
    }

    /// Finds the active pause on `session_id`, if any.
    pub(super) fn by_session(
        &self,
        session_id: &SessionId,
    ) -> Option<(String, mpsc::Sender<AnswerRequest>)> {
        self.inner
            .entries
            .lock()
            .values()
            .find(|entry| entry.session_id == *session_id)
            .map(|entry| (entry.id.clone(), entry.sender.clone()))
    }

    /// Returns a [`NeedsYouSource`] listing every currently waiting Human pause.
    pub(crate) fn needs_you_source(&self) -> NeedsYouSource {
        NeedsYouSource::new(HumanPauseSource(self.clone()))
    }

    fn bump(&self) {
        self.inner.revision.send_modify(|rev| *rev += 1);
    }

    fn items(&self) -> Vec<NeedsYouItem> {
        let mut items: Vec<NeedsYouItem> = self
            .inner
            .entries
            .lock()
            .values()
            .filter(|entry| {
                !entry.run.owner().is_cancelled() && !crate::errors::is_limit_stopping(&entry.run)
            })
            .map(ActivePauseEntry::to_needs_you_item)
            .collect();
        items.sort_by(|a, b| a.since.cmp(&b.since).then_with(|| a.id.cmp(&b.id)));
        items
    }
}

/// Removes the pause from [`ActivePauses`] and [`WatchedTabs`] when the pause
/// ends or is cancelled.
pub(super) struct PauseSlot {
    pub(super) pauses: ActivePauses,
    pub(super) pause_id: String,
    pub(super) session_id: SessionId,
    pub(super) watched: WatchedTabs,
}

impl Drop for PauseSlot {
    fn drop(&mut self) {
        if let Some(mut entries) = self.pauses.inner.entries.lock_on_drop() {
            entries.remove(&self.pause_id);
        }
        self.pauses.bump();
        self.watched.pause_ended(&self.session_id, &self.pause_id);
    }
}

/// "Needs you" source exposing every active Human pause.
struct HumanPauseSource(ActivePauses);

impl Primitives for HumanPauseSource {
    fn dismissable(&self) -> bool {
        false
    }

    fn items<'a>(
        &'a self,
        _context: &'a SourceContext,
    ) -> Answering<'a, Result<Vec<NeedsYouItem>, goodfetch_engine::needs_you::SourceError>> {
        let items = self.0.items();
        Box::pin(async move { Ok(items) })
    }

    fn changes(&self, _context: &SourceContext) -> Changes {
        Changes::of(self.0.inner.revision.subscribe())
    }
}

/// Builds the typed `human_pause_condition_unmet` error.
pub(super) fn condition_unmet(pause_id: &str, until: &str) -> CallError {
    CallError::new(
        &HUMAN_PAUSE_CONDITION_UNMET,
        format!("Human pause `{pause_id}` cannot end with `done` yet: `{until}` does not hold."),
        &HumanPauseConditionUnmetDetails {
            pause: pause_id.to_owned(),
            until: until.to_owned(),
        },
    )
}

impl SessionPauseAnswering for ActivePauses {
    fn answer_session<'a>(
        &'a self,
        session: &'a SessionId,
        answer: LiveViewPauseAnswer,
        person: String,
    ) -> Watching<'a, Result<(), CallError>> {
        Box::pin(async move {
            let Some((pause_id, sender)) = self.by_session(session) else {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("no Human pause is waiting on Session `{}`", session.0),
                ));
            };
            let (pause_answer, note) = match answer {
                LiveViewPauseAnswer::Done => (PauseAnswer::Done, None),
                LiveViewPauseAnswer::Decline { note } => (PauseAnswer::Decline, note),
            };
            let (reply, answered) = oneshot::channel();
            let request = AnswerRequest {
                answer: pause_answer,
                person,
                note,
                require_condition_or_page_check: false,
                reply,
            };
            if sender.send(request).await.is_err() {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("Human pause `{pause_id}` already ended"),
                ));
            }
            match answered.await {
                Ok(AnswerReply::Accepted) => Ok(()),
                Ok(AnswerReply::ConditionUnmet { until }) => {
                    Err(condition_unmet(&pause_id, &until))
                }
                Ok(AnswerReply::PageCheckFailed) => Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "Human pause `{pause_id}` cannot end yet: the Session's Page check does not pass"
                    ),
                )),
                Err(_) => Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("Human pause `{pause_id}` ended before accepting the answer"),
                )),
            }
        })
    }

    fn hand_back_session<'a>(
        &'a self,
        session: &'a SessionId,
        person: String,
        require_condition_or_page_check: bool,
    ) -> Watching<'a, HandBackOutcome> {
        Box::pin(async move {
            let Some((_, sender)) = self.by_session(session) else {
                return HandBackOutcome::Resumed;
            };
            let (reply, answered) = oneshot::channel();
            let request = AnswerRequest {
                answer: PauseAnswer::HandBack,
                person,
                note: None,
                require_condition_or_page_check,
                reply,
            };
            if sender.send(request).await.is_err() {
                return HandBackOutcome::Resumed;
            }
            match answered.await {
                Ok(AnswerReply::Accepted) | Err(_) => HandBackOutcome::Resumed,
                Ok(AnswerReply::ConditionUnmet { .. } | AnswerReply::PageCheckFailed) => {
                    HandBackOutcome::StillWaiting
                }
            }
        })
    }
}
