//! WARC capture tap and browser-tier response observer (ADRs 0105, 0122 and
//! 0140 D9; spec #582): wraps a [`Transport`] for HTTP/browser-fetch tiers and
//! implements [`ResponseObserver`] for browser/`light_browser` tiers so every
//! tier records redacted, secret-masked [`SanitizedExchange`] values into the
//! attempt's buffer for atomic commit alongside the attempt's outcome.
//!
//! When `warc.enabled` is false, no tap or observer is installed and no work
//! is done.

use std::fmt;
use std::sync::{Arc, OnceLock};

use bytes::{Bytes, BytesMut};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::mask::Mask;
use goodfetch_engine::response_cache::{CacheRequest, ResponseHead};
use goodfetch_engine::response_recording::SanitizedExchange;
use goodfetch_engine::sync::StateOwner;
use goodfetch_page::page_value::{Kept, ObservedOrigin, ObservedResponse, ResponseObserver};
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::warc::WarcContent;
use url::Url;

use crate::driver::{Body, Hop, Reuse, Sending, Sent, Transport};
use crate::sync::Mutex;

/// Per-attempt WARC capture configuration and exchange buffer.
#[derive(Clone)]
pub struct WarcCapture {
    /// Whether to capture `all` exchanges (including subresources on the
    /// browser tier, `robots.txt`, and `page.request`) or only `documents`
    /// (document + redirect hops).
    pub content: WarcContent,
    mask: Mask,
    clock: Clock,
    exchanges: Arc<Mutex<Vec<SanitizedExchange>>>,
}

impl fmt::Debug for WarcCapture {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WarcCapture")
            .field("content", &self.content)
            .finish_non_exhaustive()
    }
}

impl WarcCapture {
    /// Creates an empty capture buffer for one attempt, binding its lock to
    /// `owner` so a panic holding it interrupts only that Run (ADR 0148).
    #[must_use]
    pub fn new(content: WarcContent, mask: Mask, clock: Clock, owner: StateOwner) -> Self {
        Self {
            content,
            mask,
            clock,
            exchanges: Arc::new(Mutex::owned(Vec::new(), owner)),
        }
    }

    /// Drains all captured, sanitized exchanges in the order they completed.
    #[must_use]
    pub fn take(&self) -> Vec<SanitizedExchange> {
        std::mem::take(&mut *self.exchanges.lock())
    }

    fn record(&self, request: CacheRequest, head: ResponseHead, body: Bytes, truncated: bool) {
        let masks = self.mask.masks();
        let exchange =
            SanitizedExchange::from_raw(masks, request, head, body, truncated, self.clock.wall());
        self.exchanges.lock().push(exchange);
    }

    /// Drop-safe variant of [`Self::record`]: skips recording while unwinding
    /// or when `Masks` is interrupted, and locks via `lock_on_drop` so `Drop`
    /// never double-panics into `SIGABRT` (ADR 0148).
    fn record_on_drop(
        &self,
        request: CacheRequest,
        head: ResponseHead,
        body: Bytes,
        truncated: bool,
    ) {
        if std::thread::panicking() {
            return;
        }
        let masks = self.mask.masks();
        if masks.is_interrupted() {
            return;
        }
        let exchange =
            SanitizedExchange::from_raw(masks, request, head, body, truncated, self.clock.wall());
        if let Some(mut exchanges) = self.exchanges.lock_on_drop() {
            exchanges.push(exchange);
        }
    }
}

/// Strips `Content-Encoding` and `Content-Length` from headers of an already
/// decoded, complete response body (browser / `browser_fetch` tiers) so the
/// archived exchange's headers match its decoded body bytes (ADRs 0105 and
/// 0118).
fn strip_decoded_codings(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .filter(|(name, _)| {
            !name.eq_ignore_ascii_case("content-encoding")
                && !name.eq_ignore_ascii_case("content-length")
        })
        .collect()
}

/// Whether `method` and `status` legitimately carry no response body.
fn is_bodiless_or_redirect(method: &str, status: u16) -> bool {
    method.eq_ignore_ascii_case("HEAD")
        || matches!(status, 204 | 304)
        || (300..400).contains(&status)
}

static HTTP_SCHEME_PATTERN: OnceLock<UrlPattern> = OnceLock::new();

fn http_scheme_pattern() -> UrlPattern {
    HTTP_SCHEME_PATTERN
        .get_or_init(|| UrlPattern::regex(r"^https?://").expect("invariant: scheme regex compiles"))
        .clone()
}

impl ResponseObserver for WarcCapture {
    fn kept(&self) -> Kept {
        match self.content {
            WarcContent::All => Kept {
                urls: vec![http_scheme_pattern()],
                documents: true,
                byte_cap: usize::MAX,
            },
            WarcContent::Documents => Kept {
                urls: Vec::new(),
                documents: true,
                byte_cap: usize::MAX,
            },
        }
    }

    fn on_response(&self, response: &ObservedResponse<'_>, body: Option<&[u8]>) {
        if self.content == WarcContent::Documents && response.origin != ObservedOrigin::MainDocument
        {
            return;
        }
        let Ok(url) = Url::parse(response.url) else {
            return;
        };
        if !matches!(url.scheme(), "http" | "https") {
            return;
        }
        let request = CacheRequest::new(
            response.method,
            &url,
            response.request_headers,
            Bytes::copy_from_slice(response.request_body),
        );
        let truncated = response.truncated
            || (body.is_none() && !is_bodiless_or_redirect(response.method, response.status));
        let headers = if truncated {
            response.headers.to_vec()
        } else {
            strip_decoded_codings(response.headers.to_vec())
        };
        let head = ResponseHead {
            status: response.status,
            headers,
        };
        let body = body.map(Bytes::copy_from_slice).unwrap_or_default();
        self.record(request, head, body, truncated);
    }
}

/// Wraps `transport` so every completed (or dropped, e.g. redirect) HTTP
/// exchange is captured into `capture`.
pub(crate) fn wrap(capture: WarcCapture, transport: Arc<dyn Transport>) -> Arc<dyn Transport> {
    Arc::new(WarcTap { transport, capture })
}

struct WarcTap {
    transport: Arc<dyn Transport>,
    capture: WarcCapture,
}

impl Transport for WarcTap {
    fn tier(&self) -> FetchTier {
        self.transport.tier()
    }

    fn proxy(&self) -> Option<Url> {
        self.transport.proxy()
    }

    fn presents(&self, url: &Url) -> crate::headers::Headers {
        self.transport.presents(url)
    }

    fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(async move {
            let is_head = hop.method.as_str().eq_ignore_ascii_case("HEAD");
            let request = CacheRequest::new(
                hop.method.as_str(),
                &hop.url,
                hop.headers.as_pairs(),
                hop.body.clone().unwrap_or_default(),
            );
            let sent = self.transport.send(hop, reuse).await?;
            let decoded = sent.decoded;
            let head = ResponseHead {
                status: sent.status,
                headers: sent.headers.as_pairs().to_vec(),
            };
            Ok(Sent {
                body: Box::new(TappedBody {
                    body: sent.body,
                    read: BytesMut::new(),
                    pending: Some(Pending {
                        capture: self.capture.clone(),
                        request,
                        head,
                        is_head,
                        decoded,
                    }),
                }),
                ..sent
            })
        })
    }
}

struct Pending {
    capture: WarcCapture,
    request: CacheRequest,
    head: ResponseHead,
    is_head: bool,
    decoded: bool,
}

impl Pending {
    fn finish_head(mut self, truncated: bool) -> (WarcCapture, CacheRequest, ResponseHead) {
        if self.decoded && !truncated {
            self.head.headers = strip_decoded_codings(self.head.headers);
        }
        (self.capture, self.request, self.head)
    }
}

struct TappedBody {
    body: Box<dyn Body>,
    read: BytesMut,
    pending: Option<Pending>,
}

impl Body for TappedBody {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        Box::pin(async move {
            match self.body.chunk().await {
                Ok(Some(chunk)) => {
                    self.read.extend_from_slice(&chunk);
                    Ok(Some(chunk))
                }
                Ok(None) => {
                    if let Some(pending) = self.pending.take() {
                        let body = std::mem::take(&mut self.read).freeze();
                        let (capture, request, head) = pending.finish_head(false);
                        capture.record(request, head, body, false);
                    }
                    Ok(None)
                }
                Err(error) => {
                    if let Some(pending) = self.pending.take() {
                        let body = std::mem::take(&mut self.read).freeze();
                        let (capture, request, head) = pending.finish_head(true);
                        capture.record(request, head, body, true);
                    }
                    Err(error)
                }
            }
        })
    }
}

impl Drop for TappedBody {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            // Only responses that legitimately carry no body (HEAD, 204, 304)
            // or redirect hops dropped unread are complete; any other body
            // dropped before EOF was aborted/size-limited and is truncated.
            let no_body_expected = pending.is_head
                || matches!(pending.head.status, 204 | 304)
                || ((300..400).contains(&pending.head.status) && self.read.is_empty());
            let truncated = !no_body_expected;
            let body = std::mem::take(&mut self.read).freeze();
            let (capture, request, head) = pending.finish_head(truncated);
            capture.record_on_drop(request, head, body, truncated);
        }
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::mask::{Masks, Redaction};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::foxhound::warc::WarcContent;

    use super::*;

    struct EmptyBody;

    impl Body for EmptyBody {
        fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
            Box::pin(async { Ok(None) })
        }
    }

    fn make_tapped(
        capture: &WarcCapture,
        method: &str,
        status: u16,
        already_read: &[u8],
    ) -> TappedBody {
        let url = Url::parse("https://example.test/page").unwrap();
        let request = CacheRequest::new(method, &url, &[], Bytes::new());
        let head = ResponseHead {
            status,
            headers: Vec::new(),
        };
        let mut read = BytesMut::new();
        read.extend_from_slice(already_read);
        TappedBody {
            body: Box::new(EmptyBody),
            read,
            pending: Some(Pending {
                capture: capture.clone(),
                request,
                head,
                is_head: method.eq_ignore_ascii_case("HEAD"),
                decoded: false,
            }),
        }
    }

    fn feed_sample_observations(capture: &WarcCapture) {
        let page_id = goodfetch_protocol::page::PageId("page-1".to_owned());
        let doc_headers = [
            ("content-type".to_owned(), "text/html".to_owned()),
            ("content-encoding".to_owned(), "gzip".to_owned()),
            ("content-length".to_owned(), "42".to_owned()),
        ];
        let img_headers = [("content-type".to_owned(), "image/png".to_owned())];
        let font_headers = [("content-type".to_owned(), "font/woff2".to_owned())];
        let doc_obs = ObservedResponse {
            page_id: &page_id,
            request_id: "r1",
            url: "https://site.test/",
            method: "GET",
            request_headers: &[],
            request_body: &[],
            origin: ObservedOrigin::MainDocument,
            body_length: 11,
            status: 200,
            status_text: "OK",
            headers: &doc_headers,
            from_service_worker: false,
            truncated: false,
        };
        let img_obs = ObservedResponse {
            request_id: "r2",
            url: "https://site.test/logo.png",
            origin: ObservedOrigin::Subresource,
            body_length: 4,
            headers: &img_headers,
            ..doc_obs
        };
        let font_obs = ObservedResponse {
            request_id: "r3",
            url: "https://site.test/font.woff2",
            origin: ObservedOrigin::Subresource,
            body_length: 4,
            headers: &font_headers,
            ..doc_obs
        };
        let data_obs = ObservedResponse {
            request_id: "r4",
            url: "data:image/png;base64,AA",
            origin: ObservedOrigin::Subresource,
            body_length: 2,
            headers: &img_headers,
            ..doc_obs
        };
        capture.on_response(&doc_obs, Some(b"<h1>hi</h1>"));
        capture.on_response(&img_obs, Some(b"\x89PNG"));
        capture.on_response(&font_obs, Some(b"wOF2"));
        capture.on_response(&data_obs, Some(b"AA"));
    }

    #[test]
    fn warc_capture_as_observer_filters_all_vs_documents_and_strips_decoded_codings() {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let masks = Masks::new();
        let all = WarcCapture::new(
            WarcContent::All,
            masks.for_run(Redaction::On),
            Clock::system(),
            owner.state_owner(),
        );
        let docs = WarcCapture::new(
            WarcContent::Documents,
            masks.for_run(Redaction::On),
            Clock::system(),
            owner.state_owner(),
        );

        assert!(all.kept().documents);
        assert!(
            all.kept()
                .urls
                .iter()
                .any(|p| p.matches("http://a.test/img.png"))
        );
        assert!(
            !all.kept()
                .urls
                .iter()
                .any(|p| p.matches("data:image/png;base64,AA"))
        );
        assert!(docs.kept().documents);
        assert!(
            docs.kept().urls.is_empty(),
            "documents mode must not pause subresources on C5"
        );

        feed_sample_observations(&all);
        feed_sample_observations(&docs);

        let all_recorded = all.take();
        let all_urls: Vec<&str> = all_recorded.iter().map(|e| e.url.as_str()).collect();
        assert_eq!(
            all_urls,
            vec![
                "https://site.test/",
                "https://site.test/logo.png",
                "https://site.test/font.woff2",
            ]
        );
        assert!(
            all_recorded[0]
                .response_headers
                .iter()
                .all(|(k, _)| !k.eq_ignore_ascii_case("content-encoding")
                    && !k.eq_ignore_ascii_case("content-length")),
            "complete browser bodies are already decoded, so coding headers must be stripped"
        );

        let docs_recorded = docs.take();
        let docs_urls: Vec<&str> = docs_recorded.iter().map(|e| e.url.as_str()).collect();
        assert_eq!(docs_urls, vec!["https://site.test/"]);
    }

    #[test]
    fn warc_tap_strips_codings_when_transport_returns_decoded_body() {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let masks = Masks::new();
        let capture = WarcCapture::new(
            WarcContent::All,
            masks.for_run(Redaction::On),
            Clock::system(),
            owner.state_owner(),
        );
        let url = Url::parse("https://example.test/page").unwrap();
        let request = CacheRequest::new("GET", &url, &[], Bytes::new());
        let head = ResponseHead {
            status: 200,
            headers: vec![
                ("content-type".to_owned(), "text/html".to_owned()),
                ("content-encoding".to_owned(), "gzip".to_owned()),
                ("content-length".to_owned(), "10".to_owned()),
            ],
        };
        let mut body = TappedBody {
            body: Box::new(EmptyBody),
            read: BytesMut::from(&b"<html>plain</html>"[..]),
            pending: Some(Pending {
                capture: capture.clone(),
                request,
                head,
                is_head: false,
                decoded: true,
            }),
        };
        let next = goodfetch_test_support::runtime()
            .block_on(body.chunk())
            .unwrap();
        assert!(next.is_none());
        let recorded = capture.take();
        assert_eq!(recorded.len(), 1);
        assert!(!recorded[0].truncated);
        assert_eq!(recorded[0].response_body, b"<html>plain</html>");
        assert!(
            recorded[0]
                .response_headers
                .iter()
                .all(|(k, _)| !k.eq_ignore_ascii_case("content-encoding")
                    && !k.eq_ignore_ascii_case("content-length"))
        );
    }

    #[test]
    fn dropped_body_marks_aborted_responses_truncated_and_bodyless_complete() {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let masks = Masks::new();
        let capture = WarcCapture::new(
            WarcContent::All,
            masks.for_run(Redaction::On),
            Clock::system(),
            owner.state_owner(),
        );

        drop(make_tapped(&capture, "GET", 200, b"partial"));
        drop(make_tapped(&capture, "GET", 200, b""));
        drop(make_tapped(&capture, "HEAD", 200, b""));
        drop(make_tapped(&capture, "GET", 204, b""));
        drop(make_tapped(&capture, "GET", 304, b""));
        drop(make_tapped(&capture, "GET", 302, b""));
        drop(make_tapped(&capture, "GET", 302, b"partial-redirect"));

        let recorded = capture.take();
        let flags: Vec<(u16, bool)> = recorded.iter().map(|e| (e.status, e.truncated)).collect();
        assert_eq!(
            flags,
            vec![
                (200, true),
                (200, true),
                (200, false),
                (204, false),
                (304, false),
                (302, false),
                (302, true),
            ]
        );
    }

    #[test]
    fn drop_while_unwinding_skips_recording_without_double_panic() {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let masks = Masks::new();
        let capture = WarcCapture::new(
            WarcContent::All,
            masks.for_run(Redaction::On),
            Clock::system(),
            owner.state_owner(),
        );

        let cap_clone = capture.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _body = make_tapped(&cap_clone, "GET", 200, b"mid-stream");
            panic!("simulated panic while holding TappedBody");
        }));
        assert!(result.is_err());
        assert!(
            capture.take().is_empty(),
            "unwind drop must not record partial exchange or double-panic"
        );
    }
}
