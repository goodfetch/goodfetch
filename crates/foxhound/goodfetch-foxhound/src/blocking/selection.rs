//! Blocking twin of [`crate::CrawlSelection::start`] (ADR 0081, #4832).

use goodfetch_collie_client::{Error, UnsentReason};
use goodfetch_protocol::run::RunId;

use super::{CrawlRun, Foxhound};
use crate::selection::{
    CrawlSelection, CrawlSelectionReview, StartCrawlOutcome, StartCrawlSelectionOptions,
};

/// Blocking twin of [`crate::StartCrawlOutcome`].
#[derive(Debug)]
#[non_exhaustive]
pub enum BlockingStartCrawlOutcome {
    /// The engine accepted `crawl.start` and opened the blocking [`CrawlRun`].
    Started {
        /// Zero-based position from the review.
        position: usize,
        /// The planned (and accepted) Run ID.
        run_id: RunId,
        /// Opened blocking crawl Run handle.
        run: CrawlRun,
    },
    /// The start was never sent to the engine; `run_id` is only the planned ID,
    /// never proof of acceptance.
    Unsent {
        /// Zero-based position from the review.
        position: usize,
        /// The planned Run ID that was not sent.
        run_id: RunId,
        /// Why this entry was not sent.
        reason: UnsentReason,
        /// Underlying client error when rejected locally or expired in queue.
        error: Option<Error>,
    },
    /// The engine explicitly refused `crawl.start`.
    Refused {
        /// Zero-based position from the review.
        position: usize,
        /// The planned Run ID that was refused.
        run_id: RunId,
        /// The refusal returned by the engine.
        error: Error,
    },
    /// The start was dispatched with automatic transport replay suppressed and
    /// its reply was lost, timed out, or cancelled in flight.
    Uncertain {
        /// Zero-based position from the review.
        position: usize,
        /// The planned Run ID whose outcome is uncertain.
        run_id: RunId,
        /// The error that left the outcome uncertain.
        error: Error,
    },
}

impl BlockingStartCrawlOutcome {
    /// Zero-based position of this entry in the reviewed selection.
    #[must_use]
    pub fn position(&self) -> usize {
        match self {
            Self::Started { position, .. }
            | Self::Unsent { position, .. }
            | Self::Refused { position, .. }
            | Self::Uncertain { position, .. } => *position,
        }
    }

    /// Planned Run ID of this entry.
    #[must_use]
    pub fn run_id(&self) -> &RunId {
        match self {
            Self::Started { run_id, .. }
            | Self::Unsent { run_id, .. }
            | Self::Refused { run_id, .. }
            | Self::Uncertain { run_id, .. } => run_id,
        }
    }
}

/// Starts every selected crawl Run in `review` over a blocking [`Foxhound`]
/// connection with automatic transport replay suppressed (`no_resend`).
///
/// # Errors
///
/// `invalid_params` (with zero wire calls) if `review` is stale or does not
/// belong to `selection`.
pub fn start_crawl_selection(
    foxhound: &Foxhound,
    selection: &CrawlSelection,
    review: &CrawlSelectionReview,
    options: StartCrawlSelectionOptions,
) -> Result<Vec<BlockingStartCrawlOutcome>, Error> {
    selection.verify_review(review)?;
    if review.is_empty() {
        return Ok(Vec::new());
    }
    let async_foxhound = foxhound.async_foxhound();
    let selection = selection.clone();
    let review = review.clone();
    let outcomes = foxhound
        .connection
        .wait(async move { selection.start(&review, &async_foxhound, options).await })?;
    Ok(outcomes
        .into_iter()
        .map(|outcome| match outcome {
            StartCrawlOutcome::Started {
                position,
                run_id,
                run,
            } => BlockingStartCrawlOutcome::Started {
                position,
                run_id,
                run: CrawlRun::from_async(run, foxhound.connection.clone()),
            },
            StartCrawlOutcome::Unsent {
                position,
                run_id,
                reason,
                error,
            } => BlockingStartCrawlOutcome::Unsent {
                position,
                run_id,
                reason,
                error,
            },
            StartCrawlOutcome::Refused {
                position,
                run_id,
                error,
            } => BlockingStartCrawlOutcome::Refused {
                position,
                run_id,
                error,
            },
            StartCrawlOutcome::Uncertain {
                position,
                run_id,
                error,
            } => BlockingStartCrawlOutcome::Uncertain {
                position,
                run_id,
                error,
            },
        })
        .collect())
}
