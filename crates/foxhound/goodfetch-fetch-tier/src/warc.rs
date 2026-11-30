//! HTTP-tier WARC capture tap (ADRs 0105 and 0122; spec #582): wraps a
//! [`Transport`] for one attempt when `warc.enabled` is true, teeing each
//! response body as it is read and recording redacted, secret-masked
//! [`SanitizedExchange`] values into the attempt's buffer so the crawl writes
//! and commits them atomically with the attempt's outcome.
//!
//! When `warc.enabled` is false, no tap is installed and no work is done.

use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::mask::Mask;
use goodfetch_engine::response_cache::{CacheRequest, ResponseHead};
use goodfetch_engine::response_recording::SanitizedExchange;
use goodfetch_engine::sync::StateOwner;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::warc::WarcContent;
use url::Url;

use crate::driver::{Body, Hop, Reuse, Sending, Sent, Transport};
use crate::sync::Mutex;

/// Per-attempt WARC capture configuration and exchange buffer.
#[derive(Clone)]
pub struct WarcCapture {
    /// Whether to capture `all` exchanges (including robots.txt and
    /// `page.request`) or only `documents` (document + redirect hops).
    pub content: WarcContent,
    mask: Mask,
    clock: Clock,
    exchanges: Arc<Mutex<Vec<SanitizedExchange>>>,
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
}
