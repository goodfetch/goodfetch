//! HTTP-tier and browser-tier WARC capture (ADRs 0105 and 0122; spec #582):
//! [`WarcTap`] wraps an HTTP-tier [`Transport`] (including `browser_fetch` and
//! `discovered_api`) to tee each response body as it is read, and
//! [`WarcCapture`] implements [`ResponseObserver`] for browser-tier pages
//! (including subresources and `page.request` under `warc.content: all`). Both
//! record redacted, secret-masked [`SanitizedExchange`] values into the
//! attempt's buffer so the crawl writes and commits them atomically with the
//! attempt's outcome.
//!
//! When `warc.enabled` is false, neither tap nor observer is installed and no
//! work is done.

use std::fmt;
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::mask::Mask;
use goodfetch_engine::response_cache::{CacheRequest, ResponseHead};
use goodfetch_engine::response_recording::SanitizedExchange;
use goodfetch_engine::sync::StateOwner;
use goodfetch_page::page_value::{Kept, ObservedResponse, ResponseObserver};
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_protocol::foxhound::warc::WarcContent;
use url::Url;

use crate::driver::{Body, Finishing, Hop, ObservationTime, Reuse, Sending, Sent, Transport};
use crate::sync::Mutex;

/// Per-attempt WARC capture configuration and exchange buffer.
#[derive(Clone)]
pub struct WarcCapture {
    /// Whether to capture `all` exchanges (including robots.txt, subresources
    /// and `page.request`) or only `documents` (document + redirect hops).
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

impl ResponseObserver for WarcCapture {
    fn kept(&self) -> Kept {
        let urls = match self.content {
            WarcContent::All => {
                vec![UrlPattern::glob("").expect("invariant: the empty glob compiles")]
            }
            WarcContent::Documents => Vec::new(),
        };
        Kept {
            urls,
            byte_cap: usize::MAX,
        }
    }

    fn kept_documents(&self) -> Vec<UrlPattern> {
        match self.content {
            WarcContent::All => Vec::new(),
            WarcContent::Documents => {
                vec![UrlPattern::glob("").expect("invariant: the empty glob compiles")]
            }
        }
    }

    fn on_response(&self, response: &ObservedResponse<'_>, body: Option<&[u8]>) {
        if self.content == WarcContent::Documents && !response.is_main_frame_document {
            return;
        }
        let Ok(url) = Url::parse(response.url) else {
            return;
        };
        if !matches!(url.scheme(), "http" | "https") {
            return;
        }
        let no_body_expected = metadata_only(response.method, response.status)
            || (300..400).contains(&response.status);
        let (body_bytes, truncated) = match body {
            Some(bytes) => (Bytes::copy_from_slice(bytes), false),
            None if no_body_expected => (Bytes::new(), false),
            None if !response.from_the_network => return,
            None => (Bytes::new(), true),
        };
        let request = CacheRequest::new(
            response.method,
            &url,
            response.request_headers,
            response
                .request_body
                .map(Bytes::copy_from_slice)
                .unwrap_or_default(),
        );
        // Browser observations are decoded. Redirects come without a body.
        let head = ResponseHead {
            status: response.status,
            headers: response.headers.to_vec(),
        };
        let head = decoded_head(response.method, head, truncated);
        self.record(request, head, body_bytes, truncated);
    }

    fn on_page_request(
        &self,
        request: &CacheRequest,
        head: &ResponseHead,
        body: &[u8],
        truncated: bool,
    ) {
        if self.content != WarcContent::All {
            return;
        }
        self.record(
            request.clone(),
            head.clone(),
            Bytes::copy_from_slice(body),
            truncated,
        );
    }
}

fn metadata_only(method: &str, status: u16) -> bool {
    method.eq_ignore_ascii_case("HEAD") || matches!(status, 204 | 304)
}

fn decoded_head(method: &str, head: ResponseHead, truncated: bool) -> ResponseHead {
    if truncated || metadata_only(method, head.status) {
        head
    } else {
        head.for_decoded_body()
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
    crate::driver::delegate_transport_meta!(transport, presents);

    fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(async move {
            let request = CacheRequest::new(
                hop.method.as_str(),
                &hop.url,
                hop.headers.as_pairs(),
                hop.body.clone().unwrap_or_default(),
            );
            let sent = self.transport.send(hop, reuse).await?;
            let head = ResponseHead {
                status: sent.status,
                headers: sent.headers.as_pairs().to_vec(),
            };
            Ok(Sent {
                body: Box::new(TappedBody {
                    body: sent.body,
                    read: BytesMut::new(),
                    ended: false,
                    pending: Some(Pending {
                        capture: self.capture.clone(),
                        request,
                        head,
                        decoded: sent.decoded,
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
    decoded: bool,
}

struct TappedBody {
    body: Box<dyn Body>,
    read: BytesMut,
    ended: bool,
    pending: Option<Pending>,
}

#[derive(Clone, Copy)]
enum BodyEnd {
    Complete,
    Truncated,
    Dropped,
}

impl TappedBody {
    fn complete(&mut self, end: BodyEnd) {
        let Some(Pending {
            capture,
            request,
            head,
            decoded,
        }) = self.pending.take()
        else {
            return;
        };
        let body = std::mem::take(&mut self.read).freeze();
        let truncated = match end {
            BodyEnd::Complete => false,
            BodyEnd::Truncated => true,
            BodyEnd::Dropped => {
                // A redirect can be followed without reading its body. A
                // partially read redirect still records a cut.
                let unread_redirect = (300..400).contains(&head.status) && body.is_empty();
                !unread_redirect && !metadata_only(&request.method, head.status)
            }
        };
        let head = if decoded {
            decoded_head(&request.method, head, truncated)
        } else {
            head
        };
        match end {
            BodyEnd::Dropped => capture.record_on_drop(request, head, body, truncated),
            BodyEnd::Complete | BodyEnd::Truncated => {
                capture.record(request, head, body, truncated);
            }
        }
    }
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
                    self.ended = true;
                    Ok(None)
                }
                Err(error) => {
                    self.complete(BodyEnd::Truncated);
                    Err(error)
                }
            }
        })
    }

    fn finish(&mut self) -> Finishing<'_> {
        Box::pin(async move {
            self.body.finish().await;
            if self.ended {
                self.complete(BodyEnd::Complete);
            }
        })
    }

    fn truncated(&mut self) -> Finishing<'_> {
        Box::pin(async move {
            self.body.truncated().await;
            self.complete(BodyEnd::Truncated);
        })
    }

    fn abort(&mut self) -> Finishing<'_> {
        Box::pin(async move {
            self.body.abort().await;
        })
    }

    fn protocol(&self) -> Option<&'static str> {
        self.body.protocol()
    }

    fn observation_time(&self) -> ObservationTime {
        self.body.observation_time()
    }
}

impl Drop for TappedBody {
    fn drop(&mut self) {
        self.complete(BodyEnd::Dropped);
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
            ended: false,
            pending: Some(Pending {
                capture: capture.clone(),
                request,
                head,
                decoded: false,
            }),
        }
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

    struct SampleObs<'a> {
        url: &'a str,
        resource_type: &'a str,
        status: u16,
        headers: &'a [(String, String)],
        is_main_doc: bool,
        from_net: bool,
        body: Option<&'a [u8]>,
    }

    fn feed_sample_observations(capture: &WarcCapture) {
        use goodfetch_protocol::page::PageId;

        let page_id = PageId("page-1".to_owned());
        let doc_headers = [
            ("content-type".to_owned(), "text/html".to_owned()),
            ("content-encoding".to_owned(), "gzip".to_owned()),
            ("content-length".to_owned(), "999".to_owned()),
        ];
        let img_headers = [("content-type".to_owned(), "image/gif".to_owned())];
        let font_headers = [("content-type".to_owned(), "font/woff2".to_owned())];
        let redir_headers = [("location".to_owned(), "https://example.test/doc".to_owned())];

        let observations = [
            SampleObs {
                url: "https://example.test/old",
                resource_type: "document",
                status: 302,
                headers: &redir_headers,
                is_main_doc: true,
                from_net: true,
                body: Some(b""),
            },
            SampleObs {
                url: "https://example.test/doc",
                resource_type: "document",
                status: 200,
                headers: &doc_headers,
                is_main_doc: true,
                from_net: true,
                body: Some(b"<html>hi</html>"),
            },
            SampleObs {
                url: "https://example.test/logo.gif",
                resource_type: "image",
                status: 200,
                headers: &img_headers,
                is_main_doc: false,
                from_net: true,
                body: Some(b"GIF89a"),
            },
            SampleObs {
                url: "https://example.test/font.woff2",
                resource_type: "font",
                status: 200,
                headers: &font_headers,
                is_main_doc: false,
                from_net: true,
                body: Some(b"wOF2"),
            },
            SampleObs {
                url: "data:image/gif;base64,R0lGODlh",
                resource_type: "image",
                status: 200,
                headers: &img_headers,
                is_main_doc: false,
                from_net: false,
                body: Some(b"GIF"),
            },
            SampleObs {
                url: "https://example.test/cached.gif",
                resource_type: "image",
                status: 200,
                headers: &img_headers,
                is_main_doc: false,
                from_net: false,
                body: None,
            },
        ];

        for obs in observations {
            capture.on_response(
                &ObservedResponse {
                    page_id: &page_id,
                    request_id: "r1",
                    url: obs.url,
                    method: "GET",
                    request_headers: &[],
                    request_body: None,
                    resource_type: obs.resource_type,
                    is_main_frame_document: obs.is_main_doc,
                    from_the_network: obs.from_net,
                    body_length: obs.body.map_or(0, <[u8]>::len),
                    status: obs.status,
                    status_text: "OK",
                    headers: obs.headers,
                    from_service_worker: false,
                },
                obs.body,
            );
        }
    }

    #[test]
    fn browser_observer_records_subresources_strips_decoded_codings_and_filters_documents() {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let masks = Masks::new();

        let all = WarcCapture::new(
            WarcContent::All,
            masks.for_run(Redaction::On),
            Clock::system(),
            owner.state_owner(),
        );
        assert_eq!(all.kept().urls.len(), 1);
        assert!(all.kept_documents().is_empty());
        feed_sample_observations(&all);

        let all_recorded = all.take();
        let all_urls: Vec<&str> = all_recorded.iter().map(|e| e.url.as_str()).collect();
        assert_eq!(
            all_urls,
            vec![
                "https://example.test/old",
                "https://example.test/doc",
                "https://example.test/logo.gif",
                "https://example.test/font.woff2",
            ]
        );
        assert!(!all_recorded[1].response_headers.iter().any(|(k, _)| {
            k.eq_ignore_ascii_case("content-encoding") || k.eq_ignore_ascii_case("content-length")
        }));

        let docs_only = WarcCapture::new(
            WarcContent::Documents,
            masks.for_run(Redaction::On),
            Clock::system(),
            owner.state_owner(),
        );
        assert!(docs_only.kept().urls.is_empty());
        assert_eq!(docs_only.kept_documents().len(), 1);
        feed_sample_observations(&docs_only);

        let doc_urls: Vec<String> = docs_only.take().into_iter().map(|e| e.url).collect();
        assert_eq!(
            doc_urls,
            vec!["https://example.test/old", "https://example.test/doc"]
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives a single in-memory Transport poll on the test runtime"
    )]
    #[tokio::test]
    async fn warc_tap_strips_content_encoding_and_length_when_sent_is_decoded() {
        struct OneChunkBody {
            chunk: Option<Bytes>,
            failure: Option<crate::driver::TransportFailure>,
        }

        impl Body for OneChunkBody {
            fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
                Box::pin(async {
                    if let Some(chunk) = self.chunk.take() {
                        return Ok(Some(chunk));
                    }
                    self.failure.take().map_or(Ok(None), Err)
                })
            }
        }

        struct FakeTransport {
            decoded: bool,
            failure: Option<crate::driver::TransportFailure>,
        }

        impl Transport for FakeTransport {
            fn tier(&self) -> goodfetch_protocol::foxhound::fetch::FetchTier {
                goodfetch_protocol::foxhound::fetch::FetchTier::BrowserFetch
            }

            fn proxy(&self) -> Option<Url> {
                None
            }

            fn presents(&self, _url: &Url) -> crate::headers::Headers {
                crate::headers::Headers::new()
            }

            fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
                let decoded = self.decoded;
                let failure = self.failure.clone();
                Box::pin(async move {
                    let headers: crate::headers::Headers = vec![
                        ("content-type".to_owned(), "text/html".to_owned()),
                        ("content-encoding".to_owned(), "gzip".to_owned()),
                        ("content-length".to_owned(), "99".to_owned()),
                    ]
                    .into_iter()
                    .collect();
                    Ok(Sent {
                        status: 200,
                        headers,
                        body: Box::new(OneChunkBody {
                            chunk: Some(Bytes::from_static(b"<html>decoded</html>")),
                            failure,
                        }),
                        reused: false,
                        decoded,
                        certificate_exception: None,
                        custom_tls: false,
                        origin: None,
                        forwarded: false,
                    })
                })
            }
        }

        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let masks = Masks::new();
        let capture = WarcCapture::new(
            WarcContent::All,
            masks.for_run(Redaction::On),
            Clock::system(),
            owner.state_owner(),
        );
        let tapped = wrap(
            capture.clone(),
            Arc::new(FakeTransport {
                decoded: true,
                failure: None,
            }),
        );
        let hop = Hop::get(Url::parse("https://example.test/decoded").unwrap());
        let mut sent = tapped.send(&hop, Reuse::Allowed).await.unwrap();
        while sent.body.chunk().await.unwrap().is_some() {}
        sent.body.finish().await;

        let recorded = capture.take();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].response_body.as_slice(),
            b"<html>decoded</html>"
        );
        assert!(
            recorded[0]
                .response_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        );
        assert!(!recorded[0].response_headers.iter().any(|(k, _)| {
            k.eq_ignore_ascii_case("content-encoding") || k.eq_ignore_ascii_case("content-length")
        }));

        let raw = wrap(
            capture.clone(),
            Arc::new(FakeTransport {
                decoded: false,
                failure: None,
            }),
        );
        let mut wire = raw.send(&hop, Reuse::Allowed).await.unwrap();
        while wire.body.chunk().await.unwrap().is_some() {}
        wire.body.finish().await;
        drop(wire);

        let mut head = hop.clone();
        head.method = http::Method::HEAD;
        let mut cut = tapped.send(&head, Reuse::Allowed).await.unwrap();
        cut.body.truncated().await;
        drop(cut);

        let failing = wrap(
            capture.clone(),
            Arc::new(FakeTransport {
                decoded: true,
                failure: Some(crate::driver::TransportFailure::Other),
            }),
        );
        let mut failed = failing.send(&hop, Reuse::Allowed).await.unwrap();
        let partial = failed.body.chunk().await.unwrap().unwrap();
        assert_eq!(
            failed.body.chunk().await,
            Err(crate::driver::TransportFailure::Other)
        );
        drop(failed);

        let recorded = capture.take();
        assert_eq!(recorded.len(), 3);
        assert!(!recorded[0].truncated);
        assert!(recorded[1].truncated);
        assert!(recorded[2].truncated);
        assert_eq!(recorded[2].response_body.as_slice(), partial.as_ref());
        for exchange in recorded {
            assert!(exchange.response_headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("content-encoding") && value == "gzip"
            }));
        }
    }

    #[test]
    fn browser_observer_strips_content_encoding_on_302_redirect_but_keeps_on_head_204_304() {
        use goodfetch_protocol::page::PageId;

        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let masks = Masks::new();
        let capture = WarcCapture::new(
            WarcContent::All,
            masks.for_run(Redaction::On),
            Clock::system(),
            owner.state_owner(),
        );
        let page_id = PageId("page-1".to_owned());
        let encoded_headers = [
            (
                "location".to_owned(),
                "https://example.test/next".to_owned(),
            ),
            ("content-encoding".to_owned(), "gzip".to_owned()),
            ("content-length".to_owned(), "42".to_owned()),
        ];

        for (method, status, body) in [
            ("GET", 302_u16, Some(b"".as_slice())),
            ("HEAD", 200_u16, None),
            ("GET", 204_u16, None),
            ("GET", 304_u16, None),
        ] {
            capture.on_response(
                &ObservedResponse {
                    page_id: &page_id,
                    request_id: "r1",
                    url: "https://example.test/hop",
                    method,
                    request_headers: &[],
                    request_body: None,
                    resource_type: "document",
                    is_main_frame_document: true,
                    from_the_network: true,
                    body_length: 0,
                    status,
                    status_text: "OK",
                    headers: &encoded_headers,
                    from_service_worker: false,
                },
                body,
            );
        }

        let recorded = capture.take();
        assert_eq!(recorded.len(), 4);
        let has_encoding = |exchange: &SanitizedExchange| {
            exchange
                .response_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
        };
        assert!(
            !has_encoding(&recorded[0]),
            "302 redirect with empty body must strip content-encoding"
        );
        assert!(
            has_encoding(&recorded[1]),
            "HEAD must retain metadata headers"
        );
        assert!(
            has_encoding(&recorded[2]),
            "204 must retain metadata headers"
        );
        assert!(
            has_encoding(&recorded[3]),
            "304 must retain metadata headers"
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives a single in-memory Transport poll on the test runtime"
    )]
    #[tokio::test]
    async fn tapped_body_records_incomplete_gzip_as_truncated_and_forwards_body_hooks() {
        use std::sync::atomic::Ordering;

        use goodfetch_engine::deadline::Deadline;
        use goodfetch_engine::response_limits::Limits;
        use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};

        use crate::driver::{FetchBounds, fetch};
        use crate::sync::AtomicBool;

        /// Gzip header followed by a non-final uncompressed deflate block
        /// declaring 5 bytes but ending after 2 bytes (no CRC32/ISIZE trailer).
        const CUT_GZIP: &[u8] = &[
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00, 0x05, 0x00, 0xfa,
            0xff, b'h', b'e',
        ];

        struct HookBody {
            chunk: Option<Bytes>,
            finished: Arc<AtomicBool>,
            truncated: Arc<AtomicBool>,
            aborted: Arc<AtomicBool>,
        }

        impl Body for HookBody {
            fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
                let next = self.chunk.take();
                Box::pin(async move { Ok(next) })
            }

            fn finish(&mut self) -> crate::driver::Finishing<'_> {
                let flag = Arc::clone(&self.finished);
                Box::pin(async move {
                    flag.store(true, Ordering::SeqCst);
                })
            }

            fn truncated(&mut self) -> crate::driver::Finishing<'_> {
                let flag = Arc::clone(&self.truncated);
                Box::pin(async move {
                    flag.store(true, Ordering::SeqCst);
                })
            }

            fn abort(&mut self) -> crate::driver::Finishing<'_> {
                let flag = Arc::clone(&self.aborted);
                Box::pin(async move {
                    flag.store(true, Ordering::SeqCst);
                })
            }
        }

        struct CutGzipTransport {
            finished: Arc<AtomicBool>,
            truncated: Arc<AtomicBool>,
            aborted: Arc<AtomicBool>,
        }

        impl Transport for CutGzipTransport {
            fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
                let finished = Arc::clone(&self.finished);
                let truncated = Arc::clone(&self.truncated);
                let aborted = Arc::clone(&self.aborted);
                Box::pin(async move {
                    let headers: crate::headers::Headers = vec![
                        ("content-type".to_owned(), "text/html".to_owned()),
                        ("content-encoding".to_owned(), "gzip".to_owned()),
                    ]
                    .into_iter()
                    .collect();
                    Ok(Sent {
                        status: 200,
                        headers,
                        body: Box::new(HookBody {
                            chunk: Some(Bytes::from_static(CUT_GZIP)),
                            finished,
                            truncated,
                            aborted,
                        }),
                        reused: false,
                        decoded: false,
                        certificate_exception: None,
                        custom_tls: false,
                        origin: None,
                        forwarded: false,
                    })
                })
            }
        }

        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let masks = Masks::new();
        let clock = Clock::system();
        let capture = WarcCapture::new(
            WarcContent::All,
            masks.for_run(Redaction::On),
            clock,
            owner.state_owner(),
        );
        let finished = Arc::new(AtomicBool::new(false));
        let truncated = Arc::new(AtomicBool::new(false));
        let aborted = Arc::new(AtomicBool::new(false));
        let tapped = wrap(
            capture.clone(),
            Arc::new(CutGzipTransport {
                finished: Arc::clone(&finished),
                truncated: Arc::clone(&truncated),
                aborted: Arc::clone(&aborted),
            }),
        );
        let bounds = FetchBounds {
            first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
            navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
            limits: Limits::default(),
        };
        let hop = Hop::get(Url::parse("https://example.test/cut-gzip").unwrap());
        let failure = fetch(tapped.as_ref(), &hop, &bounds, &clock)
            .await
            .unwrap_err();
        assert_eq!(failure.error().code(), "response_truncated");
        assert!(
            truncated.load(Ordering::SeqCst),
            "TappedBody must forward Body::truncated() to the inner body"
        );
        assert!(
            !finished.load(Ordering::SeqCst),
            "cut gzip must not invoke finish()"
        );
        let recorded = capture.take();
        assert_eq!(recorded.len(), 1);
        assert!(
            recorded[0].truncated,
            "incomplete gzip cut during decoding must be recorded with truncated=true"
        );
        assert_eq!(recorded[0].response_body.as_slice(), CUT_GZIP);

        // Also verify abort() forwarding directly through TappedBody.
        let mut sent = tapped.send(&hop, Reuse::Allowed).await.unwrap();
        sent.body.abort().await;
        assert!(
            aborted.load(Ordering::SeqCst),
            "TappedBody must forward Body::abort() to the inner body"
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives a single in-memory Transport poll with deterministic Clock::paused()"
    )]
    #[tokio::test]
    async fn tapped_body_delegates_observation_time_into_fetched() {
        use std::time::{Duration, UNIX_EPOCH};

        use goodfetch_engine::deadline::Deadline;
        use goodfetch_engine::response_limits::Limits;
        use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};

        use crate::driver::{FetchBounds, fetch};

        struct ObservedBody {
            chunk: Option<Bytes>,
            observation: ObservationTime,
        }

        impl Body for ObservedBody {
            fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
                let next = self.chunk.take();
                Box::pin(async move { Ok(next) })
            }

            fn observation_time(&self) -> ObservationTime {
                self.observation
            }
        }

        struct ObservedTransport(ObservationTime);

        impl Transport for ObservedTransport {
            fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
                let observation = self.0;
                Box::pin(async move {
                    Ok(Sent {
                        status: 200,
                        headers: vec![("content-type".to_owned(), "text/html".to_owned())]
                            .into_iter()
                            .collect(),
                        body: Box::new(ObservedBody {
                            chunk: Some(Bytes::from_static(b"<p>ok</p>")),
                            observation,
                        }),
                        reused: false,
                        decoded: true,
                        certificate_exception: None,
                        custom_tls: false,
                        origin: None,
                        forwarded: false,
                    })
                })
            }
        }

        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let masks = Masks::new();
        let live_now = UNIX_EPOCH + Duration::from_hours(500_000);
        let recorded_at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let clock = Clock::paused(live_now);
        let bounds = FetchBounds {
            first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
            navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
            limits: Limits::default(),
        };
        let hop = Hop::get(Url::parse("https://example.test/observed").unwrap());

        let check = async |observation: ObservationTime| {
            let capture = WarcCapture::new(
                WarcContent::All,
                masks.for_run(Redaction::On),
                clock,
                owner.state_owner(),
            );
            let tapped = wrap(capture, Arc::new(ObservedTransport(observation)));
            fetch(tapped.as_ref(), &hop, &bounds, &clock)
                .await
                .expect("tapped fetch succeeds")
                .observed_at
        };
        assert_eq!(
            check(ObservationTime::At(recorded_at)).await,
            Some(recorded_at),
            "TappedBody must preserve ObservationTime::At into Fetched.observed_at"
        );
        assert_eq!(
            check(ObservationTime::Unknown).await,
            None,
            "TappedBody must preserve ObservationTime::Unknown into Fetched.observed_at"
        );
        let live_observed = check(ObservationTime::Live)
            .await
            .expect("TappedBody must resolve ObservationTime::Live via clock");
        assert!(
            live_observed >= live_now && live_observed < live_now + Duration::from_secs(60),
            "TappedBody Live observation {live_observed:?} should be near {live_now:?}"
        );
    }
}
