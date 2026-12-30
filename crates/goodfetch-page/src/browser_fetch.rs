//! The browser-fetch tier (ADRs 0020, 0118, 0119 and 0121): one request sent
//! from inside a Session's browser, so its identity, its TLS and HTTP/2
//! fingerprint and its cookies among it, is the Session's own. It is sent
//! as the document load of a page the engine opened for it in the
//! Session's browser context, whose scripts never run, which no service
//! worker controls (`Network.setBypassServiceWorker`), and whose every other
//! request is failed, so no page script reads the request or its response
//! and no service worker answers it. The page is hidden, shown nowhere in
//! the browser, so Chromium never asks the site for the `/favicon.ico` of the
//! text document it loads, a request its own that would leave once the
//! page's interception stopped (ticket #1608). The load passes steps 3 to 8 of the
//! page's interception at each hop (its [`EngineRequests`]), the caller's method,
//! headers and body set over the browser's own on its first, and the values of
//! its Secret placeholders at each hop on their bound domains, a hop outside
//! them failed unsent (ADR 0092).
//!
//! Its response is paused once it arrives: a 3xx is counted against the
//! request's count of redirects; any other is sent on to the page as plain
//! text with `X-Content-Type-Options: nosniff` without draining its `Fetch`
//! body pipe first, so committable documents load without HTML parsing while
//! the browser reports how its body ended without racing
//! `Fetch.continueResponse` against Chromium's Mojo `DataPipe` close on
//! network or decoding failures (#4467).
//! Once `Network.loadingFinished` confirms the load ended whole, the raw
//! decoded bytes are read from the network service via
//! `Network.configureDurableMessages` + `Network.getResponseBody`, bypassing
//! Blink's `TextResourceDecoder`. A body is cut too, whatever its framing or
//! content coding, when the browser lost that failure and finished the load
//! with no bytes counted, as the network never finishes a whole one so (ADR
//! 0118's notes on fix-queue NEW-2 and #1732). The Set-Cookie headers it
//! carries are the browser's to keep, in the Session's context.
//!
//! The body is judged by the Run's limits on what the engine reads (SC-05):
//! one whose `Content-Length` is past `network.max_body_size`, with no
//! content coding, is refused before it is read; any other once it is,
//! by its decoded bytes against the size, and against the bytes it took on
//! the wire under `network.max_decompression_ratio`. Each refusal is
//! `response_limit_exceeded`. A body read whole is one message of the
//! browser's: one past what the connection reads in a message is refused
//! as past the size, and the connection goes on. A caller that needs no
//! word of how the body ended, the robots.txt read, reads it from the
//! browser's stream instead ([`BodyRead::Streamed`]), judged as it arrives
//! and stopped at the first limit, so neither the browser nor the engine
//! holds more: the pinned Chromium reports no network or decoding failure
//! of a body whose stream was taken (ADR 0067's #644 note).
//!
//! Size: one browser-backed document load (`Load`) driving redirect hops,
//! body reading, cache/recording capture and browser failure translation
//! over the same CDP interception state.

use goodfetch_sync::{AtomicBool, Ordering};
use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use goodfetch_counted_work::Row;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::net_error::NetError;
use goodfetch_engine::response_cache::{CacheRequest, Caching, ResponseHead};
use goodfetch_engine::response_limits::{BodyFailure, Decoding, Limits};
use goodfetch_engine::{CallError, named};
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::page::route::AbortReason;
use goodfetch_protocol::page::{
    PageResponse, RedirectLimit, TOO_MANY_REDIRECTS, TooManyRedirectsDetails,
};

use crate::cdp::driver::PageDriver;
use crate::cdp::driver::cdp_response::{
    bodiless, coded, cut_after_sent_on, cut_though_finished, declared_length, encoded_bytes,
    headers_of_list, redirects, short_of_declared,
};
use crate::cdp::{
    AuthAnswer, AuthChallenge, CdpPage, ContinueRequest, Header, HopEvent, HopEvents, NetworkId,
    NotTaken, PausedId, PausedRequest, ResponseBody, durable_body_cap,
};
use crate::errors::{Call, gate_refused, network_error};
use crate::interception::hop_steps::{
    self, HopAdmissionError, HopSecretFillError, HopSecrets, RecordingLookup,
};
use crate::interception::{EngineRequest, EngineRequests, Overrides, authentication};
use crate::page_value::{FetchObservation, Navigation, NavigationKind, Permit};
use crate::paused_body::{declared_within_limits, streamed};
use crate::placeholders::Placeholders;
use crate::proxy::ProxyPermit;

/// Next step after a 3xx redirect during recording replay.
enum ReplayStep {
    Redirect(url::Url),
    Stop(Fetched),
}

/// The headers the page's copy of the response loses so Blink commits a
/// committable document (such as HTML) inline as plain text without HTML
/// parsing or subresource fetches.
const SHOWN_AS_TEXT: [&str; 3] = [
    "content-type",
    "content-disposition",
    "x-content-type-options",
];

/// Builds the response headers handed to Blink on `Fetch.continueResponse` so
/// committable documents (such as HTML) finish inline as plain text without
/// HTML parsing or subresource fetches; raw decoded bytes are read from the
/// network service via `Network.configureDurableMessages` +
/// `Network.getResponseBody`. Chromium computes `mime_type` before
/// `Fetch.requestPaused`, so non-committable responses (e.g.
/// `application/octet-stream`, `text/csv`, `Content-Disposition: attachment`,
/// or NUL-containing `text/plain`) may still abort with `net::ERR_ABORTED`.
fn inline_text_headers(paused: &PausedRequest) -> Vec<Header> {
    let mut headers = paused.response_headers_without(&SHOWN_AS_TEXT);
    headers.push(Header {
        name: "Content-Type".to_owned(),
        value: "text/plain".to_owned(),
    });
    headers.push(Header {
        name: "X-Content-Type-Options".to_owned(),
        value: "nosniff".to_owned(),
    });
    headers
}

/// Minimum wire framing of an empty HTTP/1.1 chunked body (`0\r\n\r\n`).
const CHUNKED_TERMINATOR_BYTES: u64 = 5;
/// Extra per-chunk wire framing (`XX\r\n` + `\r\n`) for a single tiny chunk.
const TINY_CHUNK_ENVELOPE_BYTES: u64 = 6;
/// RFC 1952 gzip fixed header (10 B) + trailer (8 B).
const GZIP_ENVELOPE_BYTES: u64 = 18;
/// RFC 1952 empty gzip stream (`gzip("")`: 10 B header + 2 B empty block + 8 B trailer).
const GZIP_EMPTY_BYTES: u64 = 20;
/// RFC 1950 zlib-wrapped empty deflate stream (2 B header + 2 B block + 4 B adler32).
const DEFLATE_EMPTY_BYTES: u64 = 8;
/// Raw RFC 1951 empty deflate block.
const DEFLATE_MIN_ENVELOPE_BYTES: u64 = 2;
/// RFC 7932 empty Brotli stream (1-2 B).
const BROTLI_EMPTY_BYTES: u64 = 2;
/// RFC 8878 empty Zstandard frame (magic + header + empty last block).
const ZSTD_EMPTY_BYTES: u64 = 9;
/// Theoretical RFC 1951 deflate expansion ceiling (258 B per 2-bit match = 1032 B/B).
const DEFLATE_MAX_EXPANSION_RATIO: u64 = 1032;

/// Non-identity content-coding tokens listed in `headers`, in order.
fn coding_tokens(headers: &BTreeMap<String, String>) -> Vec<&str> {
    headers
        .get("content-encoding")
        .map(|coding| {
            coding
                .split(['\n', ','])
                .map(str::trim)
                .filter(|token| !token.is_empty() && !token.eq_ignore_ascii_case("identity"))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `headers` declare HTTP/1.1 chunked transfer framing.
fn is_chunked(headers: &BTreeMap<String, String>) -> bool {
    headers.get("transfer-encoding").is_some_and(|value| {
        value
            .split(['\n', ','])
            .map(str::trim)
            .any(|token| token.eq_ignore_ascii_case("chunked"))
    })
}

/// Pure wire body bytes from `Network.loadingFinished.encodedDataLength`,
/// excluding wire response headers (`header_encoded`) and (for chunked framing)
/// the 5-byte `0\r\n\r\n` terminator.
fn body_wire_bytes(
    headers: &BTreeMap<String, String>,
    encoded: f64,
    header_encoded: u64,
) -> Option<u64> {
    let total = encoded_bytes(encoded)?;
    let body = total.saturating_sub(header_encoded);
    Some(if is_chunked(headers) {
        body.saturating_sub(CHUNKED_TERMINATOR_BYTES)
    } else {
        body
    })
}

/// Whether `wire_body` is small enough to represent a genuinely empty coded
/// stream (0 decoded bytes) for the response's `Content-Encoding`.
fn is_empty_coded_wire(
    headers: &BTreeMap<String, String>,
    declared: Option<u64>,
    wire_body: Option<u64>,
) -> bool {
    let Some(bytes) = wire_body else {
        return false;
    };
    if bytes == 0 {
        return true;
    }
    let chunk_overhead = if declared.is_none() && is_chunked(headers) {
        TINY_CHUNK_ENVELOPE_BYTES
    } else {
        0
    };
    let tokens = coding_tokens(headers);
    let max_empty = match tokens.as_slice() {
        [only] if only.eq_ignore_ascii_case("gzip") || only.eq_ignore_ascii_case("x-gzip") => {
            GZIP_EMPTY_BYTES
        }
        [only] if only.eq_ignore_ascii_case("deflate") => DEFLATE_EMPTY_BYTES,
        [only] if only.eq_ignore_ascii_case("br") => BROTLI_EMPTY_BYTES,
        [only] if only.eq_ignore_ascii_case("zstd") => ZSTD_EMPTY_BYTES,
        _ => return false,
    };
    bytes <= max_empty.saturating_add(chunk_overhead)
}

/// Whether a coded response with `wire_body` compressed bytes on the wire (or
/// `None` when unknown, e.g. chunked `LoadingFailed`) could mathematically
/// decompress past `limit`, explaining eviction from Chromium's durable buffer.
fn coded_could_exceed(
    headers: &BTreeMap<String, String>,
    declared: Option<u64>,
    wire_body: Option<u64>,
    limit: u64,
) -> bool {
    let tokens = coding_tokens(headers);
    if tokens.is_empty() || is_empty_coded_wire(headers, declared, wire_body) {
        return false;
    }
    let Some(bytes) = wire_body else {
        return true;
    };
    match tokens.as_slice() {
        [only] if only.eq_ignore_ascii_case("gzip") || only.eq_ignore_ascii_case("x-gzip") => {
            bytes
                .saturating_sub(GZIP_ENVELOPE_BYTES)
                .saturating_mul(DEFLATE_MAX_EXPANSION_RATIO)
                > limit
        }
        [only] if only.eq_ignore_ascii_case("deflate") => {
            bytes
                .saturating_sub(DEFLATE_MIN_ENVELOPE_BYTES)
                .saturating_mul(DEFLATE_MAX_EXPANSION_RATIO)
                > limit
        }
        // Brotli, Zstd (RLE blocks), stacked encodings, or unknown codings can
        // expand far past deflate's 1032:1 ceiling.
        _ => true,
    }
}

/// Byte counts observed for a finished hop before calling
/// `Network.getResponseBody`.
#[derive(Clone, Copy, Debug)]
struct FinishedBytes {
    /// Decoded bytes observed via `Network.dataReceived`.
    received_decoded: u64,
    /// Total wire bytes (headers + body) reported on `Network.loadingFinished`.
    encoded: f64,
    /// Wire response header bytes for the hop
    /// (`Network.responseReceivedExtraInfo.headersText` when present, else
    /// `Network.responseReceived`).
    header_encoded: u64,
}

/// Reads the completed body of `network_id` from Chromium's network service
/// durable buffer after `Network.loadingFinished`.
async fn read_finished_body(
    page: &CdpPage,
    network_id: &str,
    method: Option<&str>,
    response: &PageResponse,
    limits: &Limits,
    bytes: FinishedBytes,
) -> Result<Vec<u8>, CallError> {
    if bodiless(method, response.status) {
        return Ok(Vec::new());
    }
    classify_finished_response_body(
        page.response_body(network_id, None).await,
        response,
        limits,
        bytes,
    )
}

/// Maps a [`ResponseBody`] read after `Network.loadingFinished` into decoded
/// bytes or the appropriate error without conflating protocol/Base64 failures
/// with `response_limit_exceeded`.
fn classify_finished_response_body(
    read: ResponseBody,
    response: &PageResponse,
    limits: &Limits,
    bytes: FinishedBytes,
) -> Result<Vec<u8>, CallError> {
    match read {
        ResponseBody::Bytes(body) => Ok(body),
        ResponseBody::NotFound => classify_missing_finished_body(response, limits, bytes),
        ResponseBody::PastAMessage => Err(limits.past_the_size(&response.url).error()),
        ResponseBody::Failed => Err(network_error(
            &response.url,
            "the browser could not read the finished response body",
        )),
    }
}

/// Classifies `Network.getResponseBody` returning [`ResponseBody::NotFound`]
/// after `Network.loadingFinished` for a response that is neither bodiless nor
/// cut.
///
/// Chromium 156 does not emit `Network.dataReceived` on hidden document loads
/// (`received_decoded == 0`) and returns `-32000 No resource with given
/// identifier found` both for genuinely empty bodies and for bodies evicted
/// from the bounded durable buffer (`Network.configureDurableMessages`).
fn classify_missing_finished_body(
    response: &PageResponse,
    limits: &Limits,
    bytes: FinishedBytes,
) -> Result<Vec<u8>, CallError> {
    let FinishedBytes {
        received_decoded,
        encoded,
        header_encoded,
    } = bytes;
    let declared = declared_length(&response.headers);
    let body_wire = body_wire_bytes(&response.headers, encoded, header_encoded);
    let wire_body = declared.or(body_wire);
    if received_decoded == 0
        && (declared == Some(0)
            || (declared.is_none() && body_wire == Some(0))
            || (coded(&response.headers)
                && is_empty_coded_wire(&response.headers, declared, wire_body)))
    {
        return Ok(Vec::new());
    }
    let durable_cap = u64::try_from(durable_body_cap(limits.max_body_size)).unwrap_or(u64::MAX);
    let limit = limits.max_body_size.min(durable_cap);
    let exceeded = |bytes: u64| bytes > limit;
    if exceeded(received_decoded)
        || declared.is_some_and(exceeded)
        || body_wire.is_some_and(exceeded)
        || coded_could_exceed(&response.headers, declared, wire_body, limit)
    {
        return Err(limits.past_the_size(&response.url).error());
    }
    if !coded(&response.headers) && received_decoded == 0 && declared.is_none() {
        return Ok(Vec::new());
    }
    tracing::warn!(
        url.origin = goodfetch_engine::log::origin(&response.url),
        status = response.status,
        received_decoded,
        encoded,
        header_encoded,
        "Network.getResponseBody returned no body after LoadingFinished"
    );
    Err(network_error(
        &response.url,
        "the browser held no body for the finished response",
    ))
}

/// Best-effort read of any partial decoded body Chromium buffered for a cut
/// response (`network_id`), falling back to `received_decoded` when no body is
/// available (#4467).
///
/// Raises `response_limit_exceeded` when the buffered body, declared size, or
/// evicted coded body on a browser-aborted navigation (`aborted == true`, e.g.
/// Chromium aborting a NUL-containing `text/plain` response whose decoded body
/// exceeded `durable_body_cap(network.max_body_size)`) proves the body passed
/// the Run's size limit rather than a network truncation.
async fn read_cut_body(
    page: &CdpPage,
    network_id: &str,
    response: &PageResponse,
    limits: &Limits,
    received_decoded: u64,
    aborted: bool,
) -> Result<(Vec<u8>, u64), CallError> {
    classify_cut_response_body(
        page.response_body(network_id, None).await,
        response,
        limits,
        received_decoded,
        aborted,
    )
}

/// Maps a [`ResponseBody`] read for a cut or browser-aborted response without
/// misclassifying non-eviction CDP/Base64 failures as `response_limit_exceeded`.
fn classify_cut_response_body(
    read: ResponseBody,
    response: &PageResponse,
    limits: &Limits,
    received_decoded: u64,
    aborted: bool,
) -> Result<(Vec<u8>, u64), CallError> {
    match read {
        ResponseBody::Bytes(bytes) => {
            let received = u64::try_from(bytes.len())
                .unwrap_or(u64::MAX)
                .max(received_decoded);
            if received > limits.max_body_size {
                return Err(limits.past_the_size(&response.url).error());
            }
            Ok((bytes, received))
        }
        ResponseBody::NotFound => {
            classify_missing_cut_body(response, limits, received_decoded, aborted)
                .map(|received| (Vec::new(), received))
        }
        ResponseBody::PastAMessage => Err(limits.past_the_size(&response.url).error()),
        ResponseBody::Failed => {
            if received_decoded > limits.max_body_size {
                return Err(limits.past_the_size(&response.url).error());
            }
            Ok((Vec::new(), received_decoded))
        }
    }
}

/// Classifies `Network.getResponseBody` returning [`ResponseBody::NotFound`]
/// for a cut or browser-aborted response.
fn classify_missing_cut_body(
    response: &PageResponse,
    limits: &Limits,
    received_decoded: u64,
    aborted: bool,
) -> Result<u64, CallError> {
    let declared = declared_length(&response.headers);
    let durable_cap = u64::try_from(durable_body_cap(limits.max_body_size)).unwrap_or(u64::MAX);
    let limit = limits.max_body_size.min(durable_cap);
    let exceeded = |bytes: u64| bytes > limit;
    if exceeded(received_decoded)
        || (aborted
            && (declared.is_some_and(exceeded)
                || coded_could_exceed(&response.headers, declared, declared, limit)))
    {
        return Err(limits.past_the_size(&response.url).error());
    }
    Ok(received_decoded)
}

/// Whether `bytes`, the body of `response` to a request of `method`, are
/// fewer than the `Content-Length` it declared with no content coding: the
/// one cut the bytes alone show.
fn short_of_its_length(method: Option<&str>, response: &PageResponse, bytes: usize) -> bool {
    short_of_declared(method, response.status, &response.headers, bytes)
}

/// The body of `response`, which broke off after `received` decoded bytes.
fn cut_body_bytes(response: &PageResponse, received: u64) -> Body {
    let expected = declared_length(&response.headers);
    Body::Cut { received, expected }
}

/// The body of `response`, which broke off after `bytes`, decoded.
fn cut_body(response: &PageResponse, bytes: &[u8]) -> Body {
    cut_body_bytes(response, u64::try_from(bytes.len()).unwrap_or(u64::MAX))
}

/// `response`, whose body broke off after `bytes`, decoded, preserving
/// `observation` (ADR 0123).
fn cut_with_observation(
    response: PageResponse,
    bytes: &[u8],
    observation: FetchObservation,
) -> Fetched {
    let body = cut_body(&response, bytes);
    Fetched {
        response,
        body,
        observation,
    }
}

/// One request, as its caller gives it.
pub(crate) struct Request<'a> {
    pub(crate) url: &'a str,
    /// Its method; the browser's `GET` when none.
    pub(crate) method: Option<&'a str>,
    /// Headers over the browser's own, by name without regard to case.
    pub(crate) headers: Option<&'a BTreeMap<String, String>>,
    /// Its body, in Base64.
    pub(crate) post_data: Option<&'a str>,
    /// The most redirects it follows: 0 answers a 3xx itself.
    pub(crate) max_redirects: u32,
    /// The option that set that count, by its canonical name, which
    /// `too_many_redirects` names: its message in its Client's form, its
    /// details canonically (ADR 0099).
    pub(crate) option: &'a str,
    /// The Run's limits on the body.
    pub(crate) limits: Limits,
    /// How its body is read.
    pub(crate) read: BodyRead,
    /// The Secret placeholders its header values and JSON body hold, whose
    /// values step 7 adds at each hop (ADR 0092).
    pub(crate) placeholders: Option<&'a Placeholders>,
    /// Optional page response observer to notify of completed `page.request`
    /// hops (e.g. Foxhound WARC capture under `warc.content: all`).
    pub(crate) observer: Option<&'a crate::page_value::Observer>,
}

/// How a request's body is read, once its response arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BodyRead {
    /// Whole, in one message, then sent on to the page, so the browser
    /// still reports how the body ended: whole, cut, or a content coding
    /// that failed to decode (ADR 0118). The browser holds the whole body
    /// meanwhile, and one past what a message carries (about 192 MiB
    /// decoded) is refused as past `network.max_body_size`.
    Whole,
    /// In chunks of the browser's stream, judged by the limits as they
    /// arrive and stopped at the first passed, so neither the browser nor
    /// the engine holds more. The browser then reports nothing of how the
    /// body ended: only a body shorter than its `Content-Length`, with no
    /// content coding, is known cut.
    Streamed,
}

/// The response a request got, and its body.
pub(crate) struct Fetched {
    pub(crate) response: PageResponse,
    pub(crate) body: Body,
    pub(crate) observation: FetchObservation,
}

/// A response's body, as it arrived.
pub(crate) enum Body {
    /// Whole: its bytes after any content coding.
    Whole(Vec<u8>),
    /// Broken off after `received` bytes of the `expected` its
    /// `Content-Length` declared.
    Cut {
        received: u64,
        expected: Option<u64>,
    },
}

/// Outcome of [`open`]: either a complete response (from replay or a 3xx with
/// `max_redirects: 0`) or a response paused at the browser's response stage
/// whose body has not yet been read (issue 1632).
pub(crate) enum Opened {
    Ready {
        fetched: Fetched,
        forwarded: bool,
    },
    Paused {
        response: PageResponse,
        forwarded: bool,
        pending: Box<PendingBody>,
    },
}

/// A browser-fetch response paused at the CDP `Fetch` response stage, holding
/// its event stream and paused request until its caller either reads the body
/// whole or aborts it unread (issue 1632).
pub(crate) struct PendingBody {
    events: HopEvents,
    paused: PausedRequest,
    network: NetworkLoad,
    request_url: String,
    method: Option<String>,
    limits: Limits,
    caching: Option<Arc<Caching>>,
}

impl PendingBody {
    /// The paused request's ID, while the response is still paused unread.
    pub(crate) fn paused_id(&self) -> &PausedId {
        self.paused.id()
    }

    /// Continues the paused response without draining its `Fetch` body pipe
    /// first, waits for Chromium's network completion, and reads the raw
    /// decoded body via `Network.getResponseBody` on `LoadingFinished` (#4467).
    pub(crate) async fn read(
        mut self,
        driver: &PageDriver,
        document_continued: &mut bool,
    ) -> Result<Body, CallError> {
        let page = CdpPage::of(driver);
        self.network
            .continue_response(&page, &self.paused, document_continued)
            .await;
        self.wait_for_finish(driver, &page, document_continued)
            .await
    }

    /// Follows `self.events` until `LoadingFinished`, `LoadingFailed`, or
    /// target loss confirms how the body ended.
    async fn wait_for_finish(
        &mut self,
        driver: &PageDriver,
        page: &CdpPage,
        document_continued: &mut bool,
    ) -> Result<Body, CallError> {
        let lost = driver.lost();
        let mut lost = std::pin::pin!(lost);
        loop {
            tokio::select! {
                _ = &mut lost => {
                    *document_continued = false;
                    return Err(network_error(&self.request_url, "the browser closed the request's page"));
                }
                event = self.events.next() => {
                    let Some(event) = event else {
                        *document_continued = false;
                        return Err(network_error(&self.request_url, "the browser closed the request's page"));
                    };
                    if let Some(ended) = self.finish_event(driver, page, event).await {
                        return ended;
                    }
                }
            }
        }
    }

    /// Handles one post-continue event; answers `Some` once the body ended.
    async fn finish_event(
        &mut self,
        driver: &PageDriver,
        page: &CdpPage,
        event: HopEvent,
    ) -> Option<Result<Body, CallError>> {
        match event {
            HopEvent::Paused(other) => {
                driver.work().count(Row::HopPauses);
                if other.network_id() == self.network.id.as_ref()
                    && other.at_response()
                    && !other.responded()
                {
                    went(
                        page.continue_request(ContinueRequest {
                            id: other.id().clone(),
                            url: None,
                            method: None,
                            post_data: None,
                            headers: None,
                            intercept_response: false,
                        })
                        .await,
                    );
                } else {
                    went(page.fail(other.id(), AbortReason::BlockedByClient).await);
                }
                None
            }
            HopEvent::AuthRequired(challenge) => {
                went(
                    page.continue_with_auth(&challenge, AuthAnswer::Cancel)
                        .await,
                );
                None
            }
            event => BodyReader {
                network: &mut self.network,
                driver,
                page,
                request_url: &self.request_url,
                method: self.method.as_deref(),
                limits: &self.limits,
                caching: self.caching.as_ref(),
                observer: None,
            }
            .event(event)
            .await
            .map(|result| result.map(|fetched| fetched.body)),
        }
    }

    /// Fails the paused response unread on `driver`.
    pub(crate) async fn abort(mut self, driver: &PageDriver) {
        self.network.proxy_permit = None;
        went(
            CdpPage::of(driver)
                .fail(self.paused.id(), AbortReason::Aborted)
                .await,
        );
    }
}

/// Network state that must survive a handoff at the response head.
/// The navigation permit is released at the head. The proxy permit travels
/// with the body until it ends or is aborted unread.
#[derive(Default)]
struct NetworkLoad {
    /// The browser's ID of the load, once its first hop paused.
    id: Option<NetworkId>,
    /// The URL of each hop, the first included.
    chain: Vec<String>,
    /// Where the Session's egress relay's refusals stood as the load
    /// began, if it has a relay.
    relay_mark: Option<u64>,
    /// The response head, including while body processing is paused.
    answered: Option<PageResponse>,
    /// Whether the page was handed the response from the network, not
    /// from the cache: so until the browser says otherwise.
    from_the_network: bool,
    /// Wire header bytes for the active hop, preferring
    /// `Network.responseReceivedExtraInfo.headersText` over
    /// `Network.responseReceived.response.encodedDataLength`, subtracted from
    /// `Network.loadingFinished.encodedDataLength`.
    header_encoded: Option<u64>,
    /// Decoded bytes observed via `Network.dataReceived` for the active response.
    received_decoded: u64,
    /// The mandatory Permit of the Session's proxy for the hop under way,
    /// held until the hop's response ends, redirects, or fails.
    proxy_permit: Option<ProxyPermit>,
    /// The outgoing hop request being sent, kept for `mode: "record"` capture.
    recording_request: Option<CacheRequest>,
    /// Raw response header list of `answered`, for `mode: "record"` capture.
    recording_headers: Vec<(String, String)>,
}

impl NetworkLoad {
    fn ours(&self, network_id: &str) -> bool {
        self.id.as_ref().map(NetworkId::as_str) == Some(network_id)
    }

    /// Hand a whole response to Blink without draining the Fetch body pipe.
    async fn continue_response(
        &mut self,
        page: &CdpPage,
        paused: &PausedRequest,
        document_continued: &mut bool,
    ) {
        self.received_decoded = 0;
        let headers = inline_text_headers(paused);
        match page.continue_response_with(paused, headers).await {
            Ok(()) => *document_continued = true,
            Err(failure) => {
                tracing::debug!(%failure, "the response went before it was sent on");
            }
        }
    }
}

/// Reads a whole response on either side of the optional pause. Only an
/// eager page request borrows an observer from the caller.
struct BodyReader<'a> {
    network: &'a mut NetworkLoad,
    driver: &'a PageDriver,
    page: &'a CdpPage,
    request_url: &'a str,
    method: Option<&'a str>,
    limits: &'a Limits,
    caching: Option<&'a Arc<Caching>>,
    observer: Option<&'a crate::page_value::Observer>,
}

impl BodyReader<'_> {
    /// Header measurements can precede the response head. Body events
    /// belong only to an answered request on this network ID.
    async fn event(&mut self, event: HopEvent) -> Option<Result<Fetched, CallError>> {
        match event {
            HopEvent::ResponseHeaderBytes {
                network_id,
                header_encoded,
            } => {
                if self.network.ours(&network_id) {
                    self.network.header_encoded = Some(header_encoded);
                }
            }
            HopEvent::ResponseReceived {
                network_id,
                from_the_network,
                header_encoded,
            } => {
                if self.network.ours(&network_id) {
                    self.network.from_the_network = from_the_network;
                    self.network.header_encoded.get_or_insert(header_encoded);
                }
            }
            HopEvent::DataReceived {
                network_id,
                data_length,
            } => {
                if self.network.ours(&network_id)
                    && let Some(response) = self.network.answered.as_ref()
                {
                    let received = &mut self.network.received_decoded;
                    *received = received.saturating_add(data_length);
                    if *received > self.limits.max_body_size {
                        went(self.page.stop_loading().await);
                        return Some(Err(self.limits.past_the_size(&response.url).error()));
                    }
                }
            }
            HopEvent::LoadingFinished {
                network_id,
                encoded,
            } if self.network.ours(&network_id) => {
                let response = self.network.answered.take()?;
                return Some(self.finish(&network_id, response, Ok(encoded)).await);
            }
            HopEvent::LoadingFailed(failed) if self.network.ours(failed.network_id()) => {
                let response = self.network.answered.take()?;
                return Some(
                    self.finish(failed.network_id(), response, Err(failed.error()))
                        .await,
                );
            }
            HopEvent::Paused(_)
            | HopEvent::AuthRequired(_)
            | HopEvent::LoadingFinished { .. }
            | HopEvent::LoadingFailed(_) => {}
        }
        None
    }

    /// A bodiless response (204, 304, HEAD, 1xx) aborted by Chromium is
    /// complete. Other interruptions after the head can yield partial bytes.
    /// Record what arrived before applying the final decoded-size and ratio limits.
    async fn finish(
        &mut self,
        network_id: &str,
        response: PageResponse,
        outcome: Result<f64, NetError>,
    ) -> Result<Fetched, CallError> {
        self.network.proxy_permit = None;
        let headers = std::mem::take(&mut self.network.recording_headers);
        let body = match outcome {
            Ok(encoded)
                if !cut_though_finished(
                    self.method,
                    response.status,
                    self.network.from_the_network,
                    encoded,
                ) =>
            {
                let bytes = read_finished_body(
                    self.page,
                    network_id,
                    self.method,
                    &response,
                    self.limits,
                    FinishedBytes {
                        received_decoded: self.network.received_decoded,
                        encoded,
                        header_encoded: self.network.header_encoded.unwrap_or(0),
                    },
                )
                .await?;
                self.record_hop(response.status, headers, &bytes, false)
                    .await;
                within_limits(self.limits, &response, &bytes, encoded)?;
                Body::Whole(bytes)
            }
            Err(NetError::Aborted) if bodiless(self.method, response.status) => {
                self.record_hop(response.status, headers, &[], false).await;
                Body::Whole(Vec::new())
            }
            Err(error) if !cut_after_sent_on(&error) => {
                return Err(translate_network_failure(
                    self.driver,
                    &self.network.chain,
                    self.request_url,
                    self.network.relay_mark,
                    &error,
                ));
            }
            end => {
                let (partial, received) = read_cut_body(
                    self.page,
                    network_id,
                    &response,
                    self.limits,
                    self.network.received_decoded,
                    matches!(end, Err(NetError::Aborted)),
                )
                .await?;
                self.record_hop(response.status, headers, &partial, true)
                    .await;
                cut_body_bytes(&response, received)
            }
        };
        Ok(Fetched {
            response,
            body,
            observation: FetchObservation::Live,
        })
    }

    /// Capture a completed hop for recording or the page request observer.
    async fn record_hop(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        body: &[u8],
        truncated: bool,
    ) {
        let Some(request) = self.network.recording_request.take() else {
            return;
        };
        let _ = hop_steps::record_observed_hop(
            self.caching.map(Arc::as_ref),
            self.observer,
            request,
            ResponseHead { status, headers },
            body,
            truncated,
        )
        .await;
    }
}

/// Sends `request` as the document load of `driver`'s page up to the response
/// head, returning either an already-complete response (replay / 3xx with
/// `max_redirects: 0`) or a paused response whose body has not yet been read
/// (issue 1632).
pub(crate) async fn open(
    driver: &PageDriver,
    document_continued: &mut bool,
    isolated: &mut bool,
    sender: &EngineRequests,
    request: &Request<'_>,
) -> Result<Opened, CallError> {
    let page = CdpPage::of(driver);
    let mut events = page.hop_events();
    if !*isolated {
        page.isolate_opening(request.limits.max_body_size).await?;
        *isolated = true;
    }
    let outcome = Load::new(
        LoadTarget {
            driver,
            page: &page,
            document_continued,
            sent_any_hop: None,
        },
        sender,
        request,
        HeadStop::AtHead,
    )
    .follow(&mut events)
    .await?;
    match outcome {
        FollowOutcome::Ready(fetched) => {
            let forwarded = is_forwarded(driver, &fetched.response);
            Ok(Opened::Ready { fetched, forwarded })
        }
        FollowOutcome::PausedHead(head) => {
            let PausedHead {
                paused,
                response,
                mut network,
            } = *head;
            let forwarded = is_forwarded(driver, &response);
            network.answered = Some(response.clone());
            let pending = Box::new(PendingBody {
                events,
                paused,
                network,
                request_url: request.url.to_owned(),
                method: request.method.map(str::to_owned),
                limits: request.limits,
                caching: sender.caching().cloned(),
            });
            Ok(Opened::Paused {
                response,
                forwarded,
                pending,
            })
        }
    }
}

/// Whether `response` was forwarded by an HTTP/HTTPS proxy on `driver`.
fn is_forwarded(driver: &PageDriver, response: &PageResponse) -> bool {
    !response.from_service_worker
        && driver
            .proxy()
            .is_some_and(|proxy| proxy.forwarded(&response.url))
}

/// Sends `request` as the document load of `driver`'s page, a page of the
/// Session the engine opened for it, through `sender`, within the page's
/// `timeout.navigation`.
///
/// # Errors
///
/// `egress_refused` or `navigation_failed` for a hop the interception
/// stops; `too_many_redirects` past the request's count; the Session's
/// proxy's codes; `navigation_failed` with the browser's network error for
/// a request that got no response, or whose content coding failed to
/// decode; `deadline_exceeded` naming `timeout.navigation` for one with no
/// response by then; and the page's codes when the browser fails a command.
///
/// # Cancel safety
///
/// Dropping the future leaves the page's request, or its response, paused:
/// its caller closes the page, as the Session's engine page does when
/// dropped.
pub(crate) async fn send(
    driver: &PageDriver,
    document_continued: &mut bool,
    sender: &EngineRequests,
    request: &Request<'_>,
) -> Result<Fetched, CallError> {
    send_inner(
        driver,
        document_continued,
        sender,
        request,
        None,
        Some(driver.default_navigation_deadline()),
    )
    .await
}

/// As [`send`], setting `sent_any_hop` to `true` only once at least one
/// permitted hop has actually been continued onto the network, so callers can
/// settle Usage to `0` on pre-send refusals or cancellations even if dropped
/// mid-flight, and bounding the load by `deadline` (`None` matches
/// `timeout: null`) rather than resetting to a fresh Run-default
/// `timeout.navigation` (#4914).
pub(crate) async fn send_tracking(
    driver: &PageDriver,
    document_continued: &mut bool,
    sender: &EngineRequests,
    request: &Request<'_>,
    sent_any_hop: &AtomicBool,
    deadline: Option<&Deadline>,
) -> Result<Fetched, CallError> {
    send_inner(
        driver,
        document_continued,
        sender,
        request,
        Some(sent_any_hop),
        deadline,
    )
    .await
}

async fn send_inner(
    driver: &PageDriver,
    document_continued: &mut bool,
    sender: &EngineRequests,
    request: &Request<'_>,
    sent_any_hop: Option<&AtomicBool>,
    deadline: Option<&Deadline>,
) -> Result<Fetched, CallError> {
    let page = CdpPage::of(driver);
    let mut events = page.hop_events();
    // A wait for the navigation gate's permits counts against no timeout.
    let outcome = Box::pin(driver.within(deadline, WaitedFor::RESPONSE, async {
        page.isolate_opening(request.limits.max_body_size).await?;
        Load::new(
            LoadTarget {
                driver,
                page: &page,
                document_continued,
                sent_any_hop,
            },
            sender,
            request,
            HeadStop::Whole,
        )
        .follow(&mut events)
        .await
    }))
    .await??;
    match outcome {
        FollowOutcome::Ready(fetched) => Ok(fetched),
        FollowOutcome::PausedHead(_) => {
            unreachable!("invariant: send does not pause at response head")
        }
    }
}

/// State transferred from [`Load`] to [`PendingBody`] when paused at the
/// response head (issue 1632).
struct PausedHead {
    paused: PausedRequest,
    response: PageResponse,
    network: NetworkLoad,
}

/// What [`Load::follow`] yields when it ends.
enum FollowOutcome {
    Ready(Fetched),
    PausedHead(Box<PausedHead>),
}

/// Whether [`Load`] reads the response body whole or stops at the paused
/// response head for [`open`] (issue 1632).
#[derive(Clone, Copy, PartialEq, Eq)]
enum HeadStop {
    Whole,
    AtHead,
}

/// The document load that carries one request, as it goes.
struct Load<'a> {
    driver: &'a PageDriver,
    /// The primitives the load's page sends and follows.
    page: &'a CdpPage,
    /// Set once a document response is handed to Blink so `EnginePage`'s
    /// teardown stops subresources before `Target.closeTarget` (issue 1636).
    document_continued: &'a mut bool,
    sender: &'a EngineRequests,
    request: &'a Request<'a>,
    /// Whether to return once the response head arrives, before reading the
    /// body (`open`; issue 1632).
    head_stop: HeadStop,
    network: NetworkLoad,
    /// Whether the Session's proxy was asked for its credentials already.
    authenticated_proxy: bool,
    authenticated_server: bool,
    /// The permit the page's navigation gate gave the hop under way, held
    /// until its response arrives.
    permit: Option<Permit>,
    /// Monotonic send instant of the active hop for `NavigationGate::answered`
    /// (#1621).
    sent_at: Option<tokio::time::Instant>,
    /// Set once at least one admitted hop has been sent onto the network
    /// (#4914).
    sent_any_hop: Option<&'a AtomicBool>,
}

/// The page target state passed when constructing a [`Load`].
struct LoadTarget<'a> {
    driver: &'a PageDriver,
    page: &'a CdpPage,
    document_continued: &'a mut bool,
    sent_any_hop: Option<&'a AtomicBool>,
}

/// Mutable request fields updated in place when following a replay redirect.
struct ReplayRequest<'a> {
    method: &'a mut String,
    headers: &'a mut Vec<(String, String)>,
    body: &'a mut Vec<u8>,
}

impl<'a> Load<'a> {
    fn new(
        target: LoadTarget<'a>,
        sender: &'a EngineRequests,
        request: &'a Request<'a>,
        head_stop: HeadStop,
    ) -> Self {
        let LoadTarget {
            driver,
            page,
            document_continued,
            sent_any_hop,
        } = target;
        Self {
            driver,
            page,
            document_continued,
            sender,
            request,
            head_stop,
            network: NetworkLoad {
                from_the_network: true,
                relay_mark: driver.relay().map(crate::egress_relay::EgressRelay::mark),
                ..NetworkLoad::default()
            },
            authenticated_proxy: false,
            authenticated_server: false,
            permit: None,
            sent_at: None,
            sent_any_hop,
        }
    }

    /// Starts the load and follows it through `events` until its body ended
    /// (or its response head arrived for `HeadStop::AtHead`).
    async fn follow(mut self, events: &mut HopEvents) -> Result<FollowOutcome, CallError> {
        let page = self.page;
        let navigate = page.load_document(self.request.url);
        let mut navigate = std::pin::pin!(navigate);
        let mut navigating = true;
        // A page whose target went, as one its Session's close closed,
        // sends no event more: the load ends with it.
        let lost = self.driver.lost();
        let mut lost = std::pin::pin!(lost);
        loop {
            tokio::select! {
                _ = &mut lost => {
                    *self.document_continued = false;
                    return Err(network_error(self.request.url, "the browser closed the request's page"));
                }
                navigated = &mut navigate, if navigating => {
                    navigating = false;
                    match navigated {
                        // A load that never reached the network, such as
                        // one to a URL the browser refuses, pauses nothing;
                        // still consult the relay so a malformed head rejected
                        // before bytes reached Chromium surfaces
                        // `net::ERR_INVALID_HTTP_RESPONSE`.
                        Ok(Some(error)) if self.network.id.is_none() => {
                            return Err(translate_network_failure(
                                self.driver,
                                &self.network.chain,
                                self.request.url,
                                self.network.relay_mark,
                                &error,
                            ));
                        }
                        Ok(_) => {}
                        Err(failure) => return Err(network_error(self.request.url, &failure.to_string())),
                    }
                }
                event = events.next() => {
                    let Some(event) = event else {
                        *self.document_continued = false;
                        return Err(network_error(self.request.url, "the browser closed the request's page"));
                    };
                    if let Some(ended) = self.event(event).await {
                        return ended;
                    }
                }
            }
        }
    }

    /// Acts on one of the page's events; answers the outcome once the load
    /// ends there.
    async fn event(&mut self, event: HopEvent) -> Option<Result<FollowOutcome, CallError>> {
        match event {
            HopEvent::Paused(paused) => self.paused(paused).await,
            HopEvent::AuthRequired(challenge) => self.authenticate(challenge).await.map(Err),
            HopEvent::LoadingFailed(failed)
                if self.network.answered.is_none() && self.network.ours(failed.network_id()) =>
            {
                Some(Err(self.failed_before_response(&failed.error()).await))
            }
            event => self
                .body_reader()
                .event(event)
                .await
                .map(|result| result.map(FollowOutcome::Ready)),
        }
    }

    fn body_reader(&mut self) -> BodyReader<'_> {
        BodyReader {
            network: &mut self.network,
            driver: self.driver,
            page: self.page,
            request_url: self.request.url,
            method: self.request.method,
            limits: &self.request.limits,
            caching: self.sender.caching(),
            observer: self.request.observer,
        }
    }

    /// Only a failure before a response can count as a proxy refusal here.
    /// Once the head arrives, `responded` has already checked the proxy status.
    async fn failed_before_response(&mut self, error: &NetError) -> CallError {
        let url = self
            .network
            .chain
            .last()
            .map_or(self.request.url, String::as_str);
        let _ = hop_steps::report_proxy_failure_refusal(
            self.driver,
            url,
            error,
            self.network.proxy_permit.take(),
        )
        .await;
        translate_network_failure(
            self.driver,
            &self.network.chain,
            self.request.url,
            self.network.relay_mark,
            error,
        )
    }

    /// Acts on a paused request or response; answers the outcome once the
    /// load ends there.
    async fn paused(&mut self, paused: PausedRequest) -> Option<Result<FollowOutcome, CallError>> {
        self.driver.work().count(Row::HopPauses);
        let load = paused.loads_document()
            && paused.frame() == self.driver.main_frame()
            && (self.network.id.is_none() || paused.network_id() == self.network.id.as_ref());
        if !load {
            // No other request of the page goes out, its icon's included.
            self.fail(paused.id(), AbortReason::BlockedByClient).await;
            return None;
        }
        if paused.at_response() {
            // The hop's response arrived: its permit is released.
            self.permit = None;
            return self.responded(paused).await;
        }
        let first = self.network.id.is_none();
        self.network.header_encoded = None;
        let overrides = if first {
            self.network.id = paused.network_id().cloned();
            self.overrides(&paused)
        } else {
            Overrides::default()
        };
        let url = overrides
            .url
            .clone()
            .unwrap_or_else(|| paused.url().to_owned());
        self.network.chain.push(url.clone());
        let carries_body = if first {
            self.request.post_data.is_some()
        } else {
            paused.has_body()
        };
        // A hop outside the Secret placeholders' bound domains, or on a
        // browser other code may read or an invalid-certificate exception,
        // goes nowhere, whatever the other steps would say of it.
        if let Some(placeholders) = self.request.placeholders
            && let Err(refused) = hop_steps::admit_hop_secrets(
                self.driver,
                &url,
                HopSecrets::Placeholders {
                    placeholders,
                    carries_body,
                },
            )
        {
            self.fail(paused.id(), AbortReason::BlockedByClient).await;
            return Some(Err(refused));
        }
        let request = EngineRequest {
            id: paused.id(),
            url: paused.url(),
            method: paused.method(),
            headers: paused.headers(),
        };
        let mut command = match self.sender.send_on(&request, &overrides) {
            Ok(command) => command,
            Err(stopped) => {
                self.fail(paused.id(), AbortReason::BlockedByClient).await;
                return Some(Err(stopped));
            }
        };
        // Step 5 (replay): answer from the Run's Response recording
        // before the gate and before any request leaves the browser
        // (ADR 0105).
        if let Some(replayed) = self
            .try_replay(&paused, &url, carries_body, &mut command)
            .await
        {
            return Some(replayed.map(FollowOutcome::Ready));
        }
        // Step 6: the page's navigation gate, for each hop.
        let navigation = Navigation {
            method: command
                .method
                .clone()
                .unwrap_or_else(|| paused.method().to_owned()),
            url,
            kind: if first {
                NavigationKind::Request
            } else {
                NavigationKind::Redirect
            },
        };
        if let Err(error) = self
            .admit_hop(&paused, &navigation, carries_body, &mut command)
            .await
        {
            return Some(Err(error));
        }
        self.capture_outgoing_request(&paused, &navigation, &command);
        self.sent_at = hop_steps::capture_sent_at(self.driver, self.driver.clock());
        self.continue_admitted_hop(command, navigation.url).await
    }

    /// Sends an admitted hop on to CDP, surfacing lease withholding as an
    /// error (`CdpPage::continue_request` aborts locally via unleased
    /// `Fetch.failRequest` when withheld so nothing stalls in Chromium and zero
    /// bytes leave) or recording the hop as sent once accepted.
    async fn continue_admitted_hop(
        &mut self,
        command: ContinueRequest,
        url: String,
    ) -> Option<Result<FollowOutcome, CallError>> {
        if let Err(failure) = self.page.continue_request(command).await {
            self.permit = None;
            self.network.proxy_permit = None;
            if failure.is_withheld() {
                let error = self.page.raised(&Call::Navigation { url }, &failure).await;
                return Some(Err(error));
            }
            went(Err(failure));
            return None;
        }
        if let Some(sent) = self.sent_any_hop {
            sent.store(true, Ordering::Release);
        }
        // The gate that admitted it hears it leave (ADR 0086).
        self.driver.sent(&url).await;
        None
    }

    /// Admits a live outgoing hop through the page's attempt lease, navigation
    /// gate, mandatory proxy permit, and Secret placeholder filling, rechecking
    /// the lease after every await so an expired attempt never sends (#4914).
    async fn admit_hop(
        &mut self,
        paused: &PausedRequest,
        navigation: &Navigation,
        carries_body: bool,
        command: &mut ContinueRequest,
    ) -> Result<(), CallError> {
        let mut admitted = match hop_steps::admit_live_hop(
            self.driver,
            Some(navigation),
            &navigation.url,
            || self.network.proxy_permit = None,
            || self.driver.check_lease("Fetch.continueRequest"),
        )
        .await
        {
            Ok(admitted) => admitted,
            Err(HopAdmissionError::Gate(refusal)) => {
                self.fail(paused.id(), AbortReason::Aborted).await;
                return Err(gate_refused(&navigation.url, &refusal));
            }
            Err(HopAdmissionError::Proxy(error)) => {
                self.fail(paused.id(), AbortReason::Failed).await;
                return Err(error);
            }
            Err(HopAdmissionError::Lease(error)) => {
                self.permit = None;
                self.network.proxy_permit = None;
                self.fail(paused.id(), AbortReason::Aborted).await;
                return Err(error);
            }
        };
        // Step 7: the Secret placeholders' values, at a hop admitted above.
        if let Some(placeholders) = self.request.placeholders
            && let Err(error) = hop_steps::fill_admitted_hop_secrets(
                &navigation.url,
                paused,
                command,
                HopSecrets::Placeholders {
                    placeholders,
                    carries_body,
                },
                || {
                    admitted.release();
                    self.permit = None;
                    self.network.proxy_permit = None;
                },
                || self.driver.check_lease("Fetch.continueRequest"),
            )
            .await
        {
            return match error {
                HopSecretFillError::Refused(refused) => {
                    self.fail(paused.id(), AbortReason::BlockedByClient).await;
                    Err(refused)
                }
                HopSecretFillError::Lease(error) => {
                    self.fail(paused.id(), AbortReason::Aborted).await;
                    Err(error)
                }
            };
        }
        self.permit = admitted.site;
        self.network.proxy_permit = admitted.proxy;
        Ok(())
    }

    /// If the Run replays a Response recording, fills Secret placeholders
    /// and answers the paused request directly from the recording.
    async fn try_replay(
        &mut self,
        paused: &PausedRequest,
        url: &str,
        carries_body: bool,
        command: &mut ContinueRequest,
    ) -> Option<Result<Fetched, CallError>> {
        let caching = self
            .sender
            .caching()
            .filter(|caching| caching.replays_url(url))
            .cloned()?;
        if let Some(placeholders) = self.request.placeholders
            && let Err(refused) = hop_steps::fill_hop_secrets(
                url,
                paused,
                command,
                HopSecrets::Placeholders {
                    placeholders,
                    carries_body,
                },
            )
            .await
        {
            self.fail(paused.id(), AbortReason::BlockedByClient).await;
            return Some(Err(refused));
        }
        Some(self.replay(paused, url, command, &caching).await)
    }

    /// Answers the request paused at `paused` directly from the Run's
    /// Response recording `caching`, following recorded redirects up to
    /// `max_redirects` so nothing reaches the network (ADR 0105).
    async fn replay(
        &mut self,
        paused: &PausedRequest,
        initial_url: &str,
        command: &ContinueRequest,
        caching: &Arc<Caching>,
    ) -> Result<Fetched, CallError> {
        let mut method = command
            .method
            .clone()
            .unwrap_or_else(|| paused.method().to_owned());
        let Ok(mut current_url) = url::Url::parse(initial_url) else {
            self.fail(paused.id(), AbortReason::Failed).await;
            return Err(network_error(initial_url, "net::ERR_INVALID_URL"));
        };
        let mut headers = hop_steps::outgoing_headers(paused, command);
        let mut body = match hop_steps::outgoing_body(paused, command, initial_url) {
            Ok(body) => body,
            Err(error) => {
                self.fail(paused.id(), AbortReason::Failed).await;
                return Err(error);
            }
        };
        loop {
            let cache_request =
                CacheRequest::new(&method, &current_url, &headers, Bytes::from(body.clone()));
            match hop_steps::lookup_recording(caching, &cache_request, None, current_url.as_str())
                .await
            {
                Ok(RecordingLookup::NotRecorded(error)) => {
                    self.fail(paused.id(), AbortReason::BlockedByClient).await;
                    return Err(error);
                }
                Ok(RecordingLookup::RecordedCut {
                    served,
                    received,
                    expected,
                }) => {
                    let response = self.recorded_response(current_url.as_str(), &served.head);
                    self.fail(paused.id(), AbortReason::Aborted).await;
                    return Ok(Fetched {
                        response,
                        body: Body::Cut { received, expected },
                        observation: FetchObservation::Unknown,
                    });
                }
                Ok(RecordingLookup::Recorded {
                    served,
                    recorded_at,
                }) => {
                    let observation =
                        recorded_at.map_or(FetchObservation::Unknown, FetchObservation::At);
                    let response = self.recorded_response(current_url.as_str(), &served.head);
                    if let Some(trace) = self.sender.trace() {
                        hop_steps::record_recording_provenance(
                            trace,
                            &method,
                            current_url.as_str(),
                            served.head.status,
                            recorded_at,
                            None,
                        )
                        .await;
                    }
                    if let Some(next_url) = self
                        .replay_redirect(
                            paused.id(),
                            &response,
                            &current_url,
                            observation,
                            ReplayRequest {
                                method: &mut method,
                                headers: &mut headers,
                                body: &mut body,
                            },
                        )
                        .await?
                    {
                        match next_url {
                            ReplayStep::Redirect(url) => {
                                current_url = url;
                                continue;
                            }
                            ReplayStep::Stop(fetched) => return Ok(fetched),
                        }
                    }
                    let fetched =
                        self.decode_recorded(response, &served.head, &served.body, observation);
                    self.fail(paused.id(), AbortReason::Aborted).await;
                    return fetched;
                }
                Err(error) => {
                    self.fail(paused.id(), AbortReason::Failed).await;
                    return Err(error);
                }
            }
        }
    }

    /// Handles a 3xx redirect response during replay, returning `None` when
    /// `response` is not a redirect.
    async fn replay_redirect(
        &mut self,
        id: &PausedId,
        response: &PageResponse,
        current_url: &url::Url,
        observation: FetchObservation,
        request: ReplayRequest<'_>,
    ) -> Result<Option<ReplayStep>, CallError> {
        let ReplayRequest {
            method,
            headers,
            body,
        } = request;
        let Some(location) = redirects(response.status)
            .then(|| response.headers.get("location").cloned())
            .flatten()
        else {
            return Ok(None);
        };
        let followed =
            u32::try_from(self.network.chain.len().saturating_sub(1)).unwrap_or(u32::MAX);
        if self.request.max_redirects == 0 {
            self.fail(id, AbortReason::Aborted).await;
            return Ok(Some(ReplayStep::Stop(Fetched {
                response: response.clone(),
                body: Body::Whole(Vec::new()),
                observation,
            })));
        }
        if followed >= self.request.max_redirects {
            self.fail(id, AbortReason::Aborted).await;
            return Err(self.too_many_redirects());
        }
        let Ok(next_url) = current_url.join(&location) else {
            self.fail(id, AbortReason::Failed).await;
            return Err(network_error(
                current_url.as_str(),
                "net::ERR_INVALID_REDIRECT",
            ));
        };
        if matches!(response.status, 301..=303) && method != "GET" && method != "HEAD" {
            "GET".clone_into(method);
            body.clear();
            headers.retain(|(name, _)| {
                !name.eq_ignore_ascii_case("content-type")
                    && !name.eq_ignore_ascii_case("content-length")
            });
        }
        self.network.chain.push(next_url.as_str().to_owned());
        if let Some(placeholders) = self.request.placeholders
            && let Err(refused) = hop_steps::admit_replay_redirect_secrets(
                next_url.as_str(),
                HopSecrets::Placeholders {
                    placeholders,
                    carries_body: !body.is_empty(),
                },
            )
        {
            self.fail(id, AbortReason::BlockedByClient).await;
            return Err(refused);
        }
        Ok(Some(ReplayStep::Redirect(next_url)))
    }

    /// Judges limits and decodes content codings of a recorded response body.
    fn decode_recorded(
        &self,
        response: PageResponse,
        head: &ResponseHead,
        raw: &[u8],
        observation: FetchObservation,
    ) -> Result<Fetched, CallError> {
        declared_within_limits(&response.url, &response.headers, &self.request.limits)?;
        let codings = head
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-encoding"))
            .map(|(_, value)| value.as_str());
        let mut decoding = Decoding::new(&response.url, codings, self.request.limits);
        match decoding.push(raw).and_then(|()| decoding.finish()) {
            Ok(decoded) => Ok(Fetched {
                response,
                body: Body::Whole(decoded),
                observation,
            }),
            Err(BodyFailure::Limit(exceeded)) => Err(exceeded.error()),
            Err(BodyFailure::Corrupt) => Err(network_error(
                &response.url,
                "net::ERR_CONTENT_DECODING_FAILED",
            )),
            Err(BodyFailure::ZstdWindowTooBig) => Err(network_error(
                &response.url,
                "net::ERR_ZSTD_WINDOW_SIZE_TOO_BIG",
            )),
            Err(BodyFailure::Cut) => Ok(cut_with_observation(response, raw, observation)),
        }
    }

    /// A [`PageResponse`] shaped from a recorded [`ResponseHead`].
    fn recorded_response(&self, url: &str, head: &ResponseHead) -> PageResponse {
        let headers = headers_of_list(&head.headers);
        PageResponse {
            url: url.to_owned(),
            status: head.status,
            status_text: String::new(),
            headers,
            encoding: None,
            request_id: self
                .network
                .id
                .as_ref()
                .map(|id| id.as_str().to_owned())
                .unwrap_or_default(),
            from_service_worker: false,
            redirect_chain: Vec::new(),
        }
    }

    /// The caller's method, headers and body over what the browser sends
    /// with `paused`, the load's first hop.
    ///
    /// CDP delivers `paused.headers()` as an unordered JSON object; placing
    /// the document headers in Chromium's wire order before appending the
    /// caller's extra headers keeps the browser's real order (ADR 0021;
    /// issue 2536).
    fn overrides(&self, paused: &PausedRequest) -> Overrides {
        const DOCUMENT_ORDER: [&str; 6] = [
            "sec-ch-ua",
            "sec-ch-ua-mobile",
            "sec-ch-ua-platform",
            "upgrade-insecure-requests",
            "user-agent",
            "accept",
        ];
        let headers = self.request.headers.map(|given| {
            let mut paused_entries: Vec<(&str, &str)> = paused.headers().iter().collect();
            paused_entries.sort_by_key(|(name, _)| {
                DOCUMENT_ORDER
                    .iter()
                    .position(|known| known.eq_ignore_ascii_case(name))
                    .unwrap_or(DOCUMENT_ORDER.len())
            });
            let mut headers = Vec::with_capacity(paused_entries.len() + given.len());
            for (name, value) in &paused_entries {
                if let Some((own_name, own_value)) =
                    given.iter().find(|(set, _)| set.eq_ignore_ascii_case(name))
                {
                    headers.push((own_name.clone(), own_value.clone()));
                } else {
                    headers.push(((*name).to_owned(), (*value).to_owned()));
                }
            }
            for (name, value) in given {
                if !paused_entries
                    .iter()
                    .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
                {
                    headers.push((name.clone(), value.clone()));
                }
            }
            headers
        });
        Overrides {
            url: None,
            method: self.request.method.map(str::to_owned),
            headers,
            secret_headers: None,
            post_data: self.request.post_data.map(str::to_owned),
        }
    }

    /// Handles a 3xx redirect response on `paused`, enforcing `max_redirects`
    /// and refusing non-HTTP(S) `Location` targets unsent with `egress_refused`.
    async fn handle_redirect(
        &mut self,
        paused: &PausedRequest,
        response: PageResponse,
        raw_headers: Vec<(String, String)>,
    ) -> Option<Result<FollowOutcome, CallError>> {
        self.network.proxy_permit = None;
        self.body_reader()
            .record_hop(response.status, raw_headers, &[], false)
            .await;
        let followed =
            u32::try_from(self.network.chain.len().saturating_sub(1)).unwrap_or(u32::MAX);
        if self.request.max_redirects == 0 {
            self.fail(paused.id(), AbortReason::Aborted).await;
            return Some(Ok(FollowOutcome::Ready(Fetched {
                response,
                body: Body::Whole(Vec::new()),
                observation: FetchObservation::Live,
            })));
        }
        if followed >= self.request.max_redirects {
            self.fail(paused.id(), AbortReason::Aborted).await;
            return Some(Err(self.too_many_redirects()));
        }
        if let Some(refused) = crate::interception::hops::redirect(
            &response.url,
            response.status,
            paused.response_header("location"),
            self.sender.policy(),
        ) {
            self.fail(paused.id(), AbortReason::Aborted).await;
            return Some(Err(refused.error()));
        }
        self.network.header_encoded = None;
        self.continue_as_it_came(paused.id()).await;
        None
    }

    /// Acts on the load's response at `paused`: a redirect is followed or
    /// counted, a failure left to the browser to report, and any other either
    /// paused for its caller (`HeadStop::AtHead`) or read and sent on as text.
    async fn responded(
        &mut self,
        paused: PausedRequest,
    ) -> Option<Result<FollowOutcome, CallError>> {
        if !paused.responded() {
            self.sent_at = None;
            self.network.header_encoded = None;
            // The browser reports how it failed as the load fails.
            self.continue_as_it_came(paused.id()).await;
            return None;
        }
        let response = self.response_of(&paused);
        let _ = hop_steps::report_proxy_response_refusal(
            self.driver,
            &response.url,
            &paused,
            response.status,
            || self.network.proxy_permit.take(),
        )
        .await;
        hop_steps::report_answered(
            self.driver,
            self.driver.clock(),
            &response.url,
            self.sent_at.take(),
        )
        .await;
        let raw_headers = paused.response_header_list();
        let redirect = redirects(response.status) && response.headers.contains_key("location");
        if redirect {
            return self.handle_redirect(&paused, response, raw_headers).await;
        }
        if let Err(exceeded) =
            declared_within_limits(&response.url, &response.headers, &self.request.limits)
        {
            self.fail(paused.id(), AbortReason::Aborted).await;
            return Some(Err(exceeded));
        }
        if self.head_stop == HeadStop::AtHead {
            self.network.recording_headers = raw_headers;
            return Some(Ok(FollowOutcome::PausedHead(Box::new(PausedHead {
                paused,
                response,
                network: std::mem::take(&mut self.network),
            }))));
        }
        if self.request.read == BodyRead::Streamed {
            let read = streamed(
                self.page,
                paused.id(),
                &response.url,
                declared_length(&response.headers),
                &self.request.limits,
            )
            .await;
            // Its body taken, the request cannot go on to the page: the
            // load ends here.
            self.network.proxy_permit = None;
            self.fail(paused.id(), AbortReason::Aborted).await;
            let fetched = match read {
                Ok(bytes) => {
                    let is_cut = short_of_its_length(self.request.method, &response, bytes.len());
                    self.body_reader()
                        .record_hop(response.status, raw_headers, &bytes, is_cut)
                        .await;
                    let body = if is_cut {
                        cut_body(&response, &bytes)
                    } else {
                        Body::Whole(bytes)
                    };
                    Ok(FollowOutcome::Ready(Fetched {
                        response,
                        body,
                        observation: FetchObservation::Live,
                    }))
                }
                Err(error) => Err(error),
            };
            return Some(fetched);
        }
        self.network.recording_headers = raw_headers;
        self.network.answered = Some(response);
        self.network
            .continue_response(self.page, &paused, self.document_continued)
            .await;
        None
    }

    /// The response `paused` holds, as a page's response is answered: its
    /// headers' names lower-cased, a repeated one's values on lines of
    /// their own, as the browser gives them.
    fn response_of(&self, paused: &PausedRequest) -> PageResponse {
        PageResponse {
            url: self
                .network
                .chain
                .last()
                .cloned()
                .unwrap_or_else(|| paused.url().to_owned()),
            status: paused.status(),
            status_text: paused.status_text().to_owned(),
            headers: paused.response_headers(),
            encoding: None,
            request_id: self
                .network
                .id
                .as_ref()
                .map(|id| id.as_str().to_owned())
                .unwrap_or_default(),
            from_service_worker: false,
            redirect_chain: Vec::new(),
        }
    }

    /// Captures the outgoing request for `mode: "record"` or the page's
    /// response observer before it is sent on.
    fn capture_outgoing_request(
        &mut self,
        paused: &PausedRequest,
        navigation: &Navigation,
        command: &ContinueRequest,
    ) {
        if self.sender.caching().is_some_and(|c| c.recording()) || self.request.observer.is_some() {
            self.network.recording_request = hop_steps::capture_outgoing_request(
                paused,
                &navigation.method,
                &navigation.url,
                command,
            );
        }
    }

    /// `too_many_redirects` for the load's chain, past its count.
    fn too_many_redirects(&self) -> CallError {
        let first = self
            .network
            .chain
            .first()
            .cloned()
            .unwrap_or_else(|| self.request.url.to_owned());
        let hops = self.network.chain.iter().skip(1).cloned().collect();
        let count = self.request.max_redirects;
        CallError::new(
            &TOO_MANY_REDIRECTS,
            format!(
                "the request to {first} was redirected again after {count} redirects, past its `{}`",
                named::parameter(self.request.option)
            ),
            &TooManyRedirectsDetails {
                url: first.clone(),
                hops,
                limit: RedirectLimit::Option {
                    name: self.request.option.to_owned(),
                    count,
                },
            },
        )
    }

    /// Answers a 407 or 401 as [`authentication`] says, the Session's
    /// credentials given once for the whole load; answers
    /// `proxy_auth_failed`, which ends the load, when the Session's proxy
    /// refused them or asked for some it does not have (ADR 0053).
    async fn authenticate(&mut self, challenge: AuthChallenge) -> Option<CallError> {
        let flag = if challenge.by_proxy() {
            &mut self.authenticated_proxy
        } else {
            &mut self.authenticated_server
        };
        let challenged =
            authentication::answer(self.driver, &challenge, || std::mem::replace(flag, true)).await;
        match self
            .page
            .continue_with_auth(&challenge, challenged.response)
            .await
        {
            Ok(()) => {
                // The load's hop leaves only now, with the credentials: its gate
                // hears that send too (ADR 0086).
                if challenged.credentials_given {
                    self.network.header_encoded = None;
                    self.sent_at = hop_steps::capture_sent_at(self.driver, self.driver.clock());
                    self.driver.sent(challenge.url()).await;
                }
                challenged.refused
            }
            Err(failure) if failure.is_withheld() => {
                self.permit = None;
                self.network.proxy_permit = None;
                Some(
                    self.page
                        .raised(
                            &Call::Navigation {
                                url: challenge.url().to_owned(),
                            },
                            &failure,
                        )
                        .await,
                )
            }
            Err(failure) => {
                went(Err(failure));
                challenged.refused
            }
        }
    }

    /// Sends the request, or its failed response, paused at `id` on as it
    /// came (`CdpPage::continue_request` aborts locally via unleased
    /// `Fetch.failRequest` if the attempt lease already ended).
    async fn continue_as_it_came(&self, id: &PausedId) {
        went(
            self.page
                .continue_request(ContinueRequest {
                    id: id.clone(),
                    url: None,
                    method: None,
                    post_data: None,
                    headers: None,
                    intercept_response: false,
                })
                .await,
        );
    }

    /// Fails the paused request `id` with `reason` (`CdpPage::fail` falls back
    /// to unleased `Fetch.failRequest` when the work-item lease already ended).
    async fn fail(&self, id: &PausedId, reason: AbortReason) {
        went(self.page.fail(id, reason).await);
    }
}

/// Translates a browser network failure `error` on `driver` into the
/// engine's [`CallError`], consulting the egress relay and proxy first.
fn translate_network_failure(
    driver: &PageDriver,
    chain: &[String],
    request_url: &str,
    relay_mark: Option<u64>,
    error: &NetError,
) -> CallError {
    let url = chain.last().map_or(request_url, String::as_str);
    let relayed = driver
        .relay()
        .and_then(|relay| relay.net_error(url, error, relay_mark));
    let error = relayed.as_ref().unwrap_or(error);
    driver
        .relay()
        .and_then(|relay| Some(relay.take_refusal(url, Some(relay_mark?))?.error()))
        .or_else(|| driver.proxy().and_then(|proxy| proxy.failure(url, error)))
        .unwrap_or_else(|| network_error(url, error.name()))
}

/// Judges `bytes`, the body of `response` the browser decoded, by the Run's
/// `limits`: its size, and its ratio to what it took on the wire, its
/// `Content-Length` when it declared one, else the browser's count of encoded
/// bytes, `encoded` (which a body read at the response stage may leave at 0:
/// no ratio is judged then).
fn within_limits(
    limits: &Limits,
    response: &PageResponse,
    bytes: &[u8],
    encoded: f64,
) -> Result<(), CallError> {
    let decoded = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let counted = encoded_bytes(encoded);
    let received = declared_length(&response.headers).or(counted);
    limits
        .judge_decoded(&response.url, decoded, received)
        .map_err(|exceeded| exceeded.error())
}

/// Logs a command for a paused request that went before it reached it.
fn went(taken: Result<(), NotTaken>) {
    if let Err(failure) = taken {
        tracing::debug!(%failure, "a paused request went before the command reached it");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use goodfetch_engine::response_limits::Limits;
    use goodfetch_protocol::page::{PageId, PageResponse};
    use goodfetch_protocol::response_limits::RESPONSE_LIMIT_EXCEEDED;
    use goodfetch_test_support::runtime;
    use serde_json::{Value, json};

    use crate::cdp::driver::PageDriver;
    use crate::cdp::driver::replay::{self, Played};
    use crate::interception::tests::{hold_page, session_side};

    use super::{
        Body, BodyRead, FinishedBytes, Opened, Request, ResponseBody, classify_cut_response_body,
        classify_finished_response_body, classify_missing_cut_body, classify_missing_finished_body,
        open, send,
    };

    fn finished_bytes(received_decoded: u64, encoded: f64, header_encoded: u64) -> FinishedBytes {
        FinishedBytes {
            received_decoded,
            encoded,
            header_encoded,
        }
    }

    fn response(headers: &[(&str, &str)]) -> PageResponse {
        PageResponse {
            url: "http://6.body-limits.test/".to_owned(),
            status: 200,
            status_text: "OK".to_owned(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>(),
            encoding: None,
            request_id: "req-1".to_owned(),
            from_service_worker: false,
            redirect_chain: Vec::new(),
        }
    }

    #[test]
    fn evicted_coded_body_with_zero_data_received_fails_with_response_limit_exceeded() {
        let limits = Limits {
            max_body_size: 1024 * 1024,
            ..Limits::default()
        };
        // Large gzip body evicted from durable buffer on Chromium 156 (received_decoded == 0).
        let err = classify_missing_finished_body(
            &response(&[("content-encoding", "gzip"), ("content-length", "8388608")]),
            &limits,
            finished_bytes(0, 8_388_800.0, 192),
        )
        .expect_err("evicted large coded body must fail");
        assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

        // Smaller compressed payload whose decoded body exceeded durable_cap and was evicted.
        let err = classify_missing_finished_body(
            &response(&[("content-encoding", "gzip")]),
            &limits,
            finished_bytes(0, 65_736.0, 200),
        )
        .expect_err("evicted chunked coded body must fail");
        assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

        // Compressed payload <= 64 MiB default cap that expands past 64 MiB (71 KiB gzip -> 70 MiB).
        let err = classify_missing_finished_body(
            &response(&[("content-encoding", "gzip"), ("content-length", "71372")]),
            &Limits::default(),
            finished_bytes(0, 71_572.0, 200),
        )
        .expect_err("evicted 70 MiB gzip at default 64 MiB cap must fail");
        assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);
    }

    #[test]
    fn evicted_uncoded_chunked_body_past_limit_fails_with_response_limit_exceeded() {
        let limits = Limits {
            max_body_size: 1024 * 1024,
            ..Limits::default()
        };
        let err = classify_missing_finished_body(
            &response(&[]),
            &limits,
            finished_bytes(0, 2_097_352.0, 200),
        )
        .expect_err("evicted chunked uncoded body past limit must fail");
        assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);
    }

    #[test]
    fn genuinely_empty_uncoded_responses_return_empty_body() {
        let tiny_limits = Limits {
            max_body_size: 64,
            ..Limits::default()
        };
        // Explicit Content-Length: 0 stays empty even when wire headers exceed max_body_size.
        assert_eq!(
            classify_missing_finished_body(
                &response(&[("content-length", "0")]),
                &tiny_limits,
                finished_bytes(0, 200.0, 0),
            )
            .expect("Content-Length: 0 must succeed"),
            Vec::<u8>::new()
        );
        // Empty chunked 200 OK under max_body_size: 64 where wire headers account for encoded bytes.
        assert_eq!(
            classify_missing_finished_body(
                &response(&[]),
                &tiny_limits,
                finished_bytes(0, 200.0, 200),
            )
            .expect("empty chunked 200 with 200 B headers must succeed under 64 B cap"),
            Vec::<u8>::new()
        );
        // Empty HTTP/1.1 chunked 200 OK with 5-byte `0\r\n\r\n` terminator (Chromium 156: 92 B hdr + 5 B).
        assert_eq!(
            classify_missing_finished_body(
                &response(&[("transfer-encoding", "chunked")]),
                &tiny_limits,
                finished_bytes(0, 97.0, 92),
            )
            .expect("empty chunked 200 with 0\\r\\n\\r\\n must succeed under 64 B cap"),
            Vec::<u8>::new()
        );
        // Empty chunked response within normal limits without header count still returns empty.
        let limits = Limits {
            max_body_size: 1024 * 1024,
            ..Limits::default()
        };
        assert_eq!(
            classify_missing_finished_body(&response(&[]), &limits, finished_bytes(0, 128.0, 0))
                .expect("empty chunked 200 must succeed"),
            Vec::<u8>::new()
        );
    }

    #[test]
    fn genuinely_empty_coded_responses_return_empty_body() {
        let tiny_limits = Limits {
            max_body_size: 64,
            ..Limits::default()
        };
        let default_limits = Limits::default();

        // 20-byte `gzip("")` under tiny and normal limits.
        for limits in [tiny_limits, default_limits] {
            assert_eq!(
                classify_missing_finished_body(
                    &response(&[("content-encoding", "gzip"), ("content-length", "20")]),
                    &limits,
                    finished_bytes(0, 220.0, 200),
                )
                .expect("20-byte empty gzip must succeed"),
                Vec::<u8>::new()
            );
            // Empty chunked coded stream (0 wire body bytes after headers + `0\r\n\r\n`).
            assert_eq!(
                classify_missing_finished_body(
                    &response(&[
                        ("content-encoding", "gzip"),
                        ("transfer-encoding", "chunked"),
                    ]),
                    &limits,
                    finished_bytes(0, 205.0, 200),
                )
                .expect("empty chunked coded stream must succeed"),
                Vec::<u8>::new()
            );
            // Chunked `gzip("")`: `14\r\n<20B>\r\n0\r\n\r\n` = 31 wire bytes.
            assert_eq!(
                classify_missing_finished_body(
                    &response(&[
                        ("content-encoding", "gzip"),
                        ("transfer-encoding", "chunked"),
                    ]),
                    &limits,
                    finished_bytes(0, 231.0, 200),
                )
                .expect("chunked empty gzip stream must succeed"),
                Vec::<u8>::new()
            );
            assert_eq!(
                classify_missing_finished_body(
                    &response(&[("content-encoding", "gzip"), ("content-length", "0")]),
                    &limits,
                    finished_bytes(0, 200.0, 200),
                )
                .expect("Content-Length: 0 coded response must succeed"),
                Vec::<u8>::new()
            );
        }
    }

    #[test]
    fn missing_small_uncoded_or_coded_body_fails_with_network_error_not_limit_exceeded() {
        let limits = Limits {
            max_body_size: 1024 * 1024,
            ..Limits::default()
        };
        let err = classify_missing_finished_body(
            &response(&[("content-length", "512")]),
            &limits,
            finished_bytes(0, 640.0, 128),
        )
        .expect_err("missing non-empty uncoded body must not silently return empty");
        assert_ne!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

        // 100-byte gzip cannot expand past 1 MiB (max ~84 KiB), so NotFound is not limit exceeded.
        let err = classify_missing_finished_body(
            &response(&[("content-encoding", "gzip"), ("content-length", "100")]),
            &limits,
            finished_bytes(0, 300.0, 200),
        )
        .expect_err("missing small coded body must not be classified as response_limit_exceeded");
        assert_ne!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);
    }

    #[test]
    fn non_eviction_response_body_failure_never_reports_response_limit_exceeded() {
        let limits = Limits {
            max_body_size: 1024 * 1024,
            ..Limits::default()
        };
        let coded_resp = response(&[("content-encoding", "gzip"), ("content-length", "7971252")]);

        // Protocol or Base64 failure after LoadingFinished must report a network error, not limit exceeded.
        let err = classify_finished_response_body(
            ResponseBody::Failed,
            &coded_resp,
            &limits,
            finished_bytes(0, 7_971_452.0, 200),
        )
        .expect_err("non-eviction finished body failure must fail");
        assert_ne!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

        // Protocol or Base64 failure on an aborted coded response must stay cut, not limit exceeded.
        assert_eq!(
            classify_cut_response_body(ResponseBody::Failed, &coded_resp, &limits, 0, true)
                .expect("non-eviction cut body failure must fall back to cut"),
            (Vec::new(), 0)
        );
    }

    #[test]
    fn aborted_oversized_coded_response_with_missing_body_fails_with_response_limit_exceeded() {
        let one_mib = Limits {
            max_body_size: 1024 * 1024,
            ..Limits::default()
        };
        let default_limits = Limits::default();

        // Non-committable NUL-containing gzip body (6.body-limits.test/) aborted by Chromium.
        let err = classify_missing_cut_body(
            &response(&[("content-encoding", "gzip"), ("content-length", "7971252")]),
            &one_mib,
            0,
            true,
        )
        .expect_err("aborted oversized coded body must fail with response_limit_exceeded");
        assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

        // Compressed Content-Length <= max_body_size (71 KiB gzip -> 70 MiB NULs at 64 MiB default cap).
        let err = classify_missing_cut_body(
            &response(&[("content-encoding", "gzip"), ("content-length", "71372")]),
            &default_limits,
            0,
            true,
        )
        .expect_err("aborted compressed-CL <= cap oversized gzip must fail with limit exceeded");
        assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

        // Chunked oversized NUL-containing gzip (2 MiB NULs at 1 MiB cap, no Content-Length).
        let err = classify_missing_cut_body(
            &response(&[
                ("content-encoding", "gzip"),
                ("transfer-encoding", "chunked"),
            ]),
            &one_mib,
            0,
            true,
        )
        .expect_err("aborted chunked oversized coded body must fail with response_limit_exceeded");
        assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

        // Network truncation (not browser abort) stays a cut body for both CL and chunked coded responses.
        assert_eq!(
            classify_missing_cut_body(
                &response(&[("content-encoding", "gzip"), ("content-length", "7971252")]),
                &one_mib,
                0,
                false,
            )
            .expect("non-aborted CL truncation must stay cut"),
            0
        );
        assert_eq!(
            classify_missing_cut_body(
                &response(&[
                    ("content-encoding", "gzip"),
                    ("transfer-encoding", "chunked"),
                ]),
                &one_mib,
                0,
                false,
            )
            .expect("non-aborted chunked truncation must stay cut"),
            0
        );

        // Genuinely empty or small coded responses stay cut even if aborted with missing body.
        assert_eq!(
            classify_missing_cut_body(
                &response(&[("content-encoding", "gzip"), ("content-length", "0")]),
                &one_mib,
                0,
                true,
            )
            .expect("aborted Content-Length: 0 coded response must stay cut"),
            0
        );
        assert_eq!(
            classify_missing_cut_body(
                &response(&[("content-encoding", "gzip"), ("content-length", "20")]),
                &one_mib,
                0,
                true,
            )
            .expect("aborted empty 20-byte gzip must stay cut"),
            0
        );
        assert_eq!(
            classify_missing_cut_body(
                &response(&[("content-encoding", "gzip"), ("content-length", "40")]),
                &default_limits,
                0,
                true,
            )
            .expect("aborted small gzip that cannot exceed cap must stay cut"),
            0
        );
    }

    enum ExtraInfo {
        Absent,
        NoHeadersText,
        HeadersText(String),
    }

    struct ScriptedHop {
        url: String,
        status: u16,
        status_text: &'static str,
        response_headers: Vec<(&'static str, String)>,
        extra_info: ExtraInfo,
    }

    struct ScriptedFetch {
        hops: Vec<ScriptedHop>,
        response_received_encoded: f64,
        loading_finished_encoded: f64,
        loading_failed: Option<&'static str>,
    }

    fn request_paused_event(pause_id: &str, network_id: &str, url: &str) -> Value {
        replay::event(
            "Fetch.requestPaused",
            json!({
                "requestId": pause_id,
                "networkId": network_id,
                "frameId": replay::FRAME,
                "resourceType": "Document",
                "request": {
                    "url": url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "no-referrer"
                }
            }),
        )
    }

    fn response_extra_info_event(
        network_id: &str,
        status: u16,
        headers_text: Option<&str>,
    ) -> Value {
        let mut params = json!({
            "requestId": network_id,
            "blockedCookies": [],
            "headers": {},
            "resourceIPAddressSpace": "Public",
            "statusCode": status,
        });
        if let Some(text) = headers_text {
            params["headersText"] = json!(text);
        }
        replay::event("Network.responseReceivedExtraInfo", params)
    }

    fn response_paused_event(pause_id: &str, network_id: &str, hop: &ScriptedHop) -> Value {
        let headers: Vec<Value> = hop
            .response_headers
            .iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect();
        replay::event(
            "Fetch.requestPaused",
            json!({
                "requestId": pause_id,
                "networkId": network_id,
                "frameId": replay::FRAME,
                "resourceType": "Document",
                "request": {
                    "url": hop.url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "no-referrer"
                },
                "responseStatusCode": hop.status,
                "responseStatusText": hop.status_text,
                "responseHeaders": headers
            }),
        )
    }

    fn response_received_event(network_id: &str, hop: &ScriptedHop, encoded: f64) -> Value {
        replay::event(
            "Network.responseReceived",
            json!({
                "requestId": network_id,
                "loaderId": "loader-1",
                "timestamp": 1.0,
                "type": "Document",
                "hasExtraInfo": !matches!(hop.extra_info, ExtraInfo::Absent),
                "frameId": replay::FRAME,
                "response": {
                    "url": hop.url,
                    "status": hop.status,
                    "statusText": hop.status_text,
                    "headers": {},
                    "mimeType": "text/plain",
                    "charset": "",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": encoded,
                    "securityState": "insecure"
                }
            }),
        )
    }

    fn loading_finished_event(network_id: &str, encoded: f64) -> Value {
        replay::event(
            "Network.loadingFinished",
            json!({
                "requestId": network_id,
                "timestamp": 2.0,
                "encodedDataLength": encoded
            }),
        )
    }

    fn loading_failed_event(network_id: &str, error_text: &str) -> Value {
        replay::event(
            "Network.loadingFailed",
            json!({
                "requestId": network_id,
                "timestamp": 2.0,
                "type": "Document",
                "errorText": error_text
            }),
        )
    }

    fn not_found_error(command: &Value) -> Value {
        json!({
            "id": command["id"],
            "sessionId": replay::SESSION,
            "error": {
                "code": -32000,
                "message": "No resource with given identifier found"
            }
        })
    }

    async fn play_to_response(
        played: &mut Played,
        network_id: &str,
        hops: &[ScriptedHop],
        before_head: &[Value],
    ) -> Value {
        let mut hop_index = 0usize;
        loop {
            let command = played.command().await;
            let method = command["method"].as_str().unwrap_or_default();
            match method {
                "Page.navigate" => {
                    let first = &hops[0];
                    played
                        .send(&[
                            replay::answer(
                                &command,
                                json!({ "frameId": replay::FRAME, "loaderId": "loader-1" }),
                            ),
                            request_paused_event("pause-req-0", network_id, &first.url),
                        ])
                        .await;
                }
                "Fetch.continueRequest" => {
                    let pause_id = command["params"]["requestId"].as_str().unwrap_or_default();
                    if pause_id.starts_with("pause-req-") {
                        let hop = &hops[hop_index];
                        let mut messages = vec![replay::answer(&command, json!({}))];
                        messages.extend_from_slice(before_head);
                        match &hop.extra_info {
                            ExtraInfo::Absent => {}
                            ExtraInfo::NoHeadersText => {
                                messages
                                    .push(response_extra_info_event(network_id, hop.status, None));
                            }
                            ExtraInfo::HeadersText(text) => {
                                messages.push(response_extra_info_event(
                                    network_id,
                                    hop.status,
                                    Some(text.as_str()),
                                ));
                            }
                        }
                        messages.push(response_paused_event(
                            &format!("pause-resp-{hop_index}"),
                            network_id,
                            hop,
                        ));
                        played.send(&messages).await;
                    } else {
                        hop_index += 1;
                        let next_hop = &hops[hop_index];
                        played
                            .send(&[
                                replay::answer(&command, json!({})),
                                request_paused_event(
                                    &format!("pause-req-{hop_index}"),
                                    network_id,
                                    &next_hop.url,
                                ),
                            ])
                            .await;
                    }
                }
                "Fetch.continueResponse" => {
                    assert_eq!(hop_index + 1, hops.len());
                    return command;
                }
                "Network.getResponseBody" | "Page.stopLoading" => {
                    panic!("unexpected command before the response head: {command}");
                }
                _ => {
                    played.send(&[replay::answer(&command, json!({}))]).await;
                }
            }
        }
    }

    async fn play_scripted_fetch(played: &mut Played, script: &ScriptedFetch) {
        let network_id = "req-1";
        let command = play_to_response(played, network_id, &script.hops, &[]).await;
        let final_hop = script.hops.last().expect("at least one hop");
        let end = match script.loading_failed {
            Some(error_text) => loading_failed_event(network_id, error_text),
            None => loading_finished_event(network_id, script.loading_finished_encoded),
        };
        played
            .send(&[
                replay::answer(&command, json!({})),
                response_received_event(network_id, final_hop, script.response_received_encoded),
                end,
            ])
            .await;
        if script
            .loading_failed
            .is_some_and(|error| goodfetch_engine::net_error::NetError::of(error).fails_to_decode())
        {
            return;
        }
        let command = played.command().await;
        assert_eq!(command["method"], "Network.getResponseBody");
        played.send(&[not_found_error(&command)]).await;
    }

    #[derive(Clone, Copy)]
    enum ScriptedEntry {
        Send,
        OpenAndRead,
    }

    fn run_played<Play, Fut>(
        entry: ScriptedEntry,
        url: &str,
        limits: Limits,
        max_redirects: u32,
        play: Play,
    ) -> Result<Body, goodfetch_engine::CallError>
    where
        Play: FnOnce(Played) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        runtime().block_on(async {
            let ((connection, conn_driver), played) = replay::connected();
            let driver = PageDriver::played(connection);
            let reading = driver.reading(None);
            let session = session_side();
            let held = hold_page(&PageId("page-1".to_owned()), &session);
            let sender = held
                .engine_requests()
                .expect("held page provides engine requests");
            let request = Request {
                url,
                method: None,
                headers: None,
                post_data: None,
                max_redirects,
                option: "fetch.redirect.max",
                limits,
                read: BodyRead::Whole,
                placeholders: None,
                observer: None,
            };
            let mut document_continued = false;
            let (result, (), ()) = tokio::join!(
                async {
                    let body = match entry {
                        ScriptedEntry::Send => {
                            send(&driver, &mut document_continued, &sender, &request)
                                .await
                                .map(|fetched| fetched.body)
                        }
                        ScriptedEntry::OpenAndRead => {
                            let mut isolated = false;
                            match open(
                                &driver,
                                &mut document_continued,
                                &mut isolated,
                                &sender,
                                &request,
                            )
                            .await
                            {
                                Ok(Opened::Ready { fetched, .. }) => Ok(fetched.body),
                                Ok(Opened::Paused { pending, .. }) => {
                                    pending.read(&driver, &mut document_continued).await
                                }
                                Err(err) => Err(err),
                            }
                        }
                    };
                    drop(driver);
                    body
                },
                play(played),
                async {
                    let _ = tokio::join!(conn_driver.run(), reading);
                },
            );
            result
        })
    }

    fn run_scripted(
        entry: ScriptedEntry,
        limits: Limits,
        max_redirects: u32,
        script: &ScriptedFetch,
    ) -> Result<Body, goodfetch_engine::CallError> {
        run_played(
            entry,
            &script.hops[0].url,
            limits,
            max_redirects,
            |mut played| async move {
                play_scripted_fetch(&mut played, script).await;
                played.hold().await;
            },
        )
    }

    fn data_received_event(network_id: &str, bytes: i32) -> Value {
        replay::event(
            "Network.dataReceived",
            json!({
                "requestId": network_id, "timestamp": 1.5, "dataLength": bytes, "encodedDataLength": bytes
            }),
        )
    }

    fn read_two_chunks(
        entry: ScriptedEntry,
        last: i32,
        expected_command: &str,
    ) -> Result<Body, goodfetch_engine::CallError> {
        let url = "http://chunks.test/";
        let limits = Limits {
            max_body_size: 64,
            ..Limits::default()
        };
        run_played(entry, url, limits, 5, |mut played| async move {
            let hop = ScriptedHop {
                url: url.to_owned(),
                status: 200,
                status_text: "OK",
                response_headers: Vec::new(),
                extra_info: ExtraInfo::Absent,
            };
            let id = "document";
            let command = play_to_response(
                &mut played,
                id,
                std::slice::from_ref(&hop),
                &[
                    data_received_event(id, 100),
                    loading_finished_event(id, 100.0),
                ],
            )
            .await;
            played
                .send(&[
                    replay::answer(&command, json!({})),
                    response_received_event(id, &hop, 100.0),
                    data_received_event("other", 100),
                    loading_failed_event("other", "net::ERR_ABORTED"),
                    loading_finished_event("other", 100.0),
                    data_received_event(id, 32),
                    data_received_event(id, last),
                    loading_finished_event(id, 164.0),
                ])
                .await;
            let command = played.command().await;
            assert_eq!(command["method"], expected_command);
            let reply = if expected_command == "Network.getResponseBody" {
                assert_eq!(command["params"]["requestId"], id);
                json!({"body": "a".repeat(64), "base64Encoded": false})
            } else {
                json!({})
            };
            played.send(&[replay::answer(&command, reply)]).await;
            played.hold().await;
        })
    }

    #[rstest::rstest]
    #[case::send(ScriptedEntry::Send)]
    #[case::open(ScriptedEntry::OpenAndRead)]
    fn only_the_active_response_counts_toward_the_decoded_limit(#[case] entry: ScriptedEntry) {
        let result = read_two_chunks(entry, 32, "Network.getResponseBody");
        assert!(matches!(result, Ok(Body::Whole(bytes)) if bytes == [b'a'; 64]));
    }

    #[rstest::rstest]
    #[case::send(ScriptedEntry::Send)]
    #[case::open(ScriptedEntry::OpenAndRead)]
    fn stops_at_the_first_decoded_byte_over_the_limit(#[case] entry: ScriptedEntry) {
        let result = read_two_chunks(entry, 33, "Page.stopLoading");
        let error = result.err().expect("stop on the first byte over the cap");
        assert_eq!(error.code(), RESPONSE_LIMIT_EXCEEDED.name);
    }

    #[rstest::rstest]
    #[case::send(ScriptedEntry::Send)]
    #[case::open(ScriptedEntry::OpenAndRead)]
    fn aborted_no_content_is_a_complete_empty_body(#[case] entry: ScriptedEntry) {
        let url = "http://empty.test/";
        let body = run_played(entry, url, Limits::default(), 5, |mut played| async move {
            let hop = ScriptedHop {
                url: url.to_owned(),
                status: 204,
                status_text: "No Content",
                response_headers: Vec::new(),
                extra_info: ExtraInfo::Absent,
            };
            let command = play_to_response(&mut played, "req", &[hop], &[]).await;
            played
                .send(&[
                    replay::answer(&command, json!({})),
                    loading_failed_event("req", "net::ERR_ABORTED"),
                ])
                .await;
            played.hold().await;
        })
        .expect("204 does not require reading a body");
        assert!(matches!(body, Body::Whole(bytes) if bytes.is_empty()));
    }

    #[test]
    fn extra_info_headers_text_prevents_under_subtraction_on_empty_chunked_response() {
        let disposition = format!("attachment; filename=\"{}.txt\"", "a".repeat(180));
        let wire_headers = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Disposition: {disposition}\r\n\r\n"
        );
        let wire_len = u64::try_from(wire_headers.len()).expect("fits in u64");
        assert!(wire_len > 250);
        let limits = Limits {
            max_body_size: 64,
            ..Limits::default()
        };
        let script = ScriptedFetch {
            hops: vec![ScriptedHop {
                url: "http://empty-chunked.test/".to_owned(),
                status: 200,
                status_text: "OK",
                response_headers: vec![
                    ("Transfer-Encoding", "chunked".to_owned()),
                    ("Content-Disposition", disposition),
                ],
                extra_info: ExtraInfo::HeadersText(wire_headers),
            }],
            // Post-Fetch.continueResponse rewritten headers (Content-Disposition stripped).
            response_received_encoded: 98.0,
            // Wire headers + 5-byte `0\r\n\r\n` terminator.
            #[expect(
                clippy::cast_precision_loss,
                reason = "small test header byte count is exact in f64"
            )]
            loading_finished_encoded: (wire_len + 5) as f64,
            loading_failed: None,
        };

        for entry in [ScriptedEntry::Send, ScriptedEntry::OpenAndRead] {
            let body = run_scripted(entry, limits, 5, &script)
                .expect("must return empty body rather than response_limit_exceeded");
            assert!(matches!(body, Body::Whole(ref bytes) if bytes.is_empty()));
        }
    }

    #[test]
    fn extra_info_headers_text_prevents_over_subtraction_on_chunked_coded_bomb() {
        // 71-byte wire headers without Content-Type; inline_text_headers injects
        // Content-Type + X-Content-Type-Options so ResponseReceived.encodedDataLength (120)
        // exceeds the true wire headers (71).
        let wire_headers =
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_owned();
        assert_eq!(wire_headers.len(), 71);
        let limits = Limits {
            max_body_size: 16 * 1024,
            ..Limits::default()
        };
        let script = ScriptedFetch {
            hops: vec![ScriptedHop {
                url: "http://coded-bomb.test/".to_owned(),
                status: 200,
                status_text: "OK",
                response_headers: vec![
                    ("Content-Encoding", "gzip".to_owned()),
                    ("Transfer-Encoding", "chunked".to_owned()),
                ],
                extra_info: ExtraInfo::HeadersText(wire_headers),
            }],
            response_received_encoded: 120.0,
            // 71 B wire headers + 46 B chunked gzip bomb + 5 B terminator = 122 B.
            loading_finished_encoded: 122.0,
            loading_failed: None,
        };

        for entry in [ScriptedEntry::Send, ScriptedEntry::OpenAndRead] {
            let err = run_scripted(entry, limits, 5, &script)
                .err()
                .expect("must report response_limit_exceeded for evicted coded bomb");
            assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);
        }
    }

    #[test]
    fn falls_back_to_response_received_header_bytes_when_extra_info_lacks_headers_text() {
        let limits = Limits {
            max_body_size: 64,
            ..Limits::default()
        };
        // Covers: (1) no ResponseReceivedExtraInfo, (2) HTTP/2 headersText: None,
        // and (3) empty headersText: Some("").
        for extra_info in [
            ExtraInfo::Absent,
            ExtraInfo::NoHeadersText,
            ExtraInfo::HeadersText(String::new()),
        ] {
            let body = run_scripted(
                ScriptedEntry::Send,
                limits,
                5,
                &ScriptedFetch {
                    hops: vec![ScriptedHop {
                        url: "http://h2-empty.test/".to_owned(),
                        status: 200,
                        status_text: "OK",
                        response_headers: vec![("Transfer-Encoding", "chunked".to_owned())],
                        extra_info,
                    }],
                    response_received_encoded: 200.0,
                    loading_finished_encoded: 205.0,
                    loading_failed: None,
                },
            )
            .expect("missing/empty extraInfo headersText must fall back to ResponseReceived");
            assert!(matches!(body, Body::Whole(ref bytes) if bytes.is_empty()));
        }
    }

    #[test]
    fn redirect_resets_extra_info_header_bytes_between_hops() {
        let hop1_headers = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://redirect.test/final\r\nX-Pad: {}\r\n\r\n",
            "x".repeat(240)
        );
        assert!(hop1_headers.len() > 280);
        let limits = Limits {
            max_body_size: 16 * 1024,
            ..Limits::default()
        };

        // Case 1: Hop 1 has large HTTP/1.1 headersText, Hop 2 is HTTP/2 (no headersText).
        // If hop 1's header length leaked, `150 - 300 - 5 = 0` would falsely return empty Ok.
        let err = run_scripted(
            ScriptedEntry::Send,
            limits,
            5,
            &ScriptedFetch {
                hops: vec![
                    ScriptedHop {
                        url: "http://redirect.test/start".to_owned(),
                        status: 302,
                        status_text: "Found",
                        response_headers: vec![(
                            "Location",
                            "http://redirect.test/final".to_owned(),
                        )],
                        extra_info: ExtraInfo::HeadersText(hop1_headers.clone()),
                    },
                    ScriptedHop {
                        url: "http://redirect.test/final".to_owned(),
                        status: 200,
                        status_text: "OK",
                        response_headers: vec![
                            ("Content-Encoding", "gzip".to_owned()),
                            ("Transfer-Encoding", "chunked".to_owned()),
                        ],
                        extra_info: ExtraInfo::NoHeadersText,
                    },
                ],
                response_received_encoded: 90.0,
                loading_finished_encoded: 150.0,
                loading_failed: None,
            },
        )
        .err()
        .expect("hop 1 headersText must not leak into hop 2 HTTP/2 fallback");
        assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

        // Case 2: Both hops are HTTP/1.1; hop 2's 71 B headersText replaces hop 1's large headersText
        // and overrides rewritten ResponseReceived.encodedDataLength (120 B).
        let hop2_headers =
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_owned();
        let err = run_scripted(
            ScriptedEntry::Send,
            limits,
            5,
            &ScriptedFetch {
                hops: vec![
                    ScriptedHop {
                        url: "http://redirect.test/start".to_owned(),
                        status: 302,
                        status_text: "Found",
                        response_headers: vec![(
                            "Location",
                            "http://redirect.test/final".to_owned(),
                        )],
                        extra_info: ExtraInfo::HeadersText(hop1_headers),
                    },
                    ScriptedHop {
                        url: "http://redirect.test/final".to_owned(),
                        status: 200,
                        status_text: "OK",
                        response_headers: vec![
                            ("Content-Encoding", "gzip".to_owned()),
                            ("Transfer-Encoding", "chunked".to_owned()),
                        ],
                        extra_info: ExtraInfo::HeadersText(hop2_headers),
                    },
                ],
                response_received_encoded: 120.0,
                loading_finished_encoded: 122.0,
                loading_failed: None,
            },
        )
        .err()
        .expect("hop 2 headersText must override both hop 1 and rewritten ResponseReceived");
        assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);
    }

    /// Both early refusal (`Send`) and already-returned status followed by a
    /// failed body read (`OpenAndRead`) distinguish coding diagnostics
    /// (`ERR_ZSTD_WINDOW_SIZE_TOO_BIG`, `ERR_CONTENT_DECODING_FAILED`) from
    /// an interrupted stream (`Body::Cut` -> `response_truncated`) (#4913).
    #[rstest::rstest]
    #[case::send_zstd_window(ScriptedEntry::Send, "net::ERR_ZSTD_WINDOW_SIZE_TOO_BIG")]
    #[case::send_content_decoding(ScriptedEntry::Send, "net::ERR_CONTENT_DECODING_FAILED")]
    #[case::open_zstd_window(ScriptedEntry::OpenAndRead, "net::ERR_ZSTD_WINDOW_SIZE_TOO_BIG")]
    #[case::open_content_decoding(ScriptedEntry::OpenAndRead, "net::ERR_CONTENT_DECODING_FAILED")]
    fn browser_fetch_distinguishes_coding_diagnostics_from_cut_on_early_and_late_reads(
        #[case] entry: ScriptedEntry,
        #[case] net_error: &'static str,
    ) {
        let err = run_scripted(
            entry,
            Limits::default(),
            5,
            &ScriptedFetch {
                hops: vec![ScriptedHop {
                    url: "http://coding.test/page".to_owned(),
                    status: 200,
                    status_text: "OK",
                    response_headers: vec![("Content-Encoding", "zstd".to_owned())],
                    extra_info: ExtraInfo::Absent,
                }],
                response_received_encoded: 120.0,
                loading_finished_encoded: 0.0,
                loading_failed: Some(net_error),
            },
        )
        .err()
        .expect("coding failure must fail with navigation_failed, never Body::Cut");
        assert_eq!(err.code(), goodfetch_protocol::page::NAVIGATION_FAILED.name);
        assert_eq!(
            err.details()
                .and_then(|details| details.get("error"))
                .and_then(Value::as_str),
            Some(net_error)
        );

        let cut = run_scripted(
            entry,
            Limits::default(),
            5,
            &ScriptedFetch {
                hops: vec![ScriptedHop {
                    url: "http://coding.test/cut".to_owned(),
                    status: 200,
                    status_text: "OK",
                    response_headers: vec![("Transfer-Encoding", "chunked".to_owned())],
                    extra_info: ExtraInfo::Absent,
                }],
                response_received_encoded: 120.0,
                loading_finished_encoded: 0.0,
                loading_failed: Some("net::ERR_INCOMPLETE_CHUNKED_ENCODING"),
            },
        )
        .expect("interrupted stream must surface Body::Cut");
        assert!(
            matches!(cut, Body::Cut { .. }),
            "expected Body::Cut for interrupted stream"
        );
    }

    /// When the egress relay rejects a malformed bare-CR response head before
    /// any byte reaches Chromium, `browser_fetch` (`Send` and `OpenAndRead`)
    /// fails with `navigation_failed` carrying `net::ERR_INVALID_HTTP_RESPONSE`,
    /// delivers zero response-stage headers/cookies/redirects to the handler,
    /// and a subsequent control fetch succeeds cleanly (ADRs 0067 and 0118,
    /// #4911 spec-B4/disp-B7).
    #[rstest::rstest]
    #[case::send(ScriptedEntry::Send)]
    #[case::open_and_read(ScriptedEntry::OpenAndRead)]
    fn browser_fetch_rejects_bare_cr_before_response_delivery_and_keeps_control_clean(
        #[case] entry: ScriptedEntry,
    ) {
        let run_early_fail = |url: &str| {
            run_played(entry, url, Limits::default(), 5, |mut played| async move {
                // Drive Navigate -> requestPaused -> continueRequest -> immediate
                // loadingFailed(ERR_INVALID_HTTP_RESPONSE) with ZERO responsePaused
                // or responseReceived delivery.
                let mut saw_navigate = false;
                loop {
                    let command = played.command().await;
                    match command["method"].as_str().unwrap_or_default() {
                        "Page.navigate" => {
                            saw_navigate = true;
                            played
                                .send(&[
                                    replay::answer(
                                        &command,
                                        json!({
                                            "frameId": replay::FRAME,
                                            "loaderId": "loader-1"
                                        }),
                                    ),
                                    request_paused_event("pause-req-0", "req-bare-cr", url),
                                ])
                                .await;
                        }
                        "Fetch.continueRequest" => {
                            played
                                .send(&[
                                    replay::answer(&command, json!({})),
                                    loading_failed_event(
                                        "req-bare-cr",
                                        "net::ERR_INVALID_HTTP_RESPONSE",
                                    ),
                                ])
                                .await;
                            break;
                        }
                        "Fetch.continueResponse" | "Network.getResponseBody" => {
                            panic!("unexpected response-stage CDP command: {command}");
                        }
                        _ => {
                            played.send(&[replay::answer(&command, json!({}))]).await;
                        }
                    }
                }
                assert!(saw_navigate, "expected Page.navigate");
                played.hold().await;
            })
        };

        for hostile_url in [
            "http://barecr.test/bare-cr-cookie",
            "http://barecr.test/bare-cr-redirect",
        ] {
            let err = run_early_fail(hostile_url)
                .err()
                .expect("bare-CR refusal must fail browser_fetch before response delivery");
            assert_eq!(err.code(), goodfetch_protocol::page::NAVIGATION_FAILED.name);
            assert_eq!(
                err.details()
                    .and_then(|d| d.get("error"))
                    .and_then(Value::as_str),
                Some("net::ERR_INVALID_HTTP_RESPONSE")
            );
        }

        // Control request succeeds cleanly with zero side effects.
        let control = run_scripted(
            entry,
            Limits::default(),
            5,
            &ScriptedFetch {
                hops: vec![ScriptedHop {
                    url: "http://barecr.test/control".to_owned(),
                    status: 200,
                    status_text: "OK",
                    response_headers: vec![("Content-Length", "0".to_owned())],
                    extra_info: ExtraInfo::Absent,
                }],
                response_received_encoded: 40.0,
                loading_finished_encoded: 40.0,
                loading_failed: None,
            },
        )
        .expect("control browser_fetch must succeed cleanly");
        assert!(matches!(control, Body::Whole(_)));
    }

    async fn open_test_proxy(
        env: &goodfetch_test_support::TestEnv,
        live: &crate::live_run::LiveRun,
        politeness_path: std::path::PathBuf,
        store_owner: &std::sync::Arc<goodfetch_engine::tasks::TaskOwner>,
        vfs: Option<String>,
        run_settings: Value,
    ) -> std::sync::Arc<crate::proxy::SessionProxy> {
        use std::sync::Arc;

        use goodfetch_engine::politeness::{
            PolitenessOptions, RunPoliteness, RunPolitenessParts, SharedPoliteness,
            SharedPolitenessParts,
        };
        use goodfetch_engine::settings::{Layers, Values, resolve};
        use goodfetch_protocol::catalog::Product;
        use goodfetch_protocol::page::SessionId;
        use goodfetch_protocol::settings::SettingsLayer;

        use crate::proxy::{Opening, RunPowers, SessionProxy, TABLES};

        let home = goodfetch_engine::home::Home::new(env.home().to_path_buf());
        let secrets = goodfetch_engine::secrets::Secrets::new(
            goodfetch_engine::secrets::Carried {
                environment: std::collections::BTreeMap::new(),
                keychain: goodfetch_engine::secrets::Keychain::absent(),
                home: home.clone(),
                entropy: live.run.entropy.fork().await,
            },
            Arc::new(goodfetch_engine::audit::AuditLog::of(
                &home,
                None,
                Arc::clone(store_owner),
            )),
            Arc::clone(store_owner),
            live.run.identity.clock(),
        );
        let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
            path: politeness_path,
            options: PolitenessOptions {
                vfs,
                ..PolitenessOptions::default()
            },
            tables: vec![TABLES],
            holder_gone: |_, _| false,
            engine: "test-browser-fetch".to_owned(),
            clock: live.run.identity.clock(),
            secrets,
            owner: store_owner.part("Politeness store"),
        }));
        let politeness = RunPoliteness::new(RunPolitenessParts {
            shared,
            run_id: live.run.identity.id().to_string(),
            epoch: 1,
            folder: live.run.identity.folder().to_owned(),
            admits: false,
            on_storage_failures: Box::new(|_, _| {}),
            on_store_degraded: None,
            owner: live.run.identity.owner().state_owner(),
        });
        let powers = RunPowers {
            identity: live.run.identity.clone(),
            secrets: live.run.keys.secrets().clone(),
            politeness,
            charging: live.run.charging.clone(),
            refusals: live.run.engine.refusals(),
            plugins: Arc::clone(&live.run.plugins),
        };
        let Value::Object(map) = run_settings else {
            unreachable!("settings object");
        };
        let layers = Layers {
            run: Values::read(SettingsLayer::Run, &map, Product::Collie).unwrap(),
            ..Layers::default()
        };
        let settings = resolve(&layers, Product::Collie, Product::Collie).unwrap();
        Arc::new(
            SessionProxy::open(
                &settings,
                &powers,
                &Opening {
                    session: &SessionId("s-browser-fetch".to_owned()),
                    ordinal: 1,
                    currencies: &[],
                    proxy_kind: None,
                },
            )
            .await
            .unwrap()
            .expect("SessionProxy opens"),
        )
    }

    async fn play_redirect_to_withheld_hop(
        mut played: Played,
        net_id: &str,
        loader_id: &str,
        hop1: &ScriptedHop,
        hop2_url: &str,
        before_hop2: impl FnOnce(),
    ) -> Vec<String> {
        let mut ids = Vec::new();
        let mut before_hop2 = Some(before_hop2);
        loop {
            let cmd = played.command().await;
            match cmd["method"].as_str().unwrap_or_default() {
                "Page.navigate" => {
                    played
                        .send(&[
                            replay::answer(
                                &cmd,
                                json!({ "frameId": replay::FRAME, "loaderId": loader_id }),
                            ),
                            request_paused_event("pause-req-0", net_id, &hop1.url),
                        ])
                        .await;
                }
                "Fetch.continueRequest" => {
                    let id = cmd["params"]["requestId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    ids.push(id.clone());
                    if id == "pause-req-0" {
                        played
                            .send(&[
                                replay::answer(&cmd, json!({})),
                                response_paused_event("pause-resp-0", net_id, hop1),
                            ])
                            .await;
                    } else {
                        if let Some(hook) = before_hop2.take() {
                            hook();
                        }
                        played
                            .send(&[
                                replay::answer(&cmd, json!({})),
                                request_paused_event("pause-req-1", net_id, hop2_url),
                            ])
                            .await;
                    }
                }
                "Fetch.failRequest" => {
                    assert_eq!(cmd["params"]["requestId"], "pause-req-1", "{cmd}");
                    assert_eq!(cmd["params"]["errorReason"], "Failed", "{cmd}");
                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                    break;
                }
                _ => {
                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
            }
        }
        played.hold().await;
        ids
    }

    /// `browser_fetch::send` withholds proxied hops unsent on Politeness
    /// store-open failure — both on an initial proxied hop and on a redirect
    /// from a `proxy.bypass` direct hop — while continuing the bypassed direct
    /// hop and sending zero `Fetch.continueRequest` commands for withheld hops
    /// (#4904).
    #[test]
    fn browser_fetch_withholds_proxied_hops_on_store_open_failure_and_allows_bypass() {
        use std::sync::Arc;

        use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
        use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
        use goodfetch_test_support::TestEnv;

        runtime().block_on(async {
            let env = TestEnv::new();
            let (live, mut engine) = crate::live_run::LiveRun::start(&env).await;
            let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let proxy = open_test_proxy(
                &env,
                &live,
                env.home().to_path_buf(),
                &store_owner,
                None,
                json!({
                    "proxy": { "server": "http://127.0.0.1:3128", "bypass": "direct.test" },
                    "politeness": { "proxy": { "concurrency": 1 } },
                }),
            )
            .await;

            let run_case = async {
                // 1. Initial proxied hop -> withheld unsent with Fetch.failRequest(Failed).
                let ((connection, conn_driver), mut played) = replay::connected();
                let driver = PageDriver::played(connection).with_proxy(Arc::clone(&proxy));
                let reading = driver.reading(None);
                let session = session_side();
                let held = hold_page(&PageId("page-bf-1".to_owned()), &session);
                let sender = held.engine_requests().expect("engine requests");
                let request = Request {
                    url: "http://proxied.test/start",
                    method: None,
                    headers: None,
                    post_data: None,
                    max_redirects: 5,
                    option: "fetch.redirect.max",
                    limits: Limits::default(),
                    read: BodyRead::Whole,
                    placeholders: None,
                    observer: None,
                };
                let mut document_continued = false;
                let (initial_res, initial_continues, ()) = tokio::join!(
                    async {
                        let res = send(&driver, &mut document_continued, &sender, &request).await;
                        drop(driver);
                        res
                    },
                    async {
                        let mut continues = 0usize;
                        loop {
                            let cmd = played.command().await;
                            match cmd["method"].as_str().unwrap_or_default() {
                                "Page.navigate" => {
                                    played
                                        .send(&[
                                            replay::answer(
                                                &cmd,
                                                json!({ "frameId": replay::FRAME, "loaderId": "l1" }),
                                            ),
                                            request_paused_event(
                                                "pause-init",
                                                "net-init",
                                                "http://proxied.test/start",
                                            ),
                                        ])
                                        .await;
                                }
                                "Fetch.continueRequest" => {
                                    continues += 1;
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                                "Fetch.failRequest" => {
                                    assert_eq!(cmd["params"]["errorReason"], "Failed", "{cmd}");
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                    break;
                                }
                                _ => {
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                            }
                        }
                        played.hold().await;
                        continues
                    },
                    async {
                        let _ = tokio::join!(conn_driver.run(), reading);
                    },
                );
                let err = initial_res
                    .err()
                    .expect("initial proxied hop must be withheld");
                assert_eq!(err.code(), RUN_STATE_UNAVAILABLE.name);
                assert!(!err.retryable());
                assert_eq!(initial_continues, 0);

                // 2. Bypassed direct hop -> continued, redirects 302 to proxied host ->
                //    redirect hop is withheld unsent with Fetch.failRequest(Failed).
                let ((connection, conn_driver), played) = replay::connected();
                let driver = PageDriver::played(connection).with_proxy(Arc::clone(&proxy));
                let reading = driver.reading(None);
                let session = session_side();
                let held = hold_page(&PageId("page-bf-2".to_owned()), &session);
                let sender = held.engine_requests().expect("engine requests");
                let request = Request {
                    url: "http://direct.test/start",
                    method: None,
                    headers: None,
                    post_data: None,
                    max_redirects: 5,
                    option: "fetch.redirect.max",
                    limits: Limits::default(),
                    read: BodyRead::Whole,
                    placeholders: None,
                    observer: None,
                };
                let mut document_continued = false;
                let hop1 = ScriptedHop {
                    url: "http://direct.test/start".to_owned(),
                    status: 302,
                    status_text: "Found",
                    response_headers: vec![("Location", "http://proxied.test/after".to_owned())],
                    extra_info: ExtraInfo::Absent,
                };
                let (redir_res, continued_ids, ()) = tokio::join!(
                    async {
                        let res = send(&driver, &mut document_continued, &sender, &request).await;
                        drop(driver);
                        res
                    },
                    async {
                        play_redirect_to_withheld_hop(
                            played,
                            "net-redir",
                            "l2",
                            &hop1,
                            "http://proxied.test/after",
                            || {},
                        )
                        .await
                    },
                    async {
                        let _ = tokio::join!(conn_driver.run(), reading);
                    },
                );
                let err = redir_res
                    .err()
                    .expect("proxied redirect hop must be withheld");
                assert_eq!(err.code(), RUN_STATE_UNAVAILABLE.name);
                assert!(!err.retryable());
                assert_eq!(continued_ids, vec!["pause-req-0", "pause-resp-0"]);
            };

            tokio::select! {
                biased;
                () = run_case => {}
                () = &mut engine => panic!("engine ended before test"),
            }
            store_owner.stop().await;
            drop(live);
            engine.await;
        });
    }

    /// `browser_fetch` releases a held proxy Permit on `PendingBody::abort` and
    /// withholds a redirected proxied hop unsent when Politeness permit-take
    /// fails mid-load (`IoFault::Full`) (#4904).
    #[test]
    fn browser_fetch_releases_permit_on_abort_and_withholds_on_take_failure() {
        use std::sync::Arc;

        use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
        use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
        use goodfetch_test_support::{CrashVfs, IoFault, TestEnv};

        runtime().block_on(async {
            let env = TestEnv::new();
            let (live, mut engine) = crate::live_run::LiveRun::start(&env).await;
            let vfs = CrashVfs::register(&env.unique_name("bf-take-fail"), env.seed()).unwrap();
            let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let proxy = open_test_proxy(
                &env,
                &live,
                env.home().join("politeness-bf-take.sqlite"),
                &store_owner,
                Some(vfs.name().to_owned()),
                json!({
                    "proxy": { "server": "http://127.0.0.1:3128", "username": "bf-acct" },
                    "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
                }),
            )
            .await;

            let run_case = async {
                // 1. `open()` holds proxy_permit into `PendingBody`; `abort()` releases the
                //    `concurrency: 1` slot immediately.
                let ((connection, conn_driver), mut played) = replay::connected();
                let driver = PageDriver::played(connection).with_proxy(Arc::clone(&proxy));
                let reading = driver.reading(None);
                let session = session_side();
                let held = hold_page(&PageId("page-bf-open".to_owned()), &session);
                let sender = held.engine_requests().expect("engine requests");
                let request = Request {
                    url: "http://proxied.test/head",
                    method: None,
                    headers: None,
                    post_data: None,
                    max_redirects: 5,
                    option: "fetch.redirect.max",
                    limits: Limits::default(),
                    read: BodyRead::Whole,
                    placeholders: None,
                    observer: None,
                };
                let ok_hop = ScriptedHop {
                    url: "http://proxied.test/head".to_owned(),
                    status: 200,
                    status_text: "OK",
                    response_headers: vec![("Content-Type", "text/html".to_owned())],
                    extra_info: ExtraInfo::Absent,
                };
                let mut document_continued = false;
                let mut isolated = false;
                let ((), (), ()) = tokio::join!(
                    async {
                        let opened = open(
                            &driver,
                            &mut document_continued,
                            &mut isolated,
                            &sender,
                            &request,
                        )
                        .await
                        .expect("open must pause at head");
                        let Opened::Paused { pending, .. } = opened else {
                            panic!("expected Opened::Paused");
                        };
                        pending.abort(&driver).await;
                        drop(driver);
                    },
                    async {
                        loop {
                            let cmd = played.command().await;
                            match cmd["method"].as_str().unwrap_or_default() {
                                "Page.navigate" => {
                                    played
                                        .send(&[
                                            replay::answer(
                                                &cmd,
                                                json!({ "frameId": replay::FRAME, "loaderId": "l3" }),
                                            ),
                                            request_paused_event(
                                                "pause-head-req",
                                                "net-head",
                                                "http://proxied.test/head",
                                            ),
                                        ])
                                        .await;
                                }
                                "Fetch.continueRequest" => {
                                    played
                                        .send(&[
                                            replay::answer(&cmd, json!({})),
                                            response_paused_event("pause-head-resp", "net-head", &ok_hop),
                                        ])
                                        .await;
                                }
                                "Fetch.failRequest" => {
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                    break;
                                }
                                _ => {
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                            }
                        }
                        played.hold().await;
                    },
                    async {
                        let _ = tokio::join!(conn_driver.run(), reading);
                    },
                );
                let slot = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    proxy.permit(),
                )
                .await
                .expect("PendingBody::abort must release concurrency: 1 proxy slot")
                .expect("proxy permit must succeed");
                drop(slot);

                // 2. Ordinary grant on hop 1 -> 302 redirect -> inject IoFault::Full before
                //    hop 2 -> hop 2 withheld unsent with `run_state_unavailable`.
                let ((connection, conn_driver), played) = replay::connected();
                let driver = PageDriver::played(connection).with_proxy(Arc::clone(&proxy));
                let reading = driver.reading(None);
                let session = session_side();
                let held = hold_page(&PageId("page-bf-take".to_owned()), &session);
                let sender = held.engine_requests().expect("engine requests");
                let request = Request {
                    url: "http://proxied.test/hop1",
                    method: None,
                    headers: None,
                    post_data: None,
                    max_redirects: 5,
                    option: "fetch.redirect.max",
                    limits: Limits::default(),
                    read: BodyRead::Whole,
                    placeholders: None,
                    observer: None,
                };
                let hop1 = ScriptedHop {
                    url: "http://proxied.test/hop1".to_owned(),
                    status: 302,
                    status_text: "Found",
                    response_headers: vec![("Location", "http://proxied.test/hop2".to_owned())],
                    extra_info: ExtraInfo::Absent,
                };
                let mut document_continued = false;
                let (take_res, (), ()) = tokio::join!(
                    async {
                        let res = send(&driver, &mut document_continued, &sender, &request).await;
                        drop(driver);
                        res
                    },
                    async {
                        let _ = play_redirect_to_withheld_hop(
                            played,
                            "net-take",
                            "l4",
                            &hop1,
                            "http://proxied.test/hop2",
                            || vfs.fail_at(vfs.operations(), IoFault::Full),
                        )
                        .await;
                    },
                    async {
                        let _ = tokio::join!(conn_driver.run(), reading);
                    },
                );
                let err = take_res
                    .err()
                    .expect("hop 2 must be withheld on permit-take failure");
                assert_eq!(err.code(), RUN_STATE_UNAVAILABLE.name);
                assert!(!err.retryable());
            };

            tokio::select! {
                biased;
                () = run_case => {}
                () = &mut engine => panic!("engine ended before test"),
            }
            store_owner.stop().await;
            drop(live);
            engine.await;
        });
    }

    /// Regression for #4900 (R4 B1): `browser_fetch::open` during WARC replay
    /// preserves `recorded_at` as `FetchObservation::At(recorded_at)` on dated
    /// entries (both 200 and `max_redirects: 0` 302 responses) and
    /// `FetchObservation::Unknown` on undated entries, never falling back to
    /// `FetchObservation::Live`.
    #[test]
    fn replay_open_preserves_dated_and_undated_warc_observation() {
        use std::sync::Arc;

        use bytes::Bytes;
        use goodfetch_engine::mask::Masks;
        use goodfetch_engine::response_cache::{Caching, ResponseSource};
        use goodfetch_engine::response_recording::{Replayed, http_date_from_headers};
        use goodfetch_test_support::{TestEnv, runtime};
        use serde_json::json;

        use crate::interception::tests::engine_requests_with_caching;
        use crate::live_run::LiveRun;
        use crate::page_value::FetchObservation;

        let dated_header = "Sat, 10 Jan 2026 08:30:00 GMT";
        let expected_dated =
            http_date_from_headers(&[("Date".to_owned(), dated_header.to_owned())]).unwrap();

        runtime().block_on(async {
            let env = TestEnv::new();
            let (live, mut engine) = LiveRun::start(&env).await;
            let replayed = Arc::new(
                Replayed::empty(Masks::new())
                    .with_saved_document(
                        &url::Url::parse("https://replay.test/dated").unwrap(),
                        200,
                        vec![
                            ("content-type".to_owned(), "text/html".to_owned()),
                            ("date".to_owned(), dated_header.to_owned()),
                        ],
                        Bytes::from_static(b"<p>dated</p>"),
                    )
                    .with_saved_document(
                        &url::Url::parse("https://replay.test/undated").unwrap(),
                        200,
                        vec![("content-type".to_owned(), "text/html".to_owned())],
                        Bytes::from_static(b"<p>undated</p>"),
                    )
                    .with_saved_document(
                        &url::Url::parse("https://replay.test/redir").unwrap(),
                        302,
                        vec![
                            ("location".to_owned(), "/dated".to_owned()),
                            ("date".to_owned(), dated_header.to_owned()),
                        ],
                        Bytes::new(),
                    ),
            );
            let caching = Caching::of(
                ResponseSource::default().recording(replayed),
                "test",
                live.run.identity.id().clone(),
                live.run.identity.clock(),
            );
            let sender = engine_requests_with_caching(caching);

            let open_replayed = |url: &'static str, max_redirects: u32| {
                let sender = sender.clone();
                async move {
                    let ((connection, conn_driver), mut played) = replay::connected();
                    let driver = PageDriver::played(connection);
                    let reading = driver.reading(None);
                    let request = Request {
                        url,
                        method: None,
                        headers: None,
                        post_data: None,
                        max_redirects,
                        option: "fetch.redirect.max",
                        limits: Limits::default(),
                        read: BodyRead::Whole,
                        placeholders: None,
                        observer: None,
                    };
                    let mut document_continued = false;
                    let mut isolated = false;
                    let (opened, (), ()) = tokio::join!(
                        async {
                            let res = open(
                                &driver,
                                &mut document_continued,
                                &mut isolated,
                                &sender,
                                &request,
                            )
                            .await
                            .expect("replayed browser_fetch::open must succeed");
                            drop(driver);
                            res
                        },
                        async {
                            loop {
                                let cmd = played.command().await;
                                let method = cmd["method"].as_str().unwrap_or_default();
                                if method == "Page.navigate" {
                                    played
                                        .send(&[
                                            replay::answer(
                                                &cmd,
                                                json!({ "frameId": replay::FRAME, "loaderId": "l-rec" }),
                                            ),
                                            request_paused_event("pause-rec", "net-rec", url),
                                        ])
                                        .await;
                                    continue;
                                }
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                                if method == "Fetch.failRequest" {
                                    break;
                                }
                            }
                            played.hold().await;
                        },
                        async {
                            let _ = tokio::join!(conn_driver.run(), reading);
                        },
                    );
                    opened
                }
            };

            let run_case = async {
                let Opened::Ready { fetched: dated, .. } =
                    open_replayed("https://replay.test/dated", 5).await
                else {
                    panic!("dated WARC replay must return Opened::Ready");
                };
                assert_eq!(dated.observation, FetchObservation::At(expected_dated));

                let Opened::Ready {
                    fetched: undated, ..
                } = open_replayed("https://replay.test/undated", 5).await
                else {
                    panic!("undated WARC replay must return Opened::Ready");
                };
                assert_eq!(undated.observation, FetchObservation::Unknown);

                let Opened::Ready { fetched: redir, .. } =
                    open_replayed("https://replay.test/redir", 0).await
                else {
                    panic!("dated 302 WARC replay with max_redirects=0 must return Opened::Ready");
                };
                assert_eq!(redir.response.status, 302);
                assert_eq!(redir.observation, FetchObservation::At(expected_dated));
            };

            tokio::select! {
                biased;
                () = run_case => {}
                () = &mut engine => panic!("engine ended before test"),
            }
            drop(live);
            engine.await;
        });
    }

    /// `send_tracking` keeps `sent_any_hop == false` when a `NavigationGate`
    /// denies admission or when the mandatory proxy store fails to open, and
    /// refuses a non-HTTP(S) redirect (`file://`) unsent with `egress_refused`
    /// (#4914).
    #[test]
    fn send_tracking_leaves_unsent_on_refusal_and_blocks_non_http_redirect() {
        use goodfetch_sync::{AtomicBool, Ordering};
        use std::sync::Arc;

        use goodfetch_engine::clock::Clock;
        use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
        use goodfetch_protocol::egress::EGRESS_REFUSED;
        use goodfetch_protocol::page::{SITE_PREFERENCES_REFUSED, SitePreference};
        use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
        use goodfetch_test_support::TestEnv;

        use super::send_tracking;
        use crate::page_value::{
            Admission, DocumentJudgment, DocumentResponse, Navigation, NavigationGate, PageValue,
            Refusal, Sending,
        };

        #[derive(Debug)]
        struct DenyGate;

        impl NavigationGate for DenyGate {
            fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
                Box::pin(async {
                    Err(Refusal::Preference {
                        reason: SitePreference::RobotsTxt,
                        message: "disallowed by robots.txt".to_owned(),
                    })
                })
            }

            fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
                Box::pin(async {})
            }

            fn judge_document<'a>(
                &'a self,
                _response: &'a DocumentResponse<'a>,
            ) -> DocumentJudgment<'a> {
                Box::pin(std::future::ready(Ok(())))
            }

            fn reads_document_body(&self) -> bool {
                false
            }
        }

        async fn run_tracked_refusal(
            driver: PageDriver,
            run_conn: impl Future<Output = ()>,
            mut played: replay::Played,
            sender: &super::EngineRequests,
            request: &Request<'_>,
            tag: &str,
            redirect_hop: Option<&ScriptedHop>,
        ) -> (Result<super::Fetched, goodfetch_engine::CallError>, bool) {
            let reading = driver.reading(None);
            let sent_any_hop = AtomicBool::new(false);
            let mut document_continued = false;
            let (res, (), ()) = tokio::join!(
                async {
                    let out = send_tracking(
                        &driver,
                        &mut document_continued,
                        sender,
                        request,
                        &sent_any_hop,
                        Some(driver.default_navigation_deadline()),
                    )
                    .await;
                    drop(driver);
                    out
                },
                async {
                    loop {
                        let cmd = played.command().await;
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.navigate" => {
                                played
                                    .send(&[
                                        replay::answer(
                                            &cmd,
                                            json!({ "frameId": replay::FRAME, "loaderId": format!("l-{tag}") }),
                                        ),
                                        request_paused_event(
                                            &format!("p-{tag}"),
                                            &format!("n-{tag}"),
                                            request.url,
                                        ),
                                    ])
                                    .await;
                            }
                            "Fetch.continueRequest" => {
                                let hop = redirect_hop.unwrap_or_else(|| {
                                    panic!("{tag}: refused case must never continueRequest")
                                });
                                played
                                    .send(&[
                                        replay::answer(&cmd, json!({})),
                                        response_paused_event(
                                            &format!("p-{tag}-resp"),
                                            &format!("n-{tag}"),
                                            hop,
                                        ),
                                    ])
                                    .await;
                            }
                            "Fetch.continueResponse" => {
                                panic!("{tag}: refused redirect must never continueResponse");
                            }
                            method => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                                if method == "Fetch.failRequest" {
                                    break;
                                }
                            }
                        }
                    }
                    played.hold().await;
                },
                async {
                    let _ = tokio::join!(run_conn, reading);
                },
            );
            (res, sent_any_hop.load(Ordering::Acquire))
        }

        runtime().block_on(async {
            let env = TestEnv::new();
            let (live, mut engine) = crate::live_run::LiveRun::start(&env).await;
            let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let broken_proxy = open_test_proxy(
                &env,
                &live,
                env.home().to_path_buf(),
                &store_owner,
                None,
                json!({
                    "proxy": { "server": "http://127.0.0.1:3128", "username": "bf-broken" },
                    "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
                }),
            )
            .await;

            let run_case = async {
                let request = Request {
                    url: "https://site.test/denied",
                    method: None,
                    headers: None,
                    post_data: None,
                    max_redirects: 5,
                    option: "fetch.redirect.max",
                    limits: Limits::default(),
                    read: BodyRead::Whole,
                    placeholders: None,
                    observer: None,
                };
                let session = session_side();

                // 1. Denied NavigationGate permit -> 0 sends (`sent_any_hop == false`).
                let ((connection, conn_driver), played) = replay::connected();
                let driver = PageDriver::played(connection)
                    .with_value(PageValue::gate_only(DenyGate), Clock::system());
                let held = hold_page(&PageId("page-deny-gate".to_owned()), &session);
                let sender = held.engine_requests().expect("engine requests");
                let (res, sent) = run_tracked_refusal(
                    driver,
                    async move {
                        let _ = conn_driver.run().await;
                    },
                    played,
                    &sender,
                    &request,
                    "deny",
                    None,
                )
                .await;
                assert_eq!(
                    res.err().expect("denied permit must error").code(),
                    SITE_PREFERENCES_REFUSED.name
                );
                assert!(!sent, "denied permit must record sent_any_hop = false");

                // 2. Broken proxy store -> 0 sends (`sent_any_hop == false`, `run_state_unavailable`).
                let ((connection, conn_driver), played) = replay::connected();
                let driver = PageDriver::played(connection).with_proxy(Arc::clone(&broken_proxy));
                let held = hold_page(&PageId("page-broken-proxy".to_owned()), &session);
                let sender = held.engine_requests().expect("engine requests");
                let (res, sent) = run_tracked_refusal(
                    driver,
                    async move {
                        let _ = conn_driver.run().await;
                    },
                    played,
                    &sender,
                    &request,
                    "proxy",
                    None,
                )
                .await;
                assert_eq!(
                    res.err().expect("broken proxy store must error").code(),
                    RUN_STATE_UNAVAILABLE.name
                );
                assert!(
                    !sent,
                    "proxy store failure must record sent_any_hop = false"
                );

                // 3. Permitted hop 1 returning 302 to `file:///etc/passwd` -> fails unsent with `egress_refused`.
                let ((connection, conn_driver), played) = replay::connected();
                let driver = PageDriver::played(connection);
                let held = hold_page(&PageId("page-scheme-redirect".to_owned()), &session);
                let sender = held.engine_requests().expect("engine requests");
                let file_redirect = ScriptedHop {
                    url: "https://site.test/denied".to_owned(),
                    status: 302,
                    status_text: "Found",
                    response_headers: vec![("Location", "file:///etc/passwd".to_owned())],
                    extra_info: ExtraInfo::Absent,
                };
                let (res, sent) = run_tracked_refusal(
                    driver,
                    async move {
                        let _ = conn_driver.run().await;
                    },
                    played,
                    &sender,
                    &request,
                    "file",
                    Some(&file_redirect),
                )
                .await;
                assert_eq!(
                    res.err().expect("file:// redirect must error").code(),
                    EGRESS_REFUSED.name
                );
                assert!(sent, "hop 1 was sent before 302 file:// refusal");
            };

            tokio::select! {
                biased;
                () = run_case => {}
                () = &mut engine => panic!("engine ended before test"),
            }
            store_owner.stop().await;
            drop(live);
            engine.await;
        });
    }

    /// `EngineRequests::without_cache_and_capture()` strips `mode: "record"`
    /// capture while preserving `mode: "replay"` restrictions so a
    /// loopback-mapped verification GET that redirects to a non-loopback host
    /// fails unsent with `response_not_recorded` instead of touching the live
    /// network (#4914).
    #[test]
    fn send_tracking_preserves_replay_restrictions_on_redirect_hops() {
        use std::net::{IpAddr, Ipv4Addr};
        use std::sync::Arc;

        use bytes::Bytes;
        use goodfetch_engine::dns::HostMapping;
        use goodfetch_engine::mask::Masks;
        use goodfetch_engine::response_cache::{
            CacheRequest, Caching, Capture, Capturing, ResponseHead, ResponseSource,
        };
        use goodfetch_engine::response_recording::Replayed;
        use goodfetch_protocol::run::RESPONSE_NOT_RECORDED;
        use goodfetch_sync::{AtomicBool, Ordering};
        use goodfetch_test_support::TestEnv;

        use super::send_tracking;

        #[derive(Debug)]
        struct NoopCapture;

        impl Capture for NoopCapture {
            fn capture(
                &self,
                _request: CacheRequest,
                _head: ResponseHead,
                _body: Bytes,
                _truncated: bool,
                _recorded_at: std::time::SystemTime,
            ) -> Capturing<'_> {
                Box::pin(async { 1_u64 })
            }

            fn mark_truncated(&self, _sequence: u64) {}
        }

        runtime().block_on(async {
            let env = TestEnv::new();
            let (live, mut engine) = crate::live_run::LiveRun::start(&env).await;
            let run_case = async {
                let resolve = Arc::new(
                    HostMapping::default()
                        .with("live.test", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
                );
                let replay_caching = Caching::of(
                    ResponseSource::default()
                        .recording(Arc::new(Replayed::empty(Masks::new())))
                        .resolve(resolve),
                    "test",
                    live.run.identity.id().clone(),
                    live.run.identity.clock(),
                );
                let record_caching = Caching::of(
                    ResponseSource::default().capturing(Arc::new(NoopCapture)),
                    "test",
                    live.run.identity.id().clone(),
                    live.run.identity.clock(),
                );

                // `mode: "record"` is detached so verification never double-records.
                let record_session = session_side().with_caching(record_caching);
                let record_held = hold_page(&PageId("page-rec".to_owned()), &record_session);
                let record_sender = record_held
                    .engine_requests()
                    .expect("engine requests")
                    .without_cache_and_capture();
                assert!(
                    record_sender.caching().is_none(),
                    "mode: record capture must be detached on verification"
                );

                // `mode: "replay"` is retained so non-loopback redirect hops stay replay-restricted.
                let replay_session = session_side().with_caching(replay_caching);
                let replay_held = hold_page(&PageId("page-replay".to_owned()), &replay_session);
                let replay_sender = replay_held
                    .engine_requests()
                    .expect("engine requests")
                    .without_cache_and_capture();
                assert!(!replay_sender.replays_url("http://live.test/doc"));
                assert!(replay_sender.replays_url("https://unrecorded.example/x"));

                // 1. Hop 1 loopback-mapped -> 302 to non-loopback unrecorded host -> fails unsent with `response_not_recorded`.
                let ((connection, conn_driver), mut played) = replay::connected();
                let driver = PageDriver::played(connection);
                let reading = driver.reading(None);
                let sent_any_hop = AtomicBool::new(false);
                let mut document_continued = false;
                let request = Request {
                    url: "http://live.test/doc",
                    method: None,
                    headers: None,
                    post_data: None,
                    max_redirects: 5,
                    option: "fetch.redirect.max",
                    limits: Limits::default(),
                    read: BodyRead::Whole,
                    placeholders: None,
                    observer: None,
                };
                let (res, (), ()) = tokio::join!(
                    async {
                        let out = send_tracking(
                            &driver,
                            &mut document_continued,
                            &replay_sender,
                            &request,
                            &sent_any_hop,
                            Some(driver.default_navigation_deadline()),
                        )
                        .await;
                        drop(driver);
                        out
                    },
                    async {
                        loop {
                            let cmd = played.command().await;
                            match cmd["method"].as_str().unwrap_or_default() {
                                "Page.navigate" => {
                                    played
                                        .send(&[
                                            replay::answer(
                                                &cmd,
                                                json!({ "frameId": replay::FRAME, "loaderId": "l-replay-hop" }),
                                            ),
                                            request_paused_event(
                                                "p-hop1",
                                                "n-replay-hop",
                                                "http://live.test/doc",
                                            ),
                                        ])
                                        .await;
                                }
                                "Fetch.continueRequest" => {
                                    match cmd["params"]["requestId"].as_str() {
                                        Some("p-hop1") => {
                                            let hop1 = ScriptedHop {
                                                url: "http://live.test/doc".to_owned(),
                                                status: 302,
                                                status_text: "Found",
                                                response_headers: vec![(
                                                    "Location",
                                                    "https://unrecorded.example/x".to_owned(),
                                                )],
                                                extra_info: ExtraInfo::Absent,
                                            };
                                            played
                                                .send(&[
                                                    replay::answer(&cmd, json!({})),
                                                    response_paused_event(
                                                        "p-hop1-resp",
                                                        "n-replay-hop",
                                                        &hop1,
                                                    ),
                                                ])
                                                .await;
                                        }
                                        Some("p-hop1-resp") => {
                                            played
                                                .send(&[
                                                    replay::answer(&cmd, json!({})),
                                                    request_paused_event(
                                                        "p-hop2",
                                                        "n-replay-hop",
                                                        "https://unrecorded.example/x",
                                                    ),
                                                ])
                                                .await;
                                        }
                                        Some("p-hop2") => {
                                            panic!(
                                                "non-loopback redirect hop must never be continued live"
                                            );
                                        }
                                        other => {
                                            panic!("unexpected Fetch.continueRequest id: {other:?}")
                                        }
                                    }
                                }
                                method => {
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                    if method == "Fetch.failRequest" {
                                        break;
                                    }
                                }
                            }
                        }
                        played.hold().await;
                    },
                    async {
                        let _ = tokio::join!(
                            async move {
                                let _ = conn_driver.run().await;
                            },
                            reading
                        );
                    },
                );
                assert_eq!(
                    res.err()
                        .expect("unrecorded redirect hop must fail")
                        .code(),
                    RESPONSE_NOT_RECORDED.name
                );
                assert!(
                    sent_any_hop.load(Ordering::Acquire),
                    "loopback hop 1 was sent before unrecorded hop 2 failed unsent"
                );

                // 2. Direct replay-restricted hop 1 fails unsent with `sent_any_hop == false`.
                let ((connection, conn_driver), mut played) = replay::connected();
                let driver = PageDriver::played(connection);
                let reading = driver.reading(None);
                let sent_any_hop = AtomicBool::new(false);
                let mut document_continued = false;
                let direct_req = Request {
                    url: "https://unrecorded.example/x",
                    ..request
                };
                let (res, (), ()) = tokio::join!(
                    async {
                        let out = send_tracking(
                            &driver,
                            &mut document_continued,
                            &replay_sender,
                            &direct_req,
                            &sent_any_hop,
                            Some(driver.default_navigation_deadline()),
                        )
                        .await;
                        drop(driver);
                        out
                    },
                    async {
                        loop {
                            let cmd = played.command().await;
                            match cmd["method"].as_str().unwrap_or_default() {
                                "Page.navigate" => {
                                    played
                                        .send(&[
                                            replay::answer(
                                                &cmd,
                                                json!({ "frameId": replay::FRAME, "loaderId": "l-direct-replay" }),
                                            ),
                                            request_paused_event(
                                                "p-direct",
                                                "n-direct-replay",
                                                "https://unrecorded.example/x",
                                            ),
                                        ])
                                        .await;
                                }
                                "Fetch.continueRequest" => {
                                    panic!("replay-restricted hop 1 must never continueRequest");
                                }
                                method => {
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                    if method == "Fetch.failRequest" {
                                        break;
                                    }
                                }
                            }
                        }
                        played.hold().await;
                    },
                    async {
                        let _ = tokio::join!(
                            async move {
                                let _ = conn_driver.run().await;
                            },
                            reading
                        );
                    },
                );
                assert_eq!(
                    res.err()
                        .expect("replay-restricted hop 1 must fail")
                        .code(),
                    RESPONSE_NOT_RECORDED.name
                );
                assert!(
                    !sent_any_hop.load(Ordering::Acquire),
                    "replay-restricted hop 1 must keep sent_any_hop == false"
                );
            };

            tokio::select! {
                biased;
                () = run_case => {}
                () = &mut engine => panic!("engine ended before test"),
            }
            drop(live);
            engine.await;
        });
    }
    /// `Load::admit_hop` rechecks `LeaseCheck` after awaiting a site Permit
    /// (both on hop 1 and on redirect hops) so an expired attempt never sends,
    /// and `send_tracking` honors the passed remaining navigation `Deadline`
    /// (#4914).
    #[test]
    fn send_tracking_rechecks_lease_mid_wait_and_honors_remaining_deadline() {
        use std::sync::Arc;
        use std::time::Duration;

        use goodfetch_engine::CallError;
        use goodfetch_engine::clock::Clock;
        use goodfetch_engine::deadline::Deadline;
        use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
        use goodfetch_protocol::connection::{CancelledBy, ClosedValue, DEADLINE_EXCEEDED};
        use goodfetch_protocol::settings::TIMEOUT_NAVIGATION;
        use goodfetch_sync::{AtomicBool, AtomicUsize, Ordering};

        use super::send_tracking;
        use crate::page_value::{
            Admission, DocumentJudgment, DocumentResponse, Navigation, NavigationGate, PageValue,
            Permit, Sending,
        };

        #[derive(Debug)]
        struct ToggleLease(Arc<AtomicBool>);

        impl LeaseCheck for ToggleLease {
            fn check(&self) -> Result<(), LeaseEnded> {
                if self.0.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(LeaseEnded::Released)
                }
            }

            fn withheld(&self, _ended: LeaseEnded, _method: &str) -> CallError {
                crate::errors::cancelled(CancelledBy::Client, ClosedValue::Page)
            }
        }

        #[derive(Debug)]
        struct EndLeaseOnAdmit {
            held: Arc<AtomicBool>,
            fail_on_call: usize,
            calls: AtomicUsize,
        }

        impl NavigationGate for EndLeaseOnAdmit {
            fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
                let n = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
                let held = Arc::clone(&self.held);
                let fail_on = self.fail_on_call;
                Box::pin(async move {
                    if n == fail_on {
                        held.store(false, Ordering::Release);
                    }
                    Ok(Permit::unlimited())
                })
            }

            fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
                Box::pin(async {})
            }

            fn judge_document<'a>(
                &'a self,
                _response: &'a DocumentResponse<'a>,
            ) -> DocumentJudgment<'a> {
                Box::pin(std::future::ready(Ok(())))
            }

            fn reads_document_body(&self) -> bool {
                false
            }
        }

        runtime().block_on(async {
            async fn run_lease_case(
                session: &crate::interception::SessionInterception,
                request: &Request<'_>,
                fail_on_call: usize,
                page_name: &str,
                redirect_hop1: bool,
            ) -> (Result<super::Fetched, CallError>, bool) {
                let held_flag = Arc::new(AtomicBool::new(true));
                let value = PageValue::new(
                    EndLeaseOnAdmit {
                        held: Arc::clone(&held_flag),
                        fail_on_call,
                        calls: AtomicUsize::new(0),
                    },
                    ToggleLease(held_flag),
                );
                let ((connection, conn_driver), mut played) = replay::connected();
                let driver = PageDriver::played(connection).with_value(value, Clock::system());
                let held = hold_page(&PageId(page_name.to_owned()), session);
                let sender = held.engine_requests().expect("engine requests");
                let reading = driver.reading(None);
                let sent_any_hop = AtomicBool::new(false);
                let mut document_continued = false;
                let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
                let (res, (), ()) = tokio::join!(
                    async {
                        let out = send_tracking(
                            &driver,
                            &mut document_continued,
                            &sender,
                            request,
                            &sent_any_hop,
                            Some(driver.default_navigation_deadline()),
                        )
                        .await;
                        drop(driver);
                        let _ = done_tx.send(());
                        out
                    },
                    async {
                        loop {
                            let cmd = tokio::select! {
                                biased;
                                _ = &mut done_rx => break,
                                cmd = played.command() => cmd,
                            };
                            match cmd["method"].as_str().unwrap_or_default() {
                                "Page.navigate" => {
                                    played
                                        .send(&[
                                            replay::answer(
                                                &cmd,
                                                json!({ "frameId": replay::FRAME, "loaderId": "l-lease" }),
                                            ),
                                            request_paused_event(
                                                "p-lease-1",
                                                "n-lease",
                                                "https://site.test/leased",
                                            ),
                                        ])
                                        .await;
                                }
                                "Fetch.continueRequest" => {
                                    match (redirect_hop1, cmd["params"]["requestId"].as_str()) {
                                        (true, Some("p-lease-1")) => {
                                            let hop1 = ScriptedHop {
                                                url: "https://site.test/leased".to_owned(),
                                                status: 302,
                                                status_text: "Found",
                                                response_headers: vec![(
                                                    "Location",
                                                    "https://site.test/hop2".to_owned(),
                                                )],
                                                extra_info: ExtraInfo::Absent,
                                            };
                                            played
                                                .send(&[
                                                    replay::answer(&cmd, json!({})),
                                                    response_paused_event(
                                                        "p-lease-1r",
                                                        "n-lease",
                                                        &hop1,
                                                    ),
                                                ])
                                                .await;
                                        }
                                        (true, Some("p-lease-1r")) => {
                                            played
                                                .send(&[
                                                    replay::answer(&cmd, json!({})),
                                                    request_paused_event(
                                                        "p-lease-2",
                                                        "n-lease",
                                                        "https://site.test/hop2",
                                                    ),
                                                ])
                                                .await;
                                        }
                                        _ => {
                                            panic!(
                                                "expired lease must never continueRequest: {cmd}"
                                            );
                                        }
                                    }
                                }
                                _ => {
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                            }
                        }
                        played.hold().await;
                    },
                    async {
                        let _ = tokio::join!(
                            async move {
                                let _ = conn_driver.run().await;
                            },
                            reading
                        );
                    },
                );
                (res, sent_any_hop.load(Ordering::Acquire))
            }

            let session = session_side();
            let request = Request {
                url: "https://site.test/leased",
                method: None,
                headers: None,
                post_data: None,
                max_redirects: 5,
                option: "fetch.redirect.max",
                limits: Limits::default(),
                read: BodyRead::Whole,
                placeholders: None,
                observer: None,
            };

            // 1. Lease expires while awaiting hop 1 permit -> `call_cancelled`, 0 sends (`sent_any_hop == false`).
            let (res, sent) = run_lease_case(&session, &request, 1, "page-lease-hop1", false).await;
            assert_eq!(
                res.err().expect("expired lease must fail").code(),
                goodfetch_protocol::connection::CALL_CANCELLED.name
            );
            assert!(
                !sent,
                "mid-wait lease expiry on hop 1 must leave sent_any_hop == false"
            );

            // 2. Lease expires while awaiting redirect hop 2 permit -> hop 2 never continues.
            let (res, sent) = run_lease_case(&session, &request, 2, "page-lease-hop2", true).await;
            assert_eq!(
                res.err().expect("expired lease on hop 2 must fail").code(),
                goodfetch_protocol::connection::CALL_CANCELLED.name
            );
            assert!(sent);

            // 3. Exhausted remaining navigation deadline fails BEFORE sending (`sent_any_hop == false`).
            let ((connection, conn_driver), played) = replay::connected();
            let driver = PageDriver::played(connection);
            let held = hold_page(&PageId("page-expired-dl".to_owned()), &session);
            let sender = held.engine_requests().expect("engine requests");
            let reading = driver.reading(None);
            let sent_any_hop = AtomicBool::new(false);
            let mut document_continued = false;
            let short_deadline =
                Deadline::argument(&TIMEOUT_NAVIGATION, 50).expect("valid 50ms deadline");
            let (res, (), ()) = tokio::join!(
                async {
                    let spent_driver = driver.having_spent(Duration::from_millis(50));
                    let out = send_tracking(
                        &spent_driver,
                        &mut document_continued,
                        &sender,
                        &request,
                        &sent_any_hop,
                        Some(&short_deadline),
                    )
                    .await;
                    drop(spent_driver);
                    drop(driver);
                    out
                },
                async {
                    played.hold().await;
                },
                async {
                    let _ = tokio::join!(
                        async move {
                            let _ = conn_driver.run().await;
                        },
                        reading
                    );
                },
            );
            let err = res.err().expect("exhausted deadline must fail immediately");
            assert_eq!(err.code(), DEADLINE_EXCEEDED.name);
            assert!(
                !sent_any_hop.load(Ordering::Acquire),
                "exhausted deadline must fail before sending"
            );
            assert_eq!(
                err.details()
                    .and_then(|d| d.get("limit"))
                    .and_then(|l| l.get("value"))
                    .and_then(Value::as_u64),
                Some(50)
            );

            // 4. Lease ends in the synchronous window between `admit_hop`'s final
            //    `check_lease` and `continue_request`: `NotTaken(Failure::Withheld)`
            //    must surface `call_cancelled` immediately instead of hanging until deadline.
            {
                #[derive(Debug)]
                struct CountdownLease {
                armed: Arc<AtomicBool>,
                remaining_after_admit: AtomicUsize,
            }

            impl LeaseCheck for CountdownLease {
                fn check(&self) -> Result<(), LeaseEnded> {
                    if !self.armed.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    if self
                        .remaining_after_admit
                        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                        .is_ok()
                    {
                        Ok(())
                    } else {
                        Err(LeaseEnded::Released)
                    }
                }

                fn withheld(&self, _ended: LeaseEnded, _method: &str) -> CallError {
                    crate::errors::cancelled(CancelledBy::Client, ClosedValue::Page)
                }
            }

            #[derive(Debug)]
            struct ArmCountdownOnAdmit(Arc<AtomicBool>);

            impl NavigationGate for ArmCountdownOnAdmit {
                fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
                    self.0.store(true, Ordering::Release);
                    Box::pin(async { Ok(Permit::unlimited()) })
                }

                fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
                    Box::pin(async {})
                }

                fn judge_document<'a>(
                    &'a self,
                    _response: &'a DocumentResponse<'a>,
                ) -> DocumentJudgment<'a> {
                    Box::pin(std::future::ready(Ok(())))
                }

                fn reads_document_body(&self) -> bool {
                    false
                }
            }

            // After `admit` arms the countdown, the 2 remaining `admit_hop` `check_lease`
            // calls pass; the next check inside `Fetch.continueRequest` withholds the
            // CDP command unsent (`NotTaken(Failure::Withheld)`).
            let armed = Arc::new(AtomicBool::new(false));
            let ((connection, conn_driver), mut played) = replay::connected();
            let driver = PageDriver::played(connection).with_value(
                PageValue::new(
                    ArmCountdownOnAdmit(Arc::clone(&armed)),
                    CountdownLease {
                        armed,
                        remaining_after_admit: AtomicUsize::new(2),
                    },
                ),
                Clock::system(),
            );
            let held = hold_page(&PageId("page-withheld-continue".to_owned()), &session);
            let sender = held.engine_requests().expect("engine requests");
            let reading = driver.reading(None);
            let sent_any_hop = AtomicBool::new(false);
            let mut document_continued = false;
            let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
            let (res, (), ()) = tokio::join!(
                async {
                    let out = tokio::time::timeout(
                        Duration::from_secs(5),
                        send_tracking(
                            &driver,
                            &mut document_continued,
                            &sender,
                            &request,
                            &sent_any_hop,
                            Some(driver.default_navigation_deadline()),
                        ),
                    )
                    .await
                    .expect("withheld continue_request must not hang until deadline");
                    let _ = done_tx.send(());
                    drop(driver);
                    out
                },
                async {
                    loop {
                        let cmd = tokio::select! {
                            biased;
                            _ = &mut done_rx => break,
                            cmd = played.command() => cmd,
                        };
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.navigate" => {
                                played
                                    .send(&[
                                        replay::answer(
                                            &cmd,
                                            json!({
                                                "frameId": replay::FRAME,
                                                "loaderId": "l-withheld",
                                            }),
                                        ),
                                        request_paused_event("p-withheld", "n-withheld", request.url),
                                    ])
                                    .await;
                            }
                            "Fetch.continueRequest" => {
                                panic!("withheld continue_request must never leave for CDP: {cmd}");
                            }
                            _ => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                        }
                    }
                    played.hold().await;
                },
                async {
                    let _ = tokio::join!(
                        async move {
                            let _ = conn_driver.run().await;
                        },
                        reading
                    );
                },
            );
            assert_eq!(
                res.err().expect("withheld continue_request must fail").code(),
                goodfetch_protocol::connection::CALL_CANCELLED.name
            );
                assert!(
                    !sent_any_hop.load(Ordering::Acquire),
                    "withheld continue_request must leave sent_any_hop == false"
                );
            }
        });
    }

    /// Withheld `Fetch.authRequired` in `HopFollower::authenticate` settles via
    /// unleased `Fetch.continueWithAuth(CancelAuth)`, skips `driver.sent()`,
    /// and surfaces the lease error; `PendingBody::finish_event`
    /// (`continue_request`, `fail`, `AuthRequired`) and `PendingBody::abort`
    /// settle every paused request/auth challenge unleased on `EndedLease`
    /// (#761, #775, ADR 0089).
    #[test]
    fn browser_fetch_withheld_auth_and_pending_body_settle_unleased() {
        use std::sync::Arc;
        use std::time::Duration;

        use goodfetch_engine::CallError;
        use goodfetch_engine::clock::Clock;
        use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
        use goodfetch_protocol::connection::{CancelledBy, ClosedValue};

        use super::{NetworkLoad, PendingBody, send_tracking};
        use crate::cdp::{AuthChallenge, CdpPage, HopEvent, PausedRequest};
        use crate::page_value::{
            Admission, DocumentJudgment, DocumentResponse, Navigation, NavigationGate, PageValue,
            Permit, Sending,
        };
        use crate::sync::{AtomicBool, AtomicUsize, Ordering};

        #[derive(Debug)]
        struct ToggleLease(Arc<AtomicBool>);

        impl LeaseCheck for ToggleLease {
            fn check(&self) -> Result<(), LeaseEnded> {
                if self.0.load(Ordering::Acquire) {
                    Err(LeaseEnded::Lost)
                } else {
                    Ok(())
                }
            }

            fn withheld(&self, _ended: LeaseEnded, _method: &str) -> CallError {
                crate::errors::cancelled(CancelledBy::Client, ClosedValue::Page)
            }
        }

        #[derive(Debug)]
        struct CountingGate(Arc<AtomicUsize>);

        impl NavigationGate for CountingGate {
            fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
                Box::pin(async { Ok(Permit::unlimited()) })
            }

            fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {})
            }

            fn judge_document<'a>(
                &'a self,
                _response: &'a DocumentResponse<'a>,
            ) -> DocumentJudgment<'a> {
                Box::pin(std::future::ready(Ok(())))
            }

            fn reads_document_body(&self) -> bool {
                false
            }
        }

        runtime().block_on(async {
            // Part 1: `HopFollower::authenticate` when lease ends after initial continue_request
            // and before `Fetch.authRequired` arrives.
            let ended = Arc::new(AtomicBool::new(false));
            let sent_calls = Arc::new(AtomicUsize::new(0));
            let ((connection, conn_driver), mut played) = replay::connected();
            let driver = PageDriver::played(connection).with_value(
                PageValue::new(
                    CountingGate(Arc::clone(&sent_calls)),
                    ToggleLease(Arc::clone(&ended)),
                ),
                Clock::system(),
            );
            let session = session_side();
            let held = hold_page(&PageId("page-bf-auth-ended".to_owned()), &session);
            let sender = held.engine_requests().expect("engine requests");
            let request = Request {
                url: "https://site.test/auth-withheld",
                method: None,
                headers: None,
                post_data: None,
                max_redirects: 5,
                option: "fetch.redirect.max",
                limits: Limits::default(),
                read: BodyRead::Whole,
                placeholders: None,
                observer: None,
            };
            let reading = driver.reading(None);
            let sent_any_hop = AtomicBool::new(false);
            let mut document_continued = false;
            let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();

            let (res, auth_cmd, ()) = tokio::join!(
                async {
                    let out = tokio::time::timeout(
                        Duration::from_secs(5),
                        send_tracking(
                            &driver,
                            &mut document_continued,
                            &sender,
                            &request,
                            &sent_any_hop,
                            Some(driver.default_navigation_deadline()),
                        ),
                    )
                    .await
                    .expect("withheld auth must not hang");
                    let _ = done_tx.send(());
                    drop(driver);
                    out
                },
                async {
                    let mut auth_reply_cmd = None;
                    loop {
                        let cmd = tokio::select! {
                            biased;
                            _ = &mut done_rx => break,
                            cmd = played.command() => cmd,
                        };
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.navigate" => {
                                played
                                    .send(&[
                                        replay::answer(
                                            &cmd,
                                            json!({
                                                "frameId": replay::FRAME,
                                                "loaderId": "l-auth",
                                            }),
                                        ),
                                        request_paused_event("p-auth", "n-auth", request.url),
                                    ])
                                    .await;
                            }
                            "Fetch.continueRequest" => {
                                // End lease BEFORE delivering `Fetch.authRequired`.
                                ended.store(true, Ordering::Release);
                                played
                                    .send(&[
                                        replay::answer(&cmd, json!({})),
                                        replay::event(
                                            "Fetch.authRequired",
                                            json!({
                                                "requestId": "p-auth",
                                                "request": {
                                                    "url": request.url,
                                                    "method": "GET",
                                                    "headers": {},
                                                    "initialPriority": "VeryHigh",
                                                    "referrerPolicy": "no-referrer",
                                                },
                                                "frameId": replay::FRAME,
                                                "resourceType": "Document",
                                                "authChallenge": {
                                                    "source": "Server",
                                                    "origin": "https://site.test",
                                                    "scheme": "Basic",
                                                    "realm": "Secret",
                                                },
                                            }),
                                        ),
                                    ])
                                    .await;
                            }
                            "Fetch.continueWithAuth" => {
                                auth_reply_cmd = Some(cmd.clone());
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                        }
                    }
                    played.hold().await;
                    auth_reply_cmd
                },
                async {
                    let _ = tokio::join!(
                        async move {
                            let _ = conn_driver.run().await;
                        },
                        reading
                    );
                },
            );

            let err = res
                .err()
                .expect("withheld Fetch.authRequired must surface lease error");
            assert_eq!(
                err.code(),
                goodfetch_protocol::connection::CALL_CANCELLED.name
            );
            let auth_cmd = auth_cmd.expect("must send unleased Fetch.continueWithAuth");
            assert_eq!(auth_cmd["params"]["requestId"], json!("p-auth"));
            assert_eq!(
                auth_cmd["params"]["authChallengeResponse"]["response"],
                json!("CancelAuth")
            );
            // `driver.sent()` ran once for the initial hop before lease ended, NEVER again for auth.
            assert_eq!(sent_calls.load(Ordering::SeqCst), 1);

            // Part 2: `PendingBody::finish_event` (`continue_request`, `fail`, `AuthRequired`)
            // and `PendingBody::abort` settle unleased under EndedLease.
            let ((connection2, conn_driver2), mut played2) = replay::connected();
            let driver2 = PageDriver::played(connection2).with_value(
                PageValue::new(
                    CountingGate(Arc::new(AtomicUsize::new(0))),
                    ToggleLease(Arc::new(AtomicBool::new(true))),
                ),
                Clock::system(),
            );
            let page2 = CdpPage::of(&driver2);
            let main_paused = PausedRequest::of(
                serde_json::from_value(json!({
                    "requestId": "head-paused",
                    "networkId": "net-head",
                    "frameId": replay::FRAME,
                    "resourceType": "Document",
                    "request": {
                        "url": "https://site.test/head",
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "VeryHigh",
                        "referrerPolicy": "no-referrer"
                    },
                    "responseStatusCode": 200,
                    "responseStatusText": "OK",
                    "responseHeaders": []
                }))
                .expect("valid paused request"),
            );
            let failed_resp_same_net = PausedRequest::of(
                serde_json::from_value(json!({
                    "requestId": "same-net-fail-resp",
                    "networkId": "net-head",
                    "frameId": replay::FRAME,
                    "resourceType": "Document",
                    "request": {
                        "url": "https://site.test/head",
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "VeryHigh",
                        "referrerPolicy": "no-referrer"
                    },
                    "responseErrorReason": "ConnectionReset"
                }))
                .expect("valid failed-response pause"),
            );
            let other_subresource = PausedRequest::of(
                serde_json::from_value(json!({
                    "requestId": "other-sub",
                    "networkId": "net-other",
                    "frameId": replay::FRAME,
                    "resourceType": "Image",
                    "request": {
                        "url": "https://site.test/img.png",
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "Low",
                        "referrerPolicy": "no-referrer"
                    }
                }))
                .expect("valid subresource pause"),
            );
            let late_auth = AuthChallenge::of(
                serde_json::from_value(json!({
                    "requestId": "late-auth-id",
                    "request": {
                        "url": "https://site.test/head",
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "VeryHigh",
                        "referrerPolicy": "no-referrer"
                    },
                    "frameId": replay::FRAME,
                    "resourceType": "Document",
                    "authChallenge": {
                        "source": "Server",
                        "origin": "https://site.test",
                        "scheme": "Basic",
                        "realm": "Late"
                    }
                }))
                .expect("valid auth challenge"),
            );
            let main_network_id = main_paused.network_id().cloned();
            let mut pending_body = PendingBody {
                events: page2.hop_events(),
                paused: main_paused,
                network: NetworkLoad {
                    id: main_network_id,
                    ..NetworkLoad::default()
                },
                request_url: "https://site.test/head".to_owned(),
                method: Some("GET".to_owned()),
                limits: Limits::default(),
                caching: None,
            };

            let ((), seen_cmds, ()) = tokio::join!(
                async {
                    assert!(
                        pending_body
                            .finish_event(&driver2, &page2, HopEvent::Paused(failed_resp_same_net))
                            .await
                            .is_none()
                    );
                    assert!(
                        pending_body
                            .finish_event(&driver2, &page2, HopEvent::Paused(other_subresource))
                            .await
                            .is_none()
                    );
                    assert!(
                        pending_body
                            .finish_event(&driver2, &page2, HopEvent::AuthRequired(late_auth))
                            .await
                            .is_none()
                    );
                    pending_body.abort(&driver2).await;
                    drop(driver2);
                },
                async {
                    let mut cmds = Vec::new();
                    for _ in 0..4 {
                        let cmd = tokio::time::timeout(Duration::from_secs(2), played2.command())
                            .await
                            .expect("expected 4 unleased settlement commands");
                        cmds.push((cmd["method"].clone(), cmd["params"].clone()));
                        played2.send(&[replay::answer(&cmd, json!({}))]).await;
                    }
                    drop(played2);
                    cmds
                },
                async {
                    let _ = conn_driver2.run().await;
                },
            );

            assert_eq!(
                seen_cmds,
                vec![
                    (
                        json!("Fetch.failRequest"),
                        json!({ "requestId": "same-net-fail-resp", "errorReason": "Aborted" }),
                    ),
                    (
                        json!("Fetch.failRequest"),
                        json!({ "requestId": "other-sub", "errorReason": "BlockedByClient" }),
                    ),
                    (
                        json!("Fetch.continueWithAuth"),
                        json!({
                            "requestId": "late-auth-id",
                            "authChallengeResponse": { "response": "CancelAuth" },
                        }),
                    ),
                    (
                        json!("Fetch.failRequest"),
                        json!({ "requestId": "head-paused", "errorReason": "Aborted" }),
                    ),
                ],
                "every PendingBody branch must settle unleased on EndedLease with zero continueRequest"
            );
        });
    }
}
