//! Blocking twin of [`crate::CrawlSelection::start`] (ADR 0081, #4832).

use goodfetch_collie_client::{Error, StartOutcome};

use super::{CrawlRun, Foxhound};
use crate::selection::{CrawlSelection, CrawlSelectionReview, StartCrawlSelectionOptions};

/// Blocking twin of [`crate::StartCrawlOutcome`].
pub type BlockingStartCrawlOutcome = StartOutcome<CrawlRun>;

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
        .map(|outcome| {
            outcome.map_run(|run| CrawlRun::from_async(run, foxhound.connection.clone()))
        })
        .collect())
}
