//! Cancellation trace guard for the Challenge ladder.
//!
//! Records a `cancelled` step in the Run trace if the ladder future is dropped
//! by `$/cancel` before completing.

use std::sync::Arc;

use goodfetch_protocol::page::challenge::{ChallengeStep, ChallengeStepOutcome};
use goodfetch_protocol::page::{PageId, SessionId};

use crate::browser_run::BrowserRun;
use crate::challenge_ladder::{ChallengeLadder, LadderState};
use crate::sessions::OpenPage;
use crate::trace;

/// Records a `cancelled` step in the Run trace if the ladder future is dropped
/// by `$/cancel` before completing.
pub(super) struct CancelTrace {
    run: Arc<BrowserRun>,
    page_id: PageId,
    session_id: SessionId,
    url: String,
    status: u16,
    block_cause: String,
    step: ChallengeStep,
    finished: bool,
}

impl CancelTrace {
    pub(super) fn new(page: &OpenPage, page_id: &PageId, ladder: &ChallengeLadder) -> Self {
        Self {
            run: Arc::clone(&page.run),
            page_id: page_id.clone(),
            session_id: page.session.clone(),
            url: ladder.url().to_owned(),
            status: ladder.status(),
            block_cause: ladder.block_cause().as_str().to_owned(),
            step: ChallengeStep::FilterRetry,
            finished: false,
        }
    }

    pub(super) fn set_step(&mut self, step: ChallengeStep, ladder: &ChallengeLadder) {
        self.step = step;
        ladder.url().clone_into(&mut self.url);
        self.status = ladder.status();
        ladder
            .block_cause()
            .as_str()
            .clone_into(&mut self.block_cause);
    }

    pub(super) fn finish(&mut self) {
        self.finished = true;
    }
}

impl Drop for CancelTrace {
    fn drop(&mut self) {
        if self.finished || !self.run.trace.logs_provenance() {
            return;
        }
        let page_id = self.page_id.clone();
        let session_id = self.session_id.clone();
        let url = self.url.clone();
        let status = self.status;
        let block_cause = self.block_cause.clone();
        let step = self.step;
        let trace = self.run.trace.clone();
        self.run.identity.spawn(async move {
            trace::provenance_with(&trace, || {
                serde_json::json!({
                    "action": crate::challenge_ladder::TRACE_ACTION,
                    "page_id": page_id,
                    "session_id": session_id,
                    "url": url,
                    "status": status,
                    "block_cause": block_cause,
                    "state": LadderState::Cancelled.as_str(),
                    "step": step.as_str(),
                    "outcome": ChallengeStepOutcome::Cancelled.as_str(),
                    "reason": "call_cancelled",
                })
            })
            .await;
        });
    }
}
