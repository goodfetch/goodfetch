//! `discovered_api` replay cursor, armed waiters, and replay table methods on
//! [`super::Served`] (ADRs 0020 and 0110).

use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_page::BrowserRun;
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_protocol::page::PageId;
use tokio::sync::oneshot;
use url::Url;

use super::{PageState, Served, lock};
use crate::discovered_api::{Plan, Replay};
use crate::kept_responses::KeptResponses;
use crate::sync::AsyncMutex;

/// Next step yielded by [`ReplayCursor::next_call`].
pub(in crate::tiers) enum CursorNext {
    Call(Url),
    Exhausted,
    Broken,
    Failed(CallError),
}

/// Serialized progress of replaying a `discovered_api` page's current document.
pub(in crate::tiers) struct ReplayCursor {
    state: CursorState,
}

enum CursorState {
    Active {
        replay: Box<Replay>,
        /// The call already pulled from `replay.next_call()` whose fetch or
        /// delivery has not completed yet. Kept on the cursor so dropping
        /// `step_one` mid-await leaves it available for the next read to retry
        /// without advancing `replay` into `end_series()`.
        in_flight: Option<Url>,
    },
    Exhausted,
    Broken,
    Failed(CallError),
}

impl ReplayCursor {
    /// Starts a cursor for `initial` (`None` when the document URL did not
    /// parse, treated as exhausted).
    pub(in crate::tiers) fn new(initial: Option<Replay>) -> Self {
        Self {
            state: match initial {
                Some(replay) => CursorState::Active {
                    replay: Box::new(replay),
                    in_flight: None,
                },
                None => CursorState::Exhausted,
            },
        }
    }

    pub(in crate::tiers) fn reset(&mut self, replay: Replay) {
        self.state = CursorState::Active {
            replay: Box::new(replay),
            in_flight: None,
        };
    }

    /// Returns the next (or retried in-flight) call URL, or the cursor's
    /// terminal state.
    pub(in crate::tiers) fn next_call(&mut self) -> CursorNext {
        match &mut self.state {
            CursorState::Active { replay, in_flight } => {
                if let Some(call) = in_flight.clone() {
                    CursorNext::Call(call)
                } else if let Some(call) = replay.next_call() {
                    *in_flight = Some(call.clone());
                    CursorNext::Call(call)
                } else {
                    self.state = CursorState::Exhausted;
                    CursorNext::Exhausted
                }
            }
            CursorState::Exhausted => CursorNext::Exhausted,
            CursorState::Broken => CursorNext::Broken,
            CursorState::Failed(error) => CursorNext::Failed(error.clone()),
        }
    }

    /// Records a successfully delivered JSON response for the in-flight call.
    pub(in crate::tiers) fn mark_answered(&mut self, json: &serde_json::Value) {
        if let CursorState::Active { replay, in_flight } = &mut self.state {
            *in_flight = None;
            replay.answered(json);
        }
    }

    /// Handles a non-terminal call failure; returns `true` when the series can
    /// end cleanly and replay continues, `false` when the cursor is now broken.
    pub(in crate::tiers) fn mark_call_failure(&mut self) -> bool {
        if let CursorState::Active { replay, in_flight } = &mut self.state
            && replay.can_end_on_failure()
        {
            *in_flight = None;
            replay.failed();
            return true;
        }
        self.state = CursorState::Broken;
        false
    }

    pub(in crate::tiers) fn mark_failed(&mut self, error: CallError) {
        self.state = CursorState::Failed(error);
    }

    pub(in crate::tiers) fn mark_broken(&mut self) {
        self.state = CursorState::Broken;
    }
}

/// Replay state returned to `calls::replayed::replay` on a navigation.
pub(in crate::tiers) type NavigationReplay = (
    Plan,
    Option<KeptResponses>,
    Arc<AsyncMutex<ReplayCursor>>,
    Arc<BrowserRun>,
);

/// Replay state returned to `calls::replayed::kept_response(s)`.
pub(in crate::tiers) type KeptReplayState = (
    KeptResponses,
    Arc<AsyncMutex<ReplayCursor>>,
    Arc<BrowserRun>,
);

/// The calls a `discovered_api` page replays, the waits armed for them, its
/// kept-responses collector (when `fetch.kept_responses.urls` is set) and its
/// current document's replay cursor.
pub(super) struct Replaying {
    pub(super) plan: Plan,
    pub(super) waiters: Vec<Waiter>,
    pub(super) kept: Option<KeptResponses>,
    pub(super) cursor: Arc<AsyncMutex<ReplayCursor>>,
}

/// A `page.wait_for_response` armed on a `discovered_api` page: answered
/// with the first replayed call its pattern matches, or told none came.
pub(super) struct Waiter {
    pub(super) pattern: UrlPattern,
    pub(super) answer: oneshot::Sender<Replayed>,
}

/// What a wait is told of the calls replayed for it.
#[derive(Clone)]
pub(in crate::tiers) enum Replayed {
    /// The call its pattern matched.
    Answered(Box<goodfetch_protocol::page::events::PageExchange>),
    /// That call's answer passed a limit: `response_limit_exceeded`.
    PastALimit(goodfetch_engine::response_limits::LimitExceeded),
    /// That call was refused by the Run's egress policy: `egress_refused`.
    Refused(CallError),
    /// None came, so it escalates.
    NoneCame,
}

impl Served {
    pub(in crate::tiers) fn replay_on(&self, page_id: &PageId, plan: Plan) {
        let mut tables = lock(&self.tables);
        let Some(doc) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_document_mut)
        else {
            return;
        };
        let page = &doc.page;
        let kept = page.hand_over.kept_config.as_ref().map(|config| {
            let kept = KeptResponses::new(
                page.hand_over.crawl_request.clone(),
                config.clone(),
                Some(goodfetch_engine::run_trace::RequestLog::new(
                    &page.hand_over.run().trace,
                )),
            );
            kept.bind_page(page_id);
            kept
        });
        let initial = Some(plan.replay(page.document.url.as_url()));
        let cursor = Arc::new(AsyncMutex::owned(
            ReplayCursor::new(initial),
            page.hand_over.run().identity.owner().state_owner(),
        ));
        doc.replay = Some(Box::new(Replaying {
            plan,
            waiters: Vec::new(),
            kept,
            cursor,
        }));
    }

    /// Arms a `page.wait_for_*` waiter on the `discovered_api` page `page_id`,
    /// returning `false` if the page has no replay plan.
    pub(in crate::tiers) fn arm_waiter(
        &self,
        page_id: &PageId,
        pattern: UrlPattern,
        answer: oneshot::Sender<Replayed>,
    ) -> bool {
        let mut tables = lock(&self.tables);
        let Some(replaying) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_document_mut)
            .and_then(|doc| doc.replay.as_deref_mut())
        else {
            return false;
        };
        replaying
            .waiters
            .retain(|waiter| !waiter.answer.is_closed());
        replaying.waiters.push(Waiter { pattern, answer });
        true
    }

    /// Reads the replay plan, collector, cursor, and Run needed to replay
    /// calls after a navigation on `page_id`.
    pub(in crate::tiers) fn navigation_replay(&self, page_id: &PageId) -> Option<NavigationReplay> {
        let tables = lock(&self.tables);
        let doc = tables.pages.get(page_id)?.as_document()?;
        let replaying = doc.replay.as_deref()?;
        Some((
            replaying.plan.clone(),
            replaying.kept.clone(),
            Arc::clone(&replaying.cursor),
            Arc::clone(&doc.page.document.run),
        ))
    }

    /// Resolves the kept-responses collector, cursor, and Run for
    /// `crawl_request.kept_response(s)` on `page_id`, returning `Err(Some(call))`
    /// if the page already escalated or `Err(None)` if no collector exists.
    pub(in crate::tiers) fn resolve_kept_replay(
        &self,
        page_id: &PageId,
    ) -> Result<KeptReplayState, Option<&'static str>> {
        let tables = lock(&self.tables);
        match tables.pages.get(page_id).and_then(PageState::as_document) {
            Some(doc) if doc.page.escalated.is_some() => Err(doc.page.escalated),
            Some(doc) => match doc.replay.as_deref() {
                Some(replaying) => match &replaying.kept {
                    Some(kept) => Ok((
                        kept.clone(),
                        Arc::clone(&replaying.cursor),
                        Arc::clone(&doc.page.document.run),
                    )),
                    None => Err(None),
                },
                None => Err(None),
            },
            None => Err(None),
        }
    }

    /// Reads the stored or capped body of a kept response on a
    /// `discovered_api` page for `response.body`.
    pub(in crate::tiers) fn replayed_kept_body(
        &self,
        page_id: &PageId,
        request_id: &str,
        run: &Arc<BrowserRun>,
    ) -> Option<crate::kept_responses::KeptBodyFuture> {
        let kept = lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .and_then(|doc| doc.replay.as_deref())
            .and_then(|replaying| replaying.kept.clone())?;
        kept.body(request_id, run)
    }

    /// Whether a wait is armed on the served page `page_id`.
    pub(in crate::tiers) fn has_armed_waiters(&self, page_id: &PageId) -> bool {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .and_then(|doc| doc.replay.as_deref())
            .is_some_and(|replaying| {
                replaying
                    .waiters
                    .iter()
                    .any(|waiter| !waiter.answer.is_closed())
            })
    }

    /// Whether any live armed waiter on `page_id` matches `url`.
    pub(in crate::tiers) fn matches_waiter(&self, page_id: &PageId, url: &str) -> bool {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .and_then(|doc| doc.replay.as_deref())
            .is_some_and(|replaying| {
                replaying
                    .waiters
                    .iter()
                    .any(|waiter| !waiter.answer.is_closed() && waiter.pattern.matches(url))
            })
    }

    /// Tells every wait armed on `page_id` matching `url` (or all armed waits
    /// when `url` is `None`) what came of the replay.
    pub(in crate::tiers) fn tell_waiters(
        &self,
        page_id: &PageId,
        url: Option<&str>,
        replayed: &Replayed,
    ) {
        let matched = {
            let mut tables = lock(&self.tables);
            let Some(replaying) = tables
                .pages
                .get_mut(page_id)
                .and_then(PageState::as_document_mut)
                .and_then(|doc| doc.replay.as_deref_mut())
            else {
                return;
            };
            let (matched, waiting): (Vec<Waiter>, Vec<Waiter>) = match url {
                Some(url) => replaying
                    .waiters
                    .drain(..)
                    .partition(|waiter| waiter.pattern.matches(url)),
                None => (std::mem::take(&mut replaying.waiters), Vec::new()),
            };
            replaying.waiters = waiting;
            matched
        };
        for waiter in matched {
            let _ = waiter.answer.send(replayed.clone());
        }
    }
}
