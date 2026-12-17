//! Second-GET document verification for chunked or content-coded documents on
//! the browser tier's charset path (ADR 0118, D13, #1783, #4914).
//!
//! When Foxhound's document reader supplies a sniffed or forced charset, the
//! interception must answer with `Fetch.fulfillRequest`, which causes Chromium
//! to report the navigation finished even if the network cut the body short.
//! For plain `Content-Length` responses, the pipeline compares bytes read with
//! the declared length without hitting the network again. For chunked or
//! content-coded documents, this module sends a single verification GET through
//! a hidden page of the same Session (`browser_fetch::send_tracking`,
//! `BodyRead::Whole`) under the page's full site policy (`NavigationGate`,
//! `LeaseCheck`, mandatory proxy Permits, deadlines, cancellation, Limits, and
//! no cache/recording capture), counts `C5.charset_refetches`, and charges
//! `requests` through `ledger::charging` only when a permitted hop actually
//! leaves the browser.

use goodfetch_sync::{AtomicBool, Ordering};
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::ledger::{ChargeError, Refusal as LedgerRefusal};
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::retry_after::{self, RetryAfter};
use goodfetch_engine::run::{limit_not_understood, limit_reached, state_unavailable};
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::connection::{CancelledBy, ClosedValue, WaitedFor};
use goodfetch_protocol::page::{
    BLOCKED, BlockedDetails, NAVIGATION_FAILED, NavigationFailedDetails, PageId, PageResponse,
    SessionId,
};
use goodfetch_protocol::usage::REQUESTS;
use tokio::sync::watch;

use super::{EngineWork, Session};
use crate::browser_fetch::{self, Body, Fetched};
use crate::browser_run::BrowserRun;
use crate::cdp::driver::{Lost, NavigationGuard, PageDriver};
use crate::errors::{browser_crashed, cancelled, events_lost, renderer_crashed, run_stopped};
use crate::interception::{CharsetExpected, CharsetRefetch, CharsetVerification, EngineRequests};
use crate::proxy::{PROXY_STATUS, Party, SessionProxy, party, proxy_error};

/// Maximum redirects the verification GET follows (the intercepted URL is
/// already the final hop, so this only bounds a site that redirects on retry).
const REDIRECTS: u32 = 5;

/// Diagnostic error code on `navigation_failed` when the verification GET
/// landed on a different final URL than the original intercepted document.
const URL_MISMATCH: &str = "charset_verification_url_mismatch";
/// Diagnostic error code on `navigation_failed` when the verification GET
/// returned a different HTTP status than the original intercepted document.
const STATUS_MISMATCH: &str = "charset_verification_status_mismatch";
/// Diagnostic error code on `navigation_failed` when the verification GET
/// returned different decoded bytes than the original intercepted document.
const BODY_MISMATCH: &str = "charset_verification_body_mismatch";

/// Sends the single verification GET for a page whose document reader supplies
/// a charset on a chunked or content-coded response. Holds a weak reference to
/// its Session to prevent an `Arc` cycle.
#[derive(Clone)]
pub(super) struct Refetcher {
    open: Weak<Session>,
    page_id: watch::Receiver<PageId>,
    session: SessionId,
    driver: PageDriver,
    run: Arc<BrowserRun>,
}

/// Outcome of [`Refetcher::send_verification`], distinguishing an abandoned
/// originating navigation from a verification failure that still belongs to
/// the active call.
enum SendOutcome {
    Finished(Result<Fetched, CallError>),
    Abandoned,
}

impl Refetcher {
    /// Builds a refetcher for the page of `session` (`open`) driven by
    /// `driver` in `run`, reading the live
    /// [`PageValue`](crate::page_value::PageValue) on each verification so
    /// reused pages always check their current gate and lease.
    pub(super) fn of(
        open: Weak<Session>,
        page_id: watch::Receiver<PageId>,
        session: &SessionId,
        driver: &PageDriver,
        run: &Arc<BrowserRun>,
    ) -> Self {
        Self {
            open,
            page_id,
            session: session.clone(),
            driver: driver.clone(),
            run: Arc::clone(run),
        }
    }

    async fn reserve_request(&self) -> Result<goodfetch_engine::ledger::Reservation, CallError> {
        self.run
            .charging
            .reserve(REQUESTS, None, 1)
            .await
            .map_err(|error| match error {
                ChargeError::Refused(LedgerRefusal::Reached(reached)) => limit_reached(&reached),
                ChargeError::Refused(LedgerRefusal::NotUnderstood(limit)) => {
                    limit_not_understood(*limit)
                }
                error => state_unavailable(
                    self.run.identity.id().clone(),
                    self.run.identity.folder(),
                    &error.to_string(),
                ),
            })
    }

    async fn open_verification_page(
        &self,
        open: &Session,
        value: &crate::page_value::PageValue,
        open_remaining: Option<&crate::cdp::driver::RemainingDeadline>,
    ) -> Result<super::EnginePage, CallError> {
        match open_remaining {
            Some(rem) => self
                .driver
                .having_spent(rem.spent)
                .within(
                    Some(&rem.deadline),
                    WaitedFor::BROWSER_ANSWER,
                    open.open_engine_page(value, EngineWork::ArrivingDocument),
                )
                .await
                .and_then(|res| res),
            None => {
                open.open_engine_page(value, EngineWork::ArrivingDocument)
                    .await
            }
        }
    }

    async fn send_verification(
        &self,
        open: Arc<Session>,
        value: &crate::page_value::PageValue,
        expected: CharsetExpected<'_>,
        steps: &EngineRequests,
        sent_any_hop: &AtomicBool,
        nav: &mut NavigationGuard,
    ) -> SendOutcome {
        let open_started = self.run.identity.clock().now();
        let open_remaining = self.driver.remaining_navigation_deadline(nav);
        let mut engine_page = tokio::select! {
            biased;
            () = self.run.identity.owner().cancelled() => {
                return SendOutcome::Finished(Err(run_stopped(&self.run.identity)));
            }
            lost = self.driver.lost() => {
                return SendOutcome::Finished(Err(lost_error(
                    lost,
                    &self.page_id.borrow(),
                    &self.session,
                )));
            }
            () = nav.ended() => {
                return SendOutcome::Abandoned;
            }
            page = self.open_verification_page(&open, value, open_remaining.as_ref()) => match page {
                Ok(page) => page,
                Err(error) => return SendOutcome::Finished(Err(error)),
            },
        };
        drop(open);
        engine_page.share_waits_of(&self.driver);
        let remaining = if nav.was_waiting() {
            self.driver.remaining_navigation_deadline(nav)
        } else {
            let open_elapsed = self
                .run
                .identity
                .clock()
                .now()
                .saturating_duration_since(open_started);
            open_remaining.map(|mut rem| {
                rem.spent = rem.spent.saturating_add(open_elapsed);
                rem
            })
        };
        let request = browser_fetch::Request {
            url: expected.url,
            method: None,
            headers: None,
            post_data: None,
            max_redirects: REDIRECTS,
            option: "fetch.redirect.max",
            limits: Limits::of_run(self.run.identity.settings()),
            read: browser_fetch::BodyRead::Whole,
            placeholders: None,
            observer: None,
        };
        let without_cache = steps.without_cache_and_capture();
        let (driver, document_continued) = engine_page.fetch_parts();
        let (spent, deadline) = match remaining.as_ref() {
            Some(rem) => (rem.spent, Some(&rem.deadline)),
            None => (std::time::Duration::ZERO, None),
        };
        let bounded_driver = driver.having_spent(spent);
        let fetched = tokio::select! {
            biased;
            () = self.run.identity.owner().cancelled() => {
                SendOutcome::Finished(Err(run_stopped(&self.run.identity)))
            }
            lost = self.driver.lost() => {
                SendOutcome::Finished(Err(lost_error(
                    lost,
                    &self.page_id.borrow(),
                    &self.session,
                )))
            }
            () = nav.ended() => {
                SendOutcome::Abandoned
            }
            outcome = browser_fetch::send_tracking(
                &bounded_driver,
                document_continued,
                &without_cache,
                &request,
                sent_any_hop,
                deadline,
            ) => SendOutcome::Finished(outcome),
        };
        engine_page.close().await;
        fetched
    }

    async fn run_verify(
        &self,
        expected: CharsetExpected<'_>,
        steps: &EngineRequests,
        mut nav: NavigationGuard,
    ) -> CharsetVerification {
        if self.run.identity.owner().is_cancelled() {
            return CharsetVerification::Failed(run_stopped(&self.run.identity));
        }
        if self.driver.is_lost() {
            return CharsetVerification::Failed(lost_error(
                self.driver.lost().await,
                &self.page_id.borrow(),
                &self.session,
            ));
        }
        if nav.has_ended() {
            return CharsetVerification::Abandoned;
        }
        let value = self.driver.value();
        if let Err(error) = super::lease_holds(&value) {
            return CharsetVerification::Failed(error);
        }
        if let Some(remaining) = self.driver.remaining_navigation_deadline(&nav)
            && remaining.left().is_zero()
        {
            return CharsetVerification::Failed(
                remaining
                    .deadline
                    .exceeded(WaitedFor::RESPONSE, remaining.deadline.duration()),
            );
        }
        let Some(open) = self.open.upgrade() else {
            return CharsetVerification::Failed(Session::closed_error(&self.session));
        };
        // Await `reserve_request` to completion rather than cancelling it via
        // `select!`, then settle to 0 if cancellation/loss/abandonment raced,
        // so the ledger never leaks an unsettled request reservation (#4914).
        let reservation = match self.reserve_request().await {
            Ok(reservation) => reservation,
            Err(error) => return CharsetVerification::Failed(error),
        };
        if self.run.identity.owner().is_cancelled() {
            let _ = self.run.charging.settle(reservation, 0).await;
            return CharsetVerification::Failed(run_stopped(&self.run.identity));
        }
        if self.driver.is_lost() {
            let _ = self.run.charging.settle(reservation, 0).await;
            return CharsetVerification::Failed(lost_error(
                self.driver.lost().await,
                &self.page_id.borrow(),
                &self.session,
            ));
        }
        if nav.has_ended() {
            let _ = self.run.charging.settle(reservation, 0).await;
            return CharsetVerification::Abandoned;
        }
        if let Err(error) = super::lease_holds(&value) {
            let _ = self.run.charging.settle(reservation, 0).await;
            return CharsetVerification::Failed(error);
        }
        let sent_any_hop = AtomicBool::new(false);
        let outcome = self
            .send_verification(open, &value, expected, steps, &sent_any_hop, &mut nav)
            .await;
        let sent = sent_any_hop.load(Ordering::Acquire);
        if sent {
            self.run
                .identity
                .metrics()
                .counted_work()
                .count(Row::CharsetRefetches);
        }
        let _ = self.run.charging.settle(reservation, u64::from(sent)).await;
        match outcome {
            SendOutcome::Abandoned => CharsetVerification::Abandoned,
            SendOutcome::Finished(Ok(fetched)) => judge_verification(
                self.driver.proxy(),
                self.run.identity.clock().wall(),
                expected,
                fetched,
            ),
            SendOutcome::Finished(Err(error)) => CharsetVerification::Failed(error),
        }
    }
}

impl CharsetRefetch for Refetcher {
    fn verify<'a>(
        &'a self,
        expected: CharsetExpected<'a>,
        steps: &'a EngineRequests,
        nav: NavigationGuard,
    ) -> Pin<Box<dyn Future<Output = CharsetVerification> + Send + 'a>> {
        Box::pin(self.run_verify(expected, steps, nav))
    }
}

/// Judges the verification GET's outcome against the original intercepted
/// response (`expected`): accepts `Whole` only on a complete URL, status, and
/// decoded-byte match, preserving proxy answers, site 429 rate limits (with
/// `Retry-After`), and cut outcomes without substituting bytes or mislabeling
/// a changed response as truncated (#4914).
fn judge_verification(
    proxy: Option<&SessionProxy>,
    received: SystemTime,
    expected: CharsetExpected<'_>,
    fetched: Fetched,
) -> CharsetVerification {
    if let Some(error) = answered_by_proxy(proxy, expected.url, &fetched.response) {
        return CharsetVerification::Failed(error);
    }
    if fetched.response.status == 429 && expected.status != 429 {
        return CharsetVerification::Failed(rate_limited(&fetched.response, received));
    }
    match fetched.body {
        Body::Cut { received, expected } => CharsetVerification::Cut { received, expected },
        Body::Whole(bytes) => {
            if fetched.response.url == expected.url
                && fetched.response.status == expected.status
                && bytes.as_slice() == expected.body
            {
                return CharsetVerification::Whole;
            }
            if fetched.response.status == 429 {
                return CharsetVerification::Failed(rate_limited(&fetched.response, received));
            }
            if fetched.response.url != expected.url {
                return CharsetVerification::Failed(mismatch_error(
                    expected.url,
                    URL_MISMATCH,
                    format!(
                        "charset verification for {} ended at final URL {} instead of {}",
                        expected.url, fetched.response.url, expected.url
                    ),
                ));
            }
            if fetched.response.status != expected.status {
                return CharsetVerification::Failed(mismatch_error(
                    expected.url,
                    STATUS_MISMATCH,
                    format!(
                        "charset verification for {} answered status {} instead of {}",
                        expected.url, fetched.response.status, expected.status
                    ),
                ));
            }
            CharsetVerification::Failed(mismatch_error(
                expected.url,
                BODY_MISMATCH,
                format!(
                    "charset verification for {} returned different decoded bytes ({} bytes vs original {} bytes)",
                    expected.url,
                    bytes.len(),
                    expected.body.len()
                ),
            ))
        }
    }
}

/// `proxy_unavailable` when `response` was answered by the Session's proxy
/// rather than the site (mirroring `page_navigation::answered_by_proxy`).
fn answered_by_proxy(
    proxy: Option<&SessionProxy>,
    url: &str,
    response: &PageResponse,
) -> Option<CallError> {
    let proxy = proxy?;
    let proxy_status = response.headers.get(PROXY_STATUS).map(String::as_str);
    if party(proxy.response(&response.url, proxy_status)) != Party::Proxy {
        return None;
    }
    let error = proxy_status.and_then(proxy_error).unwrap_or_default();
    Some(proxy.answered(url, &error))
}

/// `blocked` (`rate_limit`) for a site 429 on the verification GET, carrying
/// any parsed `Retry-After` so `delivery/failure.rs` and `politeness.rs` keep
/// the refusal and wait.
fn rate_limited(response: &PageResponse, received: SystemTime) -> CallError {
    let date = response.headers.get("date").map(String::as_str);
    let until = response.headers.get("retry-after").and_then(|raw| {
        let RetryAfter::Until(at) = retry_after::read(raw, date, received) else {
            return None;
        };
        jiff::Timestamp::try_from(at).ok()
    });
    let details = BlockedDetails {
        cause: BlockCause::RateLimit,
        url: response.url.clone(),
        status: Some(response.status),
        retry_after: until.map(SystemTime::from),
    };
    let message = format!(
        "charset verification for `{}` answered 429 (rate_limit){}",
        response.url,
        until.map_or_else(String::new, |at| format!("; retry after {at}")),
    );
    CallError::new(&BLOCKED, message, &details)
}

/// `navigation_failed` with a typed diagnostic code for a verification
/// mismatch, never `response_truncated`.
fn mismatch_error(url: &str, code: &str, message: String) -> CallError {
    CallError::new(
        &NAVIGATION_FAILED,
        message,
        &NavigationFailedDetails {
            url: Some(url.to_owned()),
            error: Some(code.to_owned()),
        },
    )
}

/// Translates a lost original page driver during verification into its typed
/// error without modifying `errors.rs`.
fn lost_error(lost: Lost, page_id: &PageId, session: &SessionId) -> CallError {
    match lost {
        Lost::RendererCrashed => renderer_crashed(),
        Lost::BrowserCrashed(exit) => browser_crashed(exit),
        Lost::BrowserQuit => cancelled(CancelledBy::Browser, ClosedValue::Browser),
        Lost::Destroyed => cancelled(CancelledBy::Browser, ClosedValue::Page),
        Lost::EngineClosed => Session::closed_error(session),
        Lost::FellBehind => events_lost(page_id),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, UNIX_EPOCH};

    use goodfetch_protocol::page::{BLOCKED, NAVIGATION_FAILED, RESPONSE_TRUNCATED};

    use super::*;
    use crate::page_value::FetchObservation;

    fn fetched_response(url: &str, status: u16, headers: &[(&str, &str)], body: Body) -> Fetched {
        Fetched {
            response: PageResponse {
                url: url.to_owned(),
                status,
                status_text: String::new(),
                headers: headers
                    .iter()
                    .map(|(k, v)| ((*k).to_ascii_lowercase(), (*v).to_owned()))
                    .collect::<BTreeMap<_, _>>(),
                encoding: None,
                request_id: "req-1".to_owned(),
                from_service_worker: false,
                redirect_chain: Vec::new(),
            },
            body,
            observation: FetchObservation::Live,
        }
    }

    #[test]
    fn judge_verification_accepts_only_complete_match() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let expected = CharsetExpected {
            url: "https://site.test/doc",
            status: 200,
            body: "café".as_bytes(),
        };
        let matched = judge_verification(
            None,
            now,
            expected,
            fetched_response(
                "https://site.test/doc",
                200,
                &[],
                Body::Whole("café".as_bytes().to_vec()),
            ),
        );
        assert!(matches!(matched, CharsetVerification::Whole));
    }

    #[test]
    fn judge_verification_rejects_url_status_and_equal_length_body_mismatches() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let expected = CharsetExpected {
            url: "https://site.test/doc",
            status: 200,
            body: b"hello-world",
        };

        let url_mismatch = judge_verification(
            None,
            now,
            expected,
            fetched_response(
                "https://site.test/other",
                200,
                &[],
                Body::Whole(b"hello-world".to_vec()),
            ),
        );
        let CharsetVerification::Failed(error) = url_mismatch else {
            panic!("URL mismatch must fail");
        };
        assert_eq!(error.code(), NAVIGATION_FAILED.name);
        assert_ne!(error.code(), RESPONSE_TRUNCATED.name);
        assert_eq!(
            error
                .details()
                .and_then(|d| d.get("error"))
                .and_then(serde_json::Value::as_str),
            Some(URL_MISMATCH)
        );

        let status_mismatch = judge_verification(
            None,
            now,
            expected,
            fetched_response(
                "https://site.test/doc",
                201,
                &[],
                Body::Whole(b"hello-world".to_vec()),
            ),
        );
        let CharsetVerification::Failed(error) = status_mismatch else {
            panic!("status mismatch must fail");
        };
        assert_eq!(error.code(), NAVIGATION_FAILED.name);
        assert_eq!(
            error
                .details()
                .and_then(|d| d.get("error"))
                .and_then(serde_json::Value::as_str),
            Some(STATUS_MISMATCH)
        );

        let equal_len_diff = judge_verification(
            None,
            now,
            expected,
            fetched_response(
                "https://site.test/doc",
                200,
                &[],
                Body::Whole(b"HELLO-WORLD".to_vec()),
            ),
        );
        let CharsetVerification::Failed(error) = equal_len_diff else {
            panic!("equal-length changed body must fail");
        };
        assert_eq!(error.code(), NAVIGATION_FAILED.name);
        assert_ne!(error.code(), RESPONSE_TRUNCATED.name);
        assert_eq!(
            error
                .details()
                .and_then(|d| d.get("error"))
                .and_then(serde_json::Value::as_str),
            Some(BODY_MISMATCH)
        );
    }

    #[test]
    fn judge_verification_preserves_429_rate_limit_retry_after_and_cut() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let expected = CharsetExpected {
            url: "https://site.test/doc",
            status: 200,
            body: b"body",
        };
        let limited = judge_verification(
            None,
            now,
            expected,
            fetched_response(
                "https://site.test/doc",
                429,
                &[("retry-after", "30")],
                Body::Whole(b"slow down".to_vec()),
            ),
        );
        let CharsetVerification::Failed(error) = limited else {
            panic!("site 429 must fail with blocked");
        };
        assert_eq!(error.code(), BLOCKED.name);
        let details = error.details().expect("blocked details");
        assert_eq!(
            details.get("cause").and_then(serde_json::Value::as_str),
            Some("rate_limit")
        );
        assert_eq!(
            details.get("status").and_then(serde_json::Value::as_u64),
            Some(429)
        );
        assert!(
            details
                .get("retry_after")
                .and_then(|v| v.as_str())
                .is_some(),
            "429 must preserve parsed Retry-After timestamp: {details:?}"
        );

        let cut = judge_verification(
            None,
            now,
            expected,
            fetched_response(
                "https://site.test/doc",
                200,
                &[],
                Body::Cut {
                    received: 2,
                    expected: None,
                },
            ),
        );
        assert!(matches!(
            cut,
            CharsetVerification::Cut {
                received: 2,
                expected: None
            }
        ));
    }

    #[test]
    fn judge_verification_preserves_429_when_expected_is_429() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let expected = CharsetExpected {
            url: "https://site.test/doc",
            status: 429,
            body: b"rate limited req-a",
        };
        let same = judge_verification(
            None,
            now,
            expected,
            fetched_response(
                "https://site.test/doc",
                429,
                &[("retry-after", "45")],
                Body::Whole(b"rate limited req-a".to_vec()),
            ),
        );
        assert!(matches!(same, CharsetVerification::Whole));

        let dynamic = judge_verification(
            None,
            now,
            expected,
            fetched_response(
                "https://site.test/doc",
                429,
                &[("retry-after", "45")],
                Body::Whole(b"rate limited req-b".to_vec()),
            ),
        );
        let CharsetVerification::Failed(error) = dynamic else {
            panic!("429 verifier with dynamic body must fail with blocked rate_limit");
        };
        assert_eq!(error.code(), BLOCKED.name);
        let details = error.details().expect("blocked details");
        assert_eq!(
            details.get("cause").and_then(serde_json::Value::as_str),
            Some("rate_limit")
        );
        assert_eq!(
            details.get("status").and_then(serde_json::Value::as_u64),
            Some(429)
        );
        assert!(
            details
                .get("retry_after")
                .and_then(serde_json::Value::as_str)
                .is_some(),
            "dynamic 429 verifier must keep Retry-After: {details:?}"
        );
    }
}
