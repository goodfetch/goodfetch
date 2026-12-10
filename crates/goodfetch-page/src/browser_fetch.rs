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

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_counted_work::Row;
use goodfetch_engine::net_error::NetError;
use goodfetch_engine::response_cache::{CacheRequest, Caching, ResponseHead, Source};
use goodfetch_engine::response_limits::{BodyFailure, Decoding, Limits};
use goodfetch_engine::response_recording::not_recorded_error;
use goodfetch_engine::{CallError, named};
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::page::route::AbortReason;
use goodfetch_protocol::page::{
    PageResponse, RedirectLimit, TOO_MANY_REDIRECTS, TooManyRedirectsDetails,
};

use crate::cdp::driver::PageDriver;
use crate::cdp::driver::cdp_response::{
    bodiless, coded, cut_after_sent_on, cut_though_finished, declared_length, encoded_bytes,
    redirects, short_of_declared,
};
use crate::cdp::{
    AuthChallenge, CdpPage, ContinueRequest, Header, HopEvent, HopEvents, NetworkId, NotTaken,
    PausedId, PausedRequest, ResponseBody, durable_body_cap,
};
use crate::errors::{gate_refused, network_error};
use crate::interception::{EngineRequest, EngineRequests, Overrides, authentication};
use crate::page_value::{Navigation, NavigationKind, Permit};
use crate::paused_body::{declared_within_limits, streamed};
use crate::placeholders::Placeholders;

/// Next step after a 3xx redirect during recording replay.
enum ReplayStep {
    Redirect(url::Url),
    Stop(Fetched),
}

fn replay_headers(paused: &PausedRequest, command: &ContinueRequest) -> Vec<(String, String)> {
    match &command.headers {
        Some(sent) => sent
            .iter()
            .map(|header| (header.name.clone(), header.value.clone()))
            .collect(),
        None => paused
            .headers()
            .iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
    }
}

fn replay_body(
    paused: &PausedRequest,
    command: &ContinueRequest,
    url: &str,
) -> Result<Vec<u8>, CallError> {
    match &command.post_data {
        Some(encoded) => BASE64
            .decode(encoded.as_bytes())
            .map_err(|_| network_error(url, "net::ERR_FAILED")),
        None if paused.has_body() => Ok(paused.body().unwrap_or_default()),
        None => Ok(Vec::new()),
    }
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
    /// Wire response header bytes reported on `Network.responseReceived`.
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

/// `response`, whose body broke off after `bytes`, decoded.
fn cut(response: PageResponse, bytes: &[u8]) -> Fetched {
    let body = cut_body(&response, bytes);
    Fetched { response, body }
}

/// `response`, whose body broke off after `received` decoded bytes.
fn cut_count(response: PageResponse, received: u64) -> Fetched {
    let body = cut_body_bytes(&response, received);
    Fetched { response, body }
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
    paused: Option<PausedRequest>,
    response: PageResponse,
    raw_headers: Vec<(String, String)>,
    network_id: Option<NetworkId>,
    chain: Vec<String>,
    request_url: String,
    method: Option<String>,
    limits: Limits,
    relay_mark: Option<u64>,
    from_the_network: bool,
    header_encoded: u64,
    received_decoded: u64,
    recording_request: Option<CacheRequest>,
    caching: Option<Arc<Caching>>,
}

impl PendingBody {
    /// Whether `network_id` names this load.
    fn ours(&self, network_id: &str) -> bool {
        self.network_id.as_ref().map(NetworkId::as_str) == Some(network_id)
    }

    /// The paused request's ID, while the response is still paused unread.
    pub(crate) fn paused_id(&self) -> Option<&PausedId> {
        self.paused.as_ref().map(PausedRequest::id)
    }

    /// Continues the paused response without draining its `Fetch` body pipe
    /// first, waits for Chromium's network completion, and reads the raw
    /// decoded body via `Network.getResponseBody` on `LoadingFinished` (#4467).
    pub(crate) async fn read(
        mut self,
        driver: &PageDriver,
        document_continued: &mut bool,
    ) -> Result<Body, CallError> {
        let Some(paused) = self.paused.take() else {
            return Err(network_error(
                &self.request_url,
                "the browser closed the request's page",
            ));
        };
        let page = CdpPage::of(driver);
        let headers = inline_text_headers(&paused);
        match page.continue_response_with(&paused, headers).await {
            Ok(()) => {
                *document_continued = true;
            }
            Err(failure) => {
                tracing::debug!(%failure, "the response went before it was sent on");
            }
        }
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
                if other.network_id() == self.network_id.as_ref()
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
            HopEvent::ResponseReceived {
                network_id,
                from_the_network,
                header_encoded,
            } => {
                if self.ours(&network_id) {
                    self.from_the_network = from_the_network;
                    self.header_encoded = header_encoded;
                }
                None
            }
            HopEvent::DataReceived {
                network_id,
                data_length,
            } => {
                if self.ours(&network_id) {
                    self.received_decoded = self.received_decoded.saturating_add(data_length);
                    if self.received_decoded > self.limits.max_body_size {
                        went(page.stop_loading().await);
                        return Some(Err(self.limits.past_the_size(&self.response.url).error()));
                    }
                }
                None
            }
            HopEvent::LoadingFinished {
                network_id,
                encoded,
            } if self.ours(&network_id) => {
                Some(self.finish_loading(page, &network_id, encoded).await)
            }
            HopEvent::LoadingFailed(failed) if self.ours(failed.network_id()) => {
                let network_id = failed.network_id().to_owned();
                let error = failed.error();
                Some(self.finish_failed(driver, page, &network_id, &error).await)
            }
            HopEvent::AuthRequired(_)
            | HopEvent::LoadingFinished { .. }
            | HopEvent::LoadingFailed(_) => None,
        }
    }

    /// Reads and verifies the completed body after `Network.loadingFinished`.
    async fn finish_loading(
        &mut self,
        page: &CdpPage,
        network_id: &str,
        encoded: f64,
    ) -> Result<Body, CallError> {
        let raw_headers = std::mem::take(&mut self.raw_headers);
        let is_cut = cut_though_finished(
            self.method.as_deref(),
            self.response.status,
            self.from_the_network,
            encoded,
        );
        if is_cut {
            let (partial, received) = read_cut_body(
                page,
                network_id,
                &self.response,
                &self.limits,
                self.received_decoded,
                false,
            )
            .await?;
            record_hop(
                self.caching.as_ref(),
                None,
                &mut self.recording_request,
                self.response.status,
                raw_headers,
                &partial,
                true,
            )
            .await;
            return Ok(cut_body_bytes(&self.response, received));
        }
        let bytes = read_finished_body(
            page,
            network_id,
            self.method.as_deref(),
            &self.response,
            &self.limits,
            FinishedBytes {
                received_decoded: self.received_decoded,
                encoded,
                header_encoded: self.header_encoded,
            },
        )
        .await?;
        record_hop(
            self.caching.as_ref(),
            None,
            &mut self.recording_request,
            self.response.status,
            raw_headers,
            &bytes,
            false,
        )
        .await;
        within_limits(&self.limits, &self.response, &bytes, encoded).map(|()| Body::Whole(bytes))
    }

    /// Classifies `Network.loadingFailed` after `Fetch.continueResponse`.
    async fn finish_failed(
        &mut self,
        driver: &PageDriver,
        page: &CdpPage,
        network_id: &str,
        error: &NetError,
    ) -> Result<Body, CallError> {
        let raw_headers = std::mem::take(&mut self.raw_headers);
        if *error == NetError::Aborted && bodiless(self.method.as_deref(), self.response.status) {
            record_hop(
                self.caching.as_ref(),
                None,
                &mut self.recording_request,
                self.response.status,
                raw_headers,
                &[],
                false,
            )
            .await;
            return Ok(Body::Whole(Vec::new()));
        }
        if cut_after_sent_on(error) {
            let (partial, received) = read_cut_body(
                page,
                network_id,
                &self.response,
                &self.limits,
                self.received_decoded,
                *error == NetError::Aborted,
            )
            .await?;
            record_hop(
                self.caching.as_ref(),
                None,
                &mut self.recording_request,
                self.response.status,
                raw_headers,
                &partial,
                true,
            )
            .await;
            return Ok(cut_body_bytes(&self.response, received));
        }
        Err(translate_network_failure(
            driver,
            &self.chain,
            &self.request_url,
            self.relay_mark,
            error,
        ))
    }

    /// Fails the paused response unread on `driver`.
    pub(crate) async fn abort(mut self, driver: &PageDriver) {
        if let Some(paused) = self.paused.take() {
            went(
                CdpPage::of(driver)
                    .fail(paused.id(), AbortReason::Aborted)
                    .await,
            );
        }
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
    let outcome = Load::new((driver, &page, document_continued), sender, request, true)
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
                raw_headers,
                network_id,
                chain,
                relay_mark,
                from_the_network,
                header_encoded,
                recording_request,
            } = *head;
            let forwarded = is_forwarded(driver, &response);
            let pending = Box::new(PendingBody {
                events,
                paused: Some(paused),
                response: response.clone(),
                raw_headers,
                network_id,
                chain,
                request_url: request.url.to_owned(),
                method: request.method.map(str::to_owned),
                limits: request.limits,
                relay_mark,
                from_the_network,
                header_encoded,
                received_decoded: 0,
                recording_request,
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
    let page = CdpPage::of(driver);
    let mut events = page.hop_events();
    page.isolate_opening(request.limits.max_body_size).await?;
    // A wait for the navigation gate's permits counts against no timeout.
    let outcome = driver
        .within_navigation_deadline(
            WaitedFor::RESPONSE,
            Load::new((driver, &page, document_continued), sender, request, false)
                .follow(&mut events),
        )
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
    raw_headers: Vec<(String, String)>,
    network_id: Option<NetworkId>,
    chain: Vec<String>,
    relay_mark: Option<u64>,
    from_the_network: bool,
    header_encoded: u64,
    recording_request: Option<CacheRequest>,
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
    /// The browser's ID of the load, once its first hop paused.
    network_id: Option<NetworkId>,
    /// The URL of each hop, the first included.
    chain: Vec<String>,
    /// Whether the Session's proxy was asked for its credentials already.
    authenticated_proxy: bool,
    authenticated_server: bool,
    /// Where the Session's egress relay's refusals stood as the load
    /// began, if it has a relay.
    relay_mark: Option<u64>,
    /// The response, once it arrived and was continued onto the page.
    answered: Option<PageResponse>,
    /// Whether the page was handed the response from the network, not
    /// from the cache: so until the browser says otherwise.
    from_the_network: bool,
    /// Wire header bytes reported on `Network.responseReceived` for the active
    /// response, subtracted from `Network.loadingFinished.encodedDataLength`.
    header_encoded: u64,
    /// Decoded bytes observed via `Network.dataReceived` for the active response.
    received_decoded: u64,
    /// The permit the page's navigation gate gave the hop under way, held
    /// until its response arrives.
    permit: Option<Permit>,
    /// The outgoing hop request being sent, kept for `mode: "record"` capture.
    recording_request: Option<CacheRequest>,
    /// Raw response header list of `answered`, for `mode: "record"` capture.
    recording_headers: Vec<(String, String)>,
    /// Monotonic send instant of the active hop for `NavigationGate::answered`
    /// (#1621).
    sent_at: Option<tokio::time::Instant>,
}

impl<'a> Load<'a> {
    fn new(
        (driver, page, document_continued): (&'a PageDriver, &'a CdpPage, &'a mut bool),
        sender: &'a EngineRequests,
        request: &'a Request<'a>,
        pause_at_head: bool,
    ) -> Self {
        Self {
            driver,
            page,
            document_continued,
            sender,
            request,
            head_stop: if pause_at_head {
                HeadStop::AtHead
            } else {
                HeadStop::Whole
            },
            network_id: None,
            chain: Vec::new(),
            authenticated_proxy: false,
            authenticated_server: false,
            relay_mark: driver.relay().map(crate::egress_relay::EgressRelay::mark),
            answered: None,
            from_the_network: true,
            header_encoded: 0,
            received_decoded: 0,
            permit: None,
            recording_request: None,
            recording_headers: Vec::new(),
            sent_at: None,
        }
    }

    /// Starts the load and follows it through `events` until its body ended
    /// (or its response head arrived when `pause_at_head` is set).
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
                        // one to a URL the browser refuses, pauses nothing.
                        Ok(Some(error)) if self.network_id.is_none() => {
                            return Err(network_error(self.request.url, error.name()));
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
            HopEvent::ResponseReceived {
                network_id,
                from_the_network,
                header_encoded,
            } => {
                if self.ours(&network_id) {
                    self.from_the_network = from_the_network;
                    self.header_encoded = header_encoded;
                }
                None
            }
            HopEvent::DataReceived {
                network_id,
                data_length,
            } => {
                if self.ours(&network_id)
                    && let Some(response) = self.answered.as_ref()
                {
                    self.received_decoded = self.received_decoded.saturating_add(data_length);
                    if self.received_decoded > self.request.limits.max_body_size {
                        went(self.page.stop_loading().await);
                        return Some(Err(self
                            .request
                            .limits
                            .past_the_size(&response.url)
                            .error()));
                    }
                }
                None
            }
            HopEvent::LoadingFinished {
                network_id,
                encoded,
            } => {
                if !self.ours(&network_id) {
                    return None;
                }
                let response = self.answered.take()?;
                Some(self.loading_finished(&network_id, response, encoded).await)
            }
            HopEvent::LoadingFailed(failed) if self.ours(failed.network_id()) => {
                let network_id = failed.network_id().to_owned();
                let error = failed.error();
                Some(
                    self.failed(&network_id, &error)
                        .await
                        .map(FollowOutcome::Ready),
                )
            }
            HopEvent::LoadingFailed(_) => None,
        }
    }

    /// Whether `network_id` names the load.
    fn ours(&self, network_id: &str) -> bool {
        self.network_id.as_ref().map(NetworkId::as_str) == Some(network_id)
    }

    /// Reads and verifies the completed body after `Network.loadingFinished`.
    async fn loading_finished(
        &mut self,
        network_id: &str,
        response: PageResponse,
        encoded: f64,
    ) -> Result<FollowOutcome, CallError> {
        let raw_headers = std::mem::take(&mut self.recording_headers);
        let is_cut = cut_though_finished(
            self.request.method,
            response.status,
            self.from_the_network,
            encoded,
        );
        if is_cut {
            let (partial, received) = read_cut_body(
                self.page,
                network_id,
                &response,
                &self.request.limits,
                self.received_decoded,
                false,
            )
            .await?;
            self.record_hop(response.status, raw_headers, &partial, true)
                .await;
            return Ok(FollowOutcome::Ready(cut_count(response, received)));
        }
        let bytes = read_finished_body(
            self.page,
            network_id,
            self.request.method,
            &response,
            &self.request.limits,
            FinishedBytes {
                received_decoded: self.received_decoded,
                encoded,
                header_encoded: self.header_encoded,
            },
        )
        .await?;
        self.record_hop(response.status, raw_headers, &bytes, false)
            .await;
        within_limits(&self.request.limits, &response, &bytes, encoded).map(|()| {
            FollowOutcome::Ready(Fetched {
                response,
                body: Body::Whole(bytes),
            })
        })
    }

    /// Acts on a paused request or response; answers the outcome once the
    /// load ends there.
    async fn paused(&mut self, paused: PausedRequest) -> Option<Result<FollowOutcome, CallError>> {
        self.driver.work().count(Row::HopPauses);
        let load = paused.loads_document()
            && paused.frame() == self.driver.main_frame()
            && (self.network_id.is_none() || paused.network_id() == self.network_id.as_ref());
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
        let first = self.network_id.is_none();
        let overrides = if first {
            self.network_id = paused.network_id().cloned();
            self.overrides(&paused)
        } else {
            Overrides::default()
        };
        let url = overrides
            .url
            .clone()
            .unwrap_or_else(|| paused.url().to_owned());
        self.chain.push(url.clone());
        let carries_body = if first {
            self.request.post_data.is_some()
        } else {
            paused.has_body()
        };
        // A hop outside the Secret placeholders' bound domains, or on a
        // browser other code may read or an invalid-certificate exception,
        // goes nowhere, whatever the other steps would say of it.
        if let Some(placeholders) = self.request.placeholders
            && let Err(refused) = placeholders.admit_driver(self.driver, &url, carries_body)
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
        match self.sender.send_on(&request, &overrides) {
            Ok(mut command) => {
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
                match self.driver.admit(&navigation).await {
                    Ok(permit) => self.permit = permit,
                    Err(refusal) => {
                        self.fail(paused.id(), AbortReason::Aborted).await;
                        return Some(Err(gate_refused(&navigation.url, &refusal)));
                    }
                }
                // Step 7: the Secret placeholders' values, at a hop
                // admitted above.
                if let Some(placeholders) = self.request.placeholders
                    && let Err(refused) = placeholders
                        .fill(
                            &navigation.url,
                            carries_body,
                            paused.headers(),
                            &mut command,
                        )
                        .await
                {
                    self.permit = None;
                    self.fail(paused.id(), AbortReason::BlockedByClient).await;
                    return Some(Err(refused));
                }
                self.capture_outgoing_request(&paused, &navigation, &command);
                self.sent_at = self
                    .driver
                    .value()
                    .gate()
                    .and_then(|_| self.driver.clock())
                    .map(|clock| clock.now());
                went(self.page.continue_request(command).await);
                // The gate that admitted it hears it leave (ADR 0086).
                self.driver.sent(&navigation.url).await;
                None
            }
            Err(stopped) => {
                self.fail(paused.id(), AbortReason::BlockedByClient).await;
                Some(Err(stopped))
            }
        }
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
            && let Err(refused) = placeholders
                .fill(url, carries_body, paused.headers(), command)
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
        let mut headers = replay_headers(paused, command);
        let mut body = match replay_body(paused, command, initial_url) {
            Ok(body) => body,
            Err(error) => {
                self.fail(paused.id(), AbortReason::Failed).await;
                return Err(error);
            }
        };
        loop {
            let cache_request =
                CacheRequest::new(&method, &current_url, &headers, Bytes::from(body.clone()));
            match caching.source(&cache_request, None).await {
                Source::NotRecorded(miss) => {
                    self.fail(paused.id(), AbortReason::BlockedByClient).await;
                    return Err(not_recorded_error(&miss));
                }
                Source::RecordedCut(served) => {
                    let response = self.recorded_response(current_url.as_str(), &served.head);
                    self.fail(paused.id(), AbortReason::Aborted).await;
                    return Ok(cut(response, &served.body));
                }
                Source::Recorded {
                    served,
                    recorded_at,
                } => {
                    let response = self.recorded_response(current_url.as_str(), &served.head);
                    if let Some(trace) = self.sender.trace().filter(|t| t.logs_provenance()) {
                        let mut origin = serde_json::json!({ "kind": "response_recording" });
                        if let Some(at) = recorded_at
                            && let Ok(ts) = goodfetch_protocol::point_in_time::to_rfc3339(at)
                        {
                            origin["recorded_at"] = serde_json::json!(ts);
                        }
                        crate::trace::provenance(
                            trace,
                            serde_json::json!({
                                "action": "response_recording",
                                "method": &method,
                                "url": current_url.as_str(),
                                "status": served.head.status,
                                "origin": origin,
                            }),
                        )
                        .await;
                    }
                    if let Some(next_url) = self
                        .replay_redirect(
                            paused.id(),
                            &response,
                            &current_url,
                            (&mut method, &mut headers, &mut body),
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
                    let fetched = self.decode_recorded(response, &served.head, &served.body);
                    self.fail(paused.id(), AbortReason::Aborted).await;
                    return fetched;
                }
                _ => {
                    self.fail(paused.id(), AbortReason::Failed).await;
                    return Err(network_error(current_url.as_str(), "net::ERR_FAILED"));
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
        (method, headers, body): (&mut String, &mut Vec<(String, String)>, &mut Vec<u8>),
    ) -> Result<Option<ReplayStep>, CallError> {
        let Some(location) = redirects(response.status)
            .then(|| response.headers.get("location").cloned())
            .flatten()
        else {
            return Ok(None);
        };
        let followed = u32::try_from(self.chain.len().saturating_sub(1)).unwrap_or(u32::MAX);
        if self.request.max_redirects == 0 {
            self.fail(id, AbortReason::Aborted).await;
            return Ok(Some(ReplayStep::Stop(Fetched {
                response: response.clone(),
                body: Body::Whole(Vec::new()),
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
        self.chain.push(next_url.as_str().to_owned());
        if let Some(placeholders) = self.request.placeholders
            && let Err(refused) = placeholders.admit(next_url.as_str(), !body.is_empty())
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
            }),
            Err(BodyFailure::Limit(exceeded)) => Err(exceeded.error()),
            Err(BodyFailure::Corrupt) => Err(network_error(
                &response.url,
                "net::ERR_CONTENT_DECODING_FAILED",
            )),
            Err(BodyFailure::Cut) => Ok(cut(response, raw)),
        }
    }

    /// A [`PageResponse`] shaped from a recorded [`ResponseHead`].
    fn recorded_response(&self, url: &str, head: &ResponseHead) -> PageResponse {
        let mut headers: BTreeMap<String, String> = BTreeMap::new();
        for (name, value) in &head.headers {
            headers
                .entry(name.to_ascii_lowercase())
                .and_modify(|existing| {
                    existing.push('\n');
                    existing.push_str(value);
                })
                .or_insert_with(|| value.clone());
        }
        PageResponse {
            url: url.to_owned(),
            status: head.status,
            status_text: String::new(),
            headers,
            encoding: None,
            request_id: self
                .network_id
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

    /// Acts on the load's response at `paused`: a redirect is followed or
    /// counted, a failure left to the browser to report, and any other either
    /// paused for its caller (`pause_at_head`) or read and sent on as text.
    async fn responded(
        &mut self,
        paused: PausedRequest,
    ) -> Option<Result<FollowOutcome, CallError>> {
        if !paused.responded() {
            self.sent_at = None;
            // The browser reports how it failed as the load fails.
            self.continue_as_it_came(paused.id()).await;
            return None;
        }
        let response = self.response_of(&paused);
        if let (Some(sent), Some(clock)) = (self.sent_at.take(), self.driver.clock()) {
            self.driver
                .answered(&response.url, clock.now().duration_since(sent))
                .await;
        }
        let raw_headers = paused.response_header_list();
        let redirect = redirects(response.status) && response.headers.contains_key("location");
        if redirect {
            self.record_hop(response.status, raw_headers, &[], false)
                .await;
            let followed = u32::try_from(self.chain.len().saturating_sub(1)).unwrap_or(u32::MAX);
            if self.request.max_redirects == 0 {
                self.fail(paused.id(), AbortReason::Aborted).await;
                return Some(Ok(FollowOutcome::Ready(Fetched {
                    response,
                    body: Body::Whole(Vec::new()),
                })));
            }
            if followed >= self.request.max_redirects {
                self.fail(paused.id(), AbortReason::Aborted).await;
                return Some(Err(self.too_many_redirects()));
            }
            self.continue_as_it_came(paused.id()).await;
            return None;
        }
        if let Err(exceeded) =
            declared_within_limits(&response.url, &response.headers, &self.request.limits)
        {
            self.fail(paused.id(), AbortReason::Aborted).await;
            return Some(Err(exceeded));
        }
        if self.head_stop == HeadStop::AtHead {
            return Some(Ok(FollowOutcome::PausedHead(Box::new(PausedHead {
                paused,
                response,
                raw_headers,
                network_id: self.network_id.take(),
                chain: std::mem::take(&mut self.chain),
                relay_mark: self.relay_mark,
                from_the_network: self.from_the_network,
                header_encoded: self.header_encoded,
                recording_request: self.recording_request.take(),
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
            self.fail(paused.id(), AbortReason::Aborted).await;
            let fetched = match read {
                Ok(bytes) => {
                    let is_cut = short_of_its_length(self.request.method, &response, bytes.len());
                    self.record_hop(response.status, raw_headers, &bytes, is_cut)
                        .await;
                    Ok(FollowOutcome::Ready(self.streamed_fetched(response, bytes)))
                }
                Err(error) => Err(error),
            };
            return Some(fetched);
        }
        let headers = inline_text_headers(&paused);
        self.recording_headers = raw_headers;
        self.header_encoded = 0;
        self.received_decoded = 0;
        self.answered = Some(response);
        match self.page.continue_response_with(&paused, headers).await {
            Ok(()) => {
                *self.document_continued = true;
            }
            Err(failure) => {
                tracing::debug!(%failure, "the response went before it was sent on");
            }
        }
        None
    }

    /// The response `paused` holds, as a page's response is answered: its
    /// headers' names lower-cased, a repeated one's values on lines of
    /// their own, as the browser gives them.
    fn response_of(&self, paused: &PausedRequest) -> PageResponse {
        PageResponse {
            url: self
                .chain
                .last()
                .cloned()
                .unwrap_or_else(|| paused.url().to_owned()),
            status: paused.status(),
            status_text: paused.status_text().to_owned(),
            headers: paused.response_headers(),
            encoding: None,
            request_id: self
                .network_id
                .as_ref()
                .map(|id| id.as_str().to_owned())
                .unwrap_or_default(),
            from_service_worker: false,
            redirect_chain: Vec::new(),
        }
    }

    /// The outcome of a load the browser failed with `error`: a bodiless
    /// response (`204`, `304`, `HEAD`, `1xx`) whose non-committing navigation
    /// Chromium aborted with `NetError::Aborted` is whole and empty; any other
    /// body that broke off after its response arrived is cut; one whose content
    /// coding failed to decode, or a request with no response, fails.
    async fn failed(&mut self, network_id: &str, error: &NetError) -> Result<Fetched, CallError> {
        let raw_headers = std::mem::take(&mut self.recording_headers);
        match self.answered.take() {
            Some(response)
                if *error == NetError::Aborted
                    && bodiless(self.request.method, response.status) =>
            {
                self.record_hop(response.status, raw_headers, &[], false)
                    .await;
                Ok(Fetched {
                    response,
                    body: Body::Whole(Vec::new()),
                })
            }
            Some(response) if cut_after_sent_on(error) => {
                let (partial, received) = read_cut_body(
                    self.page,
                    network_id,
                    &response,
                    &self.request.limits,
                    self.received_decoded,
                    *error == NetError::Aborted,
                )
                .await?;
                self.record_hop(response.status, raw_headers, &partial, true)
                    .await;
                Ok(cut_count(response, received))
            }
            _ => Err(translate_network_failure(
                self.driver,
                &self.chain,
                self.request.url,
                self.relay_mark,
                error,
            )),
        }
    }

    /// `response` with `bytes`, its body read from the browser's stream,
    /// which the limits judged already: cut when shorter than its
    /// `Content-Length` with no content coding, else whole.
    fn streamed_fetched(&self, response: PageResponse, bytes: Vec<u8>) -> Fetched {
        if short_of_its_length(self.request.method, &response, bytes.len()) {
            return cut(response, &bytes);
        }
        Fetched {
            response,
            body: Body::Whole(bytes),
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
        if (self.sender.caching().is_some_and(|c| c.recording()) || self.request.observer.is_some())
            && let Ok(parsed_url) = url::Url::parse(&navigation.url)
        {
            let headers = replay_headers(paused, command);
            let body = replay_body(paused, command, &navigation.url).unwrap_or_default();
            self.recording_request = Some(CacheRequest::new(
                &navigation.method,
                &parsed_url,
                &headers,
                Bytes::from(body),
            ));
        }
    }

    /// Records one completed or cut hop when the Run runs in `mode: "record"`
    /// or when a page response observer is attached.
    async fn record_hop(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        body: &[u8],
        truncated: bool,
    ) {
        record_hop(
            self.sender.caching(),
            self.request.observer,
            &mut self.recording_request,
            status,
            headers,
            body,
            truncated,
        )
        .await;
    }

    /// `too_many_redirects` for the load's chain, past its count.
    fn too_many_redirects(&self) -> CallError {
        let first = self
            .chain
            .first()
            .cloned()
            .unwrap_or_else(|| self.request.url.to_owned());
        let hops = self.chain.iter().skip(1).cloned().collect();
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
        went(
            self.page
                .continue_with_auth(&challenge, challenged.response)
                .await,
        );
        // The load's hop leaves only now, with the credentials: its gate
        // hears that send too (ADR 0086).
        if challenged.credentials_given {
            self.sent_at = self
                .driver
                .value()
                .gate()
                .and_then(|_| self.driver.clock())
                .map(|clock| clock.now());
            self.driver.sent(challenge.url()).await;
        }
        challenged.refused
    }

    /// Sends the request, or its failed response, paused at `id` on as it
    /// came.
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

    /// Fails the paused request `id` with `reason`.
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

/// Records one completed or cut hop when `caching` is in `mode: "record"` or
/// when `observer` is attached.
async fn record_hop(
    caching: Option<&Arc<Caching>>,
    observer: Option<&crate::page_value::Observer>,
    recording_request: &mut Option<CacheRequest>,
    status: u16,
    headers: Vec<(String, String)>,
    body: &[u8],
    truncated: bool,
) {
    let Some(request) = recording_request.take() else {
        return;
    };
    let caching_records = caching.filter(|c| c.recording());
    if caching_records.is_none() && observer.is_none() {
        return;
    }
    let headers = if truncated {
        headers
    } else {
        headers
            .into_iter()
            .filter(|(name, _)| {
                !name.eq_ignore_ascii_case("content-encoding")
                    && !name.eq_ignore_ascii_case("content-length")
            })
            .collect()
    };
    let head = ResponseHead { status, headers };
    if let Some(observer) = observer {
        observer.on_page_request(&request, &head, body, truncated);
    }
    if let Some(caching) = caching_records {
        caching
            .record(request, head, Bytes::copy_from_slice(body), truncated)
            .await;
    }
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
    use goodfetch_protocol::page::PageResponse;
    use goodfetch_protocol::response_limits::RESPONSE_LIMIT_EXCEEDED;

    use super::{
        FinishedBytes, ResponseBody, classify_cut_response_body, classify_finished_response_body,
        classify_missing_cut_body, classify_missing_finished_body,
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
            // Explicit Content-Length: 0 on coded response.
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
}
