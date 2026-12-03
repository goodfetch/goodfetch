//! HTTP-tier WARC capture tap (ADRs 0105 and 0122; spec #582): wraps a
//! [`Transport`] for one attempt when `warc.enabled` is true, teeing each
//! response body as it is read and recording redacted, secret-masked
//! [`SanitizedExchange`] values into the attempt's buffer so the crawl writes
//! and commits them atomically with the attempt's outcome.
//!
//! When `warc.enabled` is false, no tap is installed and no work is done.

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
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::warc::WarcContent;
use url::Url;

use crate::driver::{Body, Hop, Reuse, Sending, Sent, Transport};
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
        let no_body_expected = response.method.eq_ignore_ascii_case("HEAD")
            || matches!(response.status, 204 | 304)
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
        // The browser gives the body decoded: strip Content-Encoding and
        // Content-Length so replay never tries to re-decode uncompressed bytes.
        let headers = if !truncated && !no_body_expected {
            response
                .headers
                .iter()
                .filter(|(name, _)| {
                    !name.eq_ignore_ascii_case("content-encoding")
                        && !name.eq_ignore_ascii_case("content-length")
                })
                .cloned()
                .collect()
        } else {
            response.headers.to_vec()
        };
        let head = ResponseHead {
            status: response.status,
            headers,
        };
        self.record(request, head, body_bytes, truncated);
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
                        pending
                            .capture
                            .record(pending.request, pending.head, body, false);
                    }
                    Ok(None)
                }
                Err(error) => {
                    if let Some(pending) = self.pending.take() {
                        let body = std::mem::take(&mut self.read).freeze();
                        pending
                            .capture
                            .record(pending.request, pending.head, body, true);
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
            let body = std::mem::take(&mut self.read).freeze();
            pending
                .capture
                .record_on_drop(pending.request, pending.head, body, !no_body_expected);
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
}
