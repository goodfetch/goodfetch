//! [`RunOfCall`] and [`HandlerPages`] seam implementations for
//! [`super::FetchTiers`], connecting Collie's page crate to Foxhound's crawl
//! attempts and served pages (ADRs 0080, 0099, 0105, 0110, 0122, 0140).

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_engine::deadline::Enclosing;
use goodfetch_engine::{Answered, CallContext, GuardAnswer, ReadParams, RunOfCall};
use goodfetch_page::page_value::{
    BrowserPages, HandlerPages, Observer, PageOpening, PageValue, ProgramPages, Reader,
    ServedDocument,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;

use super::{FetchTiers, calls, reading};
use crate::gate::{Admitted, EndedLease, Gate, Lease};

// The Run a raw call names by a page a document tier serves, whose trace
// records it (ADR 0099); a browser page's is Collie's Sessions'.
impl RunOfCall for FetchTiers {
    fn page_run<'a>(
        &'a self,
        page_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
        let run = self
            .served_page(&PageId(page_id.to_owned()))
            .map(|page| page.hand_over().run().identity.id().clone());
        Box::pin(std::future::ready(run))
    }

    fn session_run(&self, _session_id: &str) -> Option<RunId> {
        None
    }
}

impl HandlerPages for FetchTiers {
    /// The value of the attempt named by `opening`: exact
    /// `(crawl_request_id, lease_epoch)` match when live, an ended lease
    /// failing closed with `attempt_ended` when stale, and empty for a
    /// program's own page ([`PageOpening::Program`]).
    fn value(&self, run: &RunId, session: &SessionId, opening: PageOpening<'_>) -> PageValue {
        match opening {
            PageOpening::Program => ProgramPages.value(run, session, opening),
            PageOpening::Handler(attempt) | PageOpening::Own(attempt) => {
                let own = matches!(opening, PageOpening::Own(_));
                match self.served.lookup_attempt(run, attempt, own) {
                    Some(hand_over) => {
                        let (page_check, extractor) =
                            (hand_over.page_check.clone(), hand_over.extractor);
                        PageValue::new(Gate::new(Arc::clone(&hand_over)), Lease::new(hand_over))
                            .with_page_check(page_check)
                            .with_extractor(extractor)
                    }
                    None => PageValue::new(Admitted, EndedLease::new(attempt)),
                }
            }
        }
    }

    /// The response observer of the attempt opening a page: an attempt's own
    /// crawl page ([`PageOpening::Own`]) gets its kept-responses collector
    /// (ADR 0110), WARC capture observer (ADRs 0105, 0122, 0140 C5) and/or a
    /// sample's `discovered_api` capture; a page opened by a handler
    /// ([`PageOpening::Handler`]) gets only the sample capture and
    /// `warc.content: all` capture (no kept-responses observer, ADR 0110); a
    /// program's page gets none.
    fn observer(
        &self,
        run: &RunId,
        session: &SessionId,
        opening: PageOpening<'_>,
    ) -> Option<Observer> {
        match opening {
            PageOpening::Program => ProgramPages.observer(run, session, opening),
            PageOpening::Handler(attempt) => {
                let hand_over = self.served.lookup_attempt(run, attempt, false)?;
                let warc = hand_over
                    .warc
                    .as_ref()
                    .filter(|warc| {
                        warc.content == goodfetch_protocol::foxhound::warc::WarcContent::All
                    })
                    .cloned();
                crate::kept_responses::CombinedObserver::compose(
                    hand_over.capture().cloned(),
                    None,
                    warc,
                )
            }
            PageOpening::Own(attempt) => {
                let hand_over = self.served.lookup_attempt(run, attempt, true)?;
                crate::kept_responses::CombinedObserver::compose(
                    hand_over.capture().cloned(),
                    hand_over.kept_responses().cloned(),
                    hand_over.warc.clone(),
                )
                .or_else(|| ProgramPages.observer(run, session, opening))
            }
        }
    }

    /// The browser tier's document reader of the attempt named by `opening`;
    /// none for a program's page or a stale attempt.
    fn reader(&self, run: &RunId, session: &SessionId, opening: PageOpening<'_>) -> Option<Reader> {
        match opening {
            PageOpening::Program => ProgramPages.reader(run, session, opening),
            PageOpening::Handler(attempt) | PageOpening::Own(attempt) => {
                let own = matches!(opening, PageOpening::Own(_));
                let hand_over = self.served.lookup_attempt(run, attempt, own)?;
                Some(Reader::new(reading::BrowserReader::new(
                    Arc::clone(&self.served),
                    hand_over,
                )))
            }
        }
    }

    fn session_settings(
        &self,
        run: &RunId,
        _session: &SessionId,
        opening: PageOpening<'_>,
    ) -> goodfetch_engine::settings::Values {
        match opening {
            PageOpening::Own(attempt) => self
                .served
                .lookup_attempt(run, attempt, true)
                .map(|hand_over| hand_over.label_settings.clone())
                .unwrap_or_default(),
            PageOpening::Program | PageOpening::Handler(_) => {
                goodfetch_engine::settings::Values::default()
            }
        }
    }

    fn own_secret_headers(
        &self,
        run: &RunId,
        _session: &SessionId,
        opening: PageOpening<'_>,
    ) -> BTreeMap<String, goodfetch_protocol::page::request::SecretHeader> {
        match opening {
            PageOpening::Own(attempt) => self
                .served
                .lookup_attempt(run, attempt, true)
                .map(|hand_over| hand_over.secret_headers().clone())
                .unwrap_or_default(),
            PageOpening::Program | PageOpening::Handler(_) => BTreeMap::new(),
        }
    }

    fn document(&self, page_id: &PageId) -> Option<Arc<ServedDocument>> {
        self.served.document(page_id)
    }

    /// A crawl handler's call encloses the calls on its pages (ADR 0080).
    fn encloses_calls(&self) -> bool {
        true
    }

    /// The handler call enclosing the served page's attempt, through its
    /// lease (ADR 0080).
    fn enclosing(&self, page_id: &PageId) -> Option<Enclosing> {
        self.served.enclosing(page_id)
    }

    fn call(
        &self,
        page_id: &PageId,
        operation: &'static str,
        params: ReadParams<'_>,
        context: &CallContext,
    ) -> Option<GuardAnswer> {
        let served = calls::answer(&self.served, page_id, operation, params)?;
        let context = context.clone();
        Some(Box::pin(async move {
            Answered::encode(&context, &served.await?)
        }))
    }

    fn opened(&self, pages: Arc<dyn BrowserPages>) {
        self.served.set_browser(pages);
    }
}
