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

#[cfg(test)]
mod tests {
    use goodfetch_collie_client::{DispatchDecision, SelectionCancel, StartOutcome, UnsentReason};
    use goodfetch_protocol::foxhound::crawl::{CrawlExtraction, ExtractionFollow};
    use goodfetch_protocol::foxhound::declaration::ExtractionFields;
    use goodfetch_protocol::page::{Asked, FormatsRequest, MarkdownFormat};
    use goodfetch_test_support::TestEnv;

    use super::start_crawl_selection;
    use crate::blocking::Foxhound;
    use crate::{
        ConnectOptions, CrawlSelection, Seed, SelectedCrawlSpec, StartCrawlSelectionOptions,
    };

    fn code_free_spec() -> SelectedCrawlSpec {
        let extraction = CrawlExtraction {
            formats: FormatsRequest {
                markdown: Some(MarkdownFormat::Asked(Asked)),
                ..FormatsRequest::default()
            },
            follow: ExtractionFollow::default(),
            fields: ExtractionFields::default(),
        };
        SelectedCrawlSpec::new(
            extraction,
            [Seed::named("https://example.test/start", "page")],
        )
        .expect("valid code-free crawl spec")
    }

    #[test]
    fn blocking_start_crawl_selection_enforces_stale_review_empty_cancel_and_authorize() {
        let env = TestEnv::new();
        let foxhound =
            Foxhound::connect(ConnectOptions::default().environment(env.env_os())).unwrap();

        let empty_sel = CrawlSelection::new();
        let empty_review = empty_sel.review();
        assert!(
            start_crawl_selection(
                &foxhound,
                &empty_sel,
                &empty_review,
                StartCrawlSelectionOptions::new(),
            )
            .unwrap()
            .is_empty()
        );

        let mut selection = CrawlSelection::new();
        selection.add(code_free_spec().label("first"));
        let stale_review = selection.review();
        selection.add(code_free_spec().label("second"));
        let err = start_crawl_selection(
            &foxhound,
            &selection,
            &stale_review,
            StartCrawlSelectionOptions::new(),
        )
        .unwrap_err();
        assert_eq!(err.code().as_str(), "invalid_params");

        let fresh_review = selection.review();
        let pre_cancel = SelectionCancel::new();
        pre_cancel.cancel();
        let cancelled = start_crawl_selection(
            &foxhound,
            &selection,
            &fresh_review,
            StartCrawlSelectionOptions::new()
                .max_concurrency(2)
                .cancel(pre_cancel),
        )
        .unwrap();
        assert_eq!(cancelled.len(), 2);
        assert!(cancelled.iter().all(|outcome| {
            matches!(
                outcome,
                StartOutcome::Unsent {
                    reason: UnsentReason::Cancelled,
                    error: None,
                    ..
                }
            )
        }));

        let denied = start_crawl_selection(
            &foxhound,
            &selection,
            &fresh_review,
            StartCrawlSelectionOptions::new()
                .max_concurrency(2)
                .authorize(|_| DispatchDecision::permission_revoked("blocked in test")),
        )
        .unwrap();
        assert_eq!(denied.len(), 2);
        assert!(denied.iter().all(|outcome| {
            matches!(
                outcome,
                StartOutcome::Unsent {
                    reason: UnsentReason::PermissionRevoked { .. },
                    error: None,
                    ..
                }
            )
        }));

        foxhound.close().unwrap();
    }
}
