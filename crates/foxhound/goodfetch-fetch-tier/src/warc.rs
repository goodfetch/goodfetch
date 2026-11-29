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
    /// Creates an empty capture buffer for one attempt.
    #[must_use]
    pub fn new(content: WarcContent, mask: Mask, clock: Clock) -> Self {
        Self {
            content,
            mask,
            clock,
            exchanges: Arc::new(Mutex::new(Vec::new())),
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

    fn presents(&self, url: &Url) -> Vec<(String, String)> {
        self.transport.presents(url)
    }

    fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(async move {
            let request = CacheRequest::new(
                hop.method.as_str(),
                &hop.url,
                &hop.headers,
                hop.body.clone().unwrap_or_default(),
            );
            let sent = self.transport.send(hop, reuse).await?;
            let head = ResponseHead {
                status: sent.status,
                headers: sent.headers.clone(),
            };
            Ok(Sent {
                body: Box::new(TappedBody {
                    body: sent.body,
                    read: BytesMut::new(),
                    pending: Some(Pending {
                        capture: self.capture.clone(),
                        request,
                        head,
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
        // Redirect hops (301/302/303/307/308) or head-only responses may drop
        // their body without polling to EOF; still record the exchange.
        if let Some(pending) = self.pending.take() {
            let body = std::mem::take(&mut self.read).freeze();
            pending
                .capture
                .record(pending.request, pending.head, body, false);
        }
    }
}
