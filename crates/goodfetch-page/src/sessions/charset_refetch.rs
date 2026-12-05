//! Second-GET cut detection for chunked or content-coded documents on the
//! browser tier's charset path (ADR 0118, D13, #1783).
//!
//! When Foxhound's document reader supplies a sniffed or forced charset, the
//! interception must answer with `Fetch.fulfillRequest`, which causes Chromium
//! to report the navigation finished even if the network cut the body short.
//! For plain `Content-Length` responses, the pipeline compares bytes read with
//! the declared length without hitting the network again. For chunked or
//! content-coded documents, this module sends a single verification GET through
//! a hidden page of the same Session (`browser_fetch::send`, `BodyRead::Whole`),
//! counts `C5.charset_refetches`, and charges `requests` through
//! `ledger::charging`.

use std::pin::Pin;
use std::sync::{Arc, Weak};

use goodfetch_counted_work::Row;
use goodfetch_engine::ledger::{ChargeError, Refusal as LedgerRefusal};
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::run::{limit_not_understood, limit_reached, state_unavailable};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::usage::REQUESTS;

use super::{EngineWork, Session};
use crate::browser_fetch::{self, Body};
use crate::browser_run::BrowserRun;
use crate::cdp::driver::PageDriver;
use crate::interception::{CharsetRefetch, CharsetVerification, EngineRequests};

/// Maximum redirects the verification GET follows (the intercepted URL is
/// already the final hop, so this only bounds a site that redirects on retry).
const REDIRECTS: u32 = 5;

/// Sends the single verification GET for a page whose document reader supplies
/// a charset on a chunked or content-coded response. Holds a weak reference to
/// its Session to prevent an `Arc` cycle.
#[derive(Clone)]
pub(super) struct Refetcher {
    open: Weak<Session>,
    session: SessionId,
    driver: PageDriver,
    run: Arc<BrowserRun>,
}

impl Refetcher {
    /// Builds a refetcher for the page of `session` (`open`) driven by
    /// `driver` in `run`, reading the live
    /// [`PageValue`](crate::page_value::PageValue) on each verification so
    /// reused pages always check their current lease.
    pub(super) fn of(
        open: Weak<Session>,
        session: &SessionId,
        driver: &PageDriver,
        run: &Arc<BrowserRun>,
    ) -> Self {
        Self {
            open,
            session: session.clone(),
            driver: driver.clone(),
            run: Arc::clone(run),
        }
    }

    async fn run_verify(&self, url: &str, steps: &EngineRequests) -> CharsetVerification {
        self.run
            .identity
            .metrics()
            .counted_work()
            .count(Row::CharsetRefetches);
        let reservation = match self.run.charging.reserve(REQUESTS, None, 1).await {
            Ok(reservation) => reservation,
            Err(ChargeError::Refused(LedgerRefusal::Reached(reached))) => {
                return CharsetVerification::Failed(limit_reached(&reached));
            }
            Err(ChargeError::Refused(LedgerRefusal::NotUnderstood(limit))) => {
                return CharsetVerification::Failed(limit_not_understood(*limit));
            }
            Err(error) => {
                return CharsetVerification::Failed(state_unavailable(
                    self.run.identity.id().clone(),
                    self.run.identity.folder(),
                    &error.to_string(),
                ));
            }
        };
        let value = self.driver.value().without_gate();
        let Some(open) = self.open.upgrade() else {
            let _ = self.run.charging.settle(reservation, 0).await;
            return CharsetVerification::Failed(Session::closed_error(&self.session));
        };
        let mut engine_page = match open
            .open_engine_page(&value, EngineWork::ArrivingDocument)
            .await
        {
            Ok(page) => page,
            Err(error) => {
                let _ = self.run.charging.settle(reservation, 0).await;
                return CharsetVerification::Failed(error);
            }
        };
        drop(open);
        let limits = Limits::of_run(self.run.identity.settings());
        let request = browser_fetch::Request {
            url,
            method: None,
            headers: None,
            post_data: None,
            max_redirects: REDIRECTS,
            option: "fetch.redirect.max",
            limits,
            read: browser_fetch::BodyRead::Whole,
            placeholders: None,
            observer: None,
        };
        let without_cache = steps.without_caching();
        let (driver, document_continued) = engine_page.fetch_parts();
        let fetched =
            browser_fetch::send(driver, document_continued, &without_cache, &request).await;
        engine_page.close().await;
        let _ = self.run.charging.settle(reservation, 1).await;
        match fetched {
            Ok(fetched) => match fetched.body {
                Body::Whole(_) => CharsetVerification::Whole,
                Body::Cut { received, expected } => CharsetVerification::Cut { received, expected },
            },
            Err(error) => CharsetVerification::Failed(error),
        }
    }
}

impl CharsetRefetch for Refetcher {
    fn verify<'a>(
        &'a self,
        url: &'a str,
        steps: &'a EngineRequests,
    ) -> Pin<Box<dyn Future<Output = CharsetVerification> + Send + 'a>> {
        Box::pin(self.run_verify(url, steps))
    }
}
