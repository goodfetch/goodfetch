//! What a page's navigation arrived at, read the same way for each load of
//! it: the document's response, or a download, which is published on the
//! call's events; and the Page check's judgement of that document.

use goodfetch_engine::events::Events;
use goodfetch_protocol::page::{PAGE_DOWNLOAD, PageDownload, PageId, PageResponse};

use crate::cdp::driver::Arrived;
use crate::page_navigation::Destination;
use crate::recovery::Judging;
use crate::sessions::OpenPage;

/// The document's response a navigation of the page `page_id` arrived at;
/// none for a document without one, and for a download, which is published
/// on `events`.
pub(super) async fn arrived(
    page_id: &PageId,
    arrived: Arrived,
    events: &Events,
) -> Option<PageResponse> {
    match arrived {
        Arrived::Document(response) => response.map(|response| *response),
        Arrived::Download {
            url,
            suggested_filename,
        } => {
            events
                .publish(
                    &PAGE_DOWNLOAD,
                    Some(&page_id.0),
                    &PageDownload {
                        page_id: page_id.clone(),
                        url,
                        suggested_filename,
                    },
                )
                .await;
            None
        }
    }
}

/// The Page check's judgement of the document `page`'s navigation to
/// `destination` reached.
pub(super) fn judging<'a>(
    page: &'a OpenPage,
    page_id: &'a PageId,
    destination: Destination<'a>,
    blocks: &'a dyn crate::blocks::BlockClassifier,
) -> Judging<'a> {
    Judging {
        run: &page.run,
        session: &page.session,
        page_id,
        driver: &page.driver,
        owner: &page.owner,
        blocks,
        checking: &page.page_check,
        refetch_eligibility: page.refetch_eligibility(page.page_check.login.holds_login()),
        requested: match destination {
            Destination::Url(url) => Some(url),
            Destination::Reload | Destination::Back | Destination::Forward => None,
        },
        operation: Some(destination.operation()),
    }
}

/// The Page check's judgement of the document the page `page` reached by a
/// navigation no navigation call sent, first sent to `requested`: for the
/// call `waiting` that waited for it, or for the page's next call.
pub(super) fn judging_unsent<'a>(
    page: &'a OpenPage,
    page_id: &'a PageId,
    requested: &'a str,
    waiting: Option<&'static str>,
    blocks: &'a dyn crate::blocks::BlockClassifier,
) -> Judging<'a> {
    Judging {
        run: &page.run,
        session: &page.session,
        page_id,
        driver: &page.driver,
        owner: &page.owner,
        blocks,
        checking: &page.page_check,
        refetch_eligibility: page.refetch_eligibility(page.page_check.login.holds_login()),
        requested: Some(requested),
        operation: waiting,
    }
}
