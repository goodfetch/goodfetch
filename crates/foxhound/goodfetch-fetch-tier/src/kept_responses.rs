//! Kept responses for a crawl request's handler (spec #579; ADRs 0110 and
//! 0121): registers Collie's [`ResponseObserver`] on the request's own page
//! from the start of its navigation (redirects included) until its attempt
//! ends, keeping every response on that page and its frames (popups and
//! handler-opened pages excluded) whose URL matches `fetch.kept_responses.urls`
//! (globs and `regex`-crate expressions), service workers' included, with
//! bodies capped cumulatively at `fetch.kept_responses.max_size` (16 MiB).
//!
//! A matching response past `fetch.kept_responses.max_size` is still kept and
//! listed, but reading its body raises `body_unavailable` naming the setting,
//! and the Run trace records it. `ctx.response`, the crawl request's own main
//! document, is excluded.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::run_trace::RequestLog;
use goodfetch_page::BrowserRun;
use goodfetch_page::page_value::{Kept, ObservedResponse, ResponseObserver};
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, DeadlineExceededDetails};
use goodfetch_protocol::foxhound::crawl::{
    ATTEMPT_ENDED, KEPT_RESPONSE_BODY_DROPPED, KeptResponseBodyDropped, WAITED_FOR_KEPT_RESPONSE,
};
use goodfetch_protocol::foxhound::fetch::{
    FETCH_KEPT_RESPONSES_MAX_SIZE, FETCH_KEPT_RESPONSES_URLS, KeptResponseUrl,
};
use goodfetch_protocol::page::events::{BODY_UNAVAILABLE, BodyUnavailableDetails};
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::{BodyHandle, PageId, PageResponse};
use tokio::sync::Notify;

use crate::discovered_api::Capture;
use crate::sync::Mutex;
use crate::warc::WarcCapture;

/// Compiled kept-response settings for a scope (Run or Label), compiled once
/// at crawl start and shared across every Session and attempt (ADR 0140).
#[derive(Clone, Debug)]
pub struct KeptResponsesConfig {
    urls: Arc<[UrlPattern]>,
    max_size: u64,
}

impl KeptResponsesConfig {
    /// Compiles `urls` and pairs them with `max_size`.
    ///
    /// # Errors
    ///
    /// `pattern_unsupported` when any glob or regex in `urls` is unsupported.
    pub fn compile(urls: &[KeptResponseUrl], max_size: u64) -> Result<Self, CallError> {
        let mut compiled = Vec::with_capacity(urls.len());
        for entry in urls {
            let pattern = match entry {
                KeptResponseUrl::Glob(glob) => UrlPattern::glob(glob)?,
                KeptResponseUrl::Matcher(UrlMatcher::Glob { pattern }) => {
                    UrlPattern::glob(pattern)?
                }
                KeptResponseUrl::Matcher(UrlMatcher::Regex { pattern }) => {
                    UrlPattern::regex(pattern)?
                }
            };
            compiled.push(pattern);
        }
        Ok(Self {
            urls: Arc::from(compiled),
            max_size,
        })
    }

    /// Whether this scope keeps any responses.
    pub fn is_empty(&self) -> bool {
        self.urls.is_empty()
    }

    /// The compiled URL patterns.
    pub fn urls(&self) -> &[UrlPattern] {
        &self.urls
    }

    /// The per-attempt byte cap (`fetch.kept_responses.max_size`).
    pub fn max_size(&self) -> u64 {
        self.max_size
    }
}

/// How a kept response's body is held for `response.body`.
#[derive(Clone)]
enum KeptBody {
    /// Whole decoded body held in memory for the attempt's life; stored in
    /// the Run's folder lazily on the first `response.body` call (ADR 0140).
    Bytes {
        body: Bytes,
        content_type: Option<String>,
    },
    /// Already stored in the Run's folder by an earlier `response.body` call.
    Stored(BodyHandle),
    /// Omitted because keeping it would exceed `fetch.kept_responses.max_size`.
    PastMaxSize {
        url: String,
        max_size: u64,
        body_length: usize,
    },
    /// Browser no longer held the body or `network.max_body_size` refused it.
    Unavailable { url: String },
}

#[derive(Default)]
struct State {
    page_id: Option<PageId>,
    own_request_id: Option<String>,
    used_bytes: u64,
    entries: Vec<PageResponse>,
    by_request_id: BTreeMap<String, KeptBody>,
    ended: bool,
}

struct Inner {
    crawl_request_id: String,
    config: KeptResponsesConfig,
    log: Option<RequestLog>,
    state: Mutex<State>,
    notify: Notify,
}

/// Boxed future answering a kept response's stored body handle.
pub(crate) type KeptBodyFuture =
    Pin<Box<dyn Future<Output = Result<BodyHandle, CallError>> + Send>>;

/// Per-attempt collector of responses matching `fetch.kept_responses.urls`
/// (ADRs 0110 and 0121). Clones share the same attempt state.
#[derive(Clone)]
pub struct KeptResponses(Arc<Inner>);

impl fmt::Debug for KeptResponses {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("KeptResponses")
            .field("crawl_request_id", &self.0.crawl_request_id)
            .field("patterns", &self.0.config.urls.len())
            .field("max_size", &self.0.config.max_size)
            .finish_non_exhaustive()
    }
}

impl KeptResponses {
    /// Creates a new collector for one attempt of `crawl_request_id`.
    pub fn new(
        crawl_request_id: String,
        config: KeptResponsesConfig,
        log: Option<RequestLog>,
    ) -> Self {
        Self(Arc::new(Inner {
            crawl_request_id,
            config,
            log,
            state: Mutex::new(State::default()),
            notify: Notify::new(),
        }))
    }

    /// Binds this collector to the crawl request's own page so responses from
    /// any other page are ignored.
    pub fn bind_page(&self, page_id: &PageId) {
        let mut state = self.0.state.lock();
        state.page_id = Some(page_id.clone());
    }

    /// Marks `request_id` as the crawl request's own main document
    /// (`ctx.response`, ADR 0110), excluding it from kept responses and
    /// refunding its bytes if it had already been observed.
    pub fn exclude_own_document(&self, request_id: &str) {
        let mut state = self.0.state.lock();
        state.own_request_id = Some(request_id.to_owned());
        state.entries.retain(|entry| entry.request_id != request_id);
        if let Some(KeptBody::Bytes { body: bytes, .. }) = state.by_request_id.remove(request_id) {
            state.used_bytes = state
                .used_bytes
                .saturating_sub(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        }
    }

    /// Ends the attempt's collection window, waking any pending waiter and
    /// releasing kept bodies.
    pub fn end(&self) {
        let mut state = self.0.state.lock();
        state.ended = true;
        state.entries.clear();
        state.by_request_id.clear();
        drop(state);
        self.0.notify.notify_waiters();
    }

    /// Lists kept responses arrived so far, in arrival order, optionally
    /// filtered by `filter`.
    pub fn list(&self, filter: Option<&UrlPattern>) -> Vec<PageResponse> {
        let state = self.0.state.lock();
        match filter {
            Some(pattern) => state
                .entries
                .iter()
                .filter(|entry| pattern.matches(&entry.url))
                .cloned()
                .collect(),
            None => state.entries.clone(),
        }
    }

    /// The first kept response matching `pattern` in arrival order, if any.
    pub(crate) fn first_matching(&self, pattern: &UrlPattern) -> Option<PageResponse> {
        self.0
            .state
            .lock()
            .entries
            .iter()
            .find(|entry| pattern.matches(&entry.url))
            .cloned()
    }

    /// Whether any response has been kept so far.
    pub(crate) fn has_any(&self) -> bool {
        !self.0.state.lock().entries.is_empty()
    }

    /// Waits for the first kept response whose URL matches `pattern`, in
    /// arrival order, bounded by `deadline` (when present) and `lease_ended`.
    ///
    /// # Errors
    ///
    /// `attempt_ended` when the attempt ends first, or `deadline_exceeded`
    /// naming `timeout.wait`, `matcher_text`, and `fetch.kept_responses.urls`.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: dropping the future stops waiting and leaves all kept
    /// responses intact for subsequent reads or waits.
    pub async fn wait(
        &self,
        pattern: &UrlPattern,
        matcher_text: &str,
        deadline: Option<&Deadline>,
        clock: &Clock,
        lease_ended: impl Future<Output = ()>,
    ) -> Result<PageResponse, CallError> {
        let started = clock.now();
        let timeout_at = deadline.map(|limit| started + limit.duration());
        tokio::pin!(lease_ended);
        loop {
            let notified = self.0.notify.notified();
            {
                let state = self.0.state.lock();
                if let Some(found) = state
                    .entries
                    .iter()
                    .find(|entry| pattern.matches(&entry.url))
                {
                    return Ok(found.clone());
                }
                if state.ended {
                    return Err(attempt_ended(&self.0.crawl_request_id));
                }
            }
            match (deadline, timeout_at) {
                (Some(limit), Some(until)) => {
                    tokio::select! {
                        biased;
                        () = &mut lease_ended => return Err(attempt_ended(&self.0.crawl_request_id)),
                        () = notified => {}
                        () = clock.sleep_until(until) => {
                            return Err(wait_timed_out(limit, clock.now().saturating_duration_since(started), matcher_text));
                        }
                    }
                }
                _ => {
                    tokio::select! {
                        biased;
                        () = &mut lease_ended => return Err(attempt_ended(&self.0.crawl_request_id)),
                        () = notified => {}
                    }
                }
            }
        }
    }

    /// Serves `response.body` for `request_id` when this collector kept it:
    /// stores bytes lazily into `run.files`, caches the handle, or raises
    /// `body_unavailable` naming `fetch.kept_responses.max_size` when capped.
    pub(crate) fn body(&self, request_id: &str, run: &Arc<BrowserRun>) -> Option<KeptBodyFuture> {
        let held = self.0.state.lock().by_request_id.get(request_id).cloned()?;
        let request_id = request_id.to_owned();
        match held {
            KeptBody::Stored(handle) => Some(Box::pin(std::future::ready(Ok(handle)))),
            KeptBody::Bytes { body, content_type } => {
                let kept = self.clone();
                let run = Arc::clone(run);
                Some(Box::pin(async move {
                    let stored = run
                        .files
                        .store_body(
                            body,
                            goodfetch_engine::run_files::BodyEncodingHint::content_type(
                                content_type.as_deref(),
                            ),
                        )
                        .await
                        .map_err(|error| {
                        CallError::new(
                            &BODY_UNAVAILABLE,
                            format!(
                                "the kept response body for `{request_id}` could not be stored: {error}"
                            ),
                            &BodyUnavailableDetails {
                                url: String::new(),
                                request_id: request_id.clone(),
                                fix: "check available disk space for the Run's folder".to_owned(),
                            },
                        )
                    })?;
                    let mut state = kept.0.state.lock();
                    if let Some(slot) = state.by_request_id.get_mut(&request_id) {
                        *slot = KeptBody::Stored(stored.clone());
                    }
                    Ok(stored)
                }))
            }
            KeptBody::PastMaxSize {
                url,
                max_size,
                body_length,
            } => Some(Box::pin(std::future::ready(Err(past_max_size(
                &url,
                &request_id,
                body_length,
                max_size,
            ))))),
            KeptBody::Unavailable { url } => Some(Box::pin(std::future::ready(Err(unavailable(
                &url,
                &request_id,
            ))))),
        }
    }
}

impl ResponseObserver for KeptResponses {
    fn kept(&self) -> Kept {
        Kept {
            urls: self.0.config.urls.to_vec(),
            byte_cap: usize::try_from(self.0.config.max_size).unwrap_or(usize::MAX),
        }
    }

    fn on_response(&self, response: &ObservedResponse<'_>, body: Option<&[u8]>) {
        if !self
            .0
            .config
            .urls
            .iter()
            .any(|pattern| pattern.matches(response.url))
        {
            return;
        }
        let mut dropped_note = None;
        {
            let mut state = self.0.state.lock();
            if state.ended {
                return;
            }
            if state
                .page_id
                .as_ref()
                .is_some_and(|bound| bound != response.page_id)
            {
                return;
            }
            if state.own_request_id.as_deref() == Some(response.request_id) {
                return;
            }
            let content_type = response
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                .map(|(_, value)| value.clone());
            let headers = response
                .headers
                .iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                .collect();
            let page_response = PageResponse {
                url: response.url.to_owned(),
                status: response.status,
                status_text: response.status_text.to_owned(),
                headers,
                encoding: None,
                request_id: response.request_id.to_owned(),
                from_service_worker: response.from_service_worker,
                redirect_chain: Vec::new(),
            };
            let body_len = u64::try_from(response.body_length).unwrap_or(u64::MAX);
            let kept_body = match body {
                Some(bytes) => {
                    let over_single = response.body_length > bytes.len();
                    let next_total = state.used_bytes.saturating_add(body_len);
                    if over_single || next_total > self.0.config.max_size {
                        dropped_note = Some(KeptResponseBodyDropped {
                            crawl_request_id: self.0.crawl_request_id.clone(),
                            url: response.url.to_owned(),
                            request_id: response.request_id.to_owned(),
                            body_length: body_len,
                            max_size: self.0.config.max_size,
                            setting: FETCH_KEPT_RESPONSES_MAX_SIZE.name.to_owned(),
                        });
                        KeptBody::PastMaxSize {
                            url: response.url.to_owned(),
                            max_size: self.0.config.max_size,
                            body_length: response.body_length,
                        }
                    } else {
                        state.used_bytes = next_total;
                        KeptBody::Bytes {
                            body: Bytes::copy_from_slice(bytes),
                            content_type,
                        }
                    }
                }
                None => KeptBody::Unavailable {
                    url: response.url.to_owned(),
                },
            };
            state
                .by_request_id
                .insert(response.request_id.to_owned(), kept_body);
            state.entries.push(page_response);
        }
        if let (Some(log), Some(note)) = (&self.0.log, &dropped_note) {
            log.note_now(KEPT_RESPONSE_BODY_DROPPED, note);
        }
        self.0.notify.notify_waiters();
    }
}

/// Combines a browser attempt's optional [`Capture`], [`KeptResponses`], and
/// [`WarcCapture`] observers so all active consumers share one response
/// observer on the page with at most one body read per response (ADR 0140 C5).
#[derive(Clone, Debug)]
pub(crate) struct CombinedObserver {
    capture: Option<Capture>,
    capture_cap: usize,
    kept: Option<KeptResponses>,
    kept_cap: usize,
    warc: Option<WarcCapture>,
}

impl CombinedObserver {
    /// Composes whichever of `capture`, `kept`, and `warc` are active into one
    /// [`goodfetch_page::page_value::Observer`]; returns `None` when all three
    /// are absent.
    pub(crate) fn compose(
        capture: Option<Capture>,
        kept: Option<KeptResponses>,
        warc: Option<WarcCapture>,
    ) -> Option<goodfetch_page::page_value::Observer> {
        use goodfetch_page::page_value::Observer;
        match (capture, kept, warc) {
            (None, None, None) => None,
            (Some(capture), None, None) => Some(Observer::new(capture)),
            (None, Some(kept), None) => Some(Observer::new(kept)),
            (None, None, Some(warc)) => Some(Observer::new(warc)),
            (capture, kept, warc) => {
                let capture_cap = capture.as_ref().map_or(0, |c| c.kept().byte_cap);
                let kept_cap = kept.as_ref().map_or(0, |k| k.kept().byte_cap);
                Some(Observer::new(Self {
                    capture,
                    capture_cap,
                    kept,
                    kept_cap,
                    warc,
                }))
            }
        }
    }
}

impl ResponseObserver for CombinedObserver {
    fn kept(&self) -> Kept {
        let mut urls = Vec::new();
        let mut byte_cap = 0_usize;
        if let Some(capture) = &self.capture {
            let kept = capture.kept();
            urls.extend(kept.urls);
            byte_cap = byte_cap.max(kept.byte_cap);
        }
        if let Some(kept_responses) = &self.kept {
            let kept = kept_responses.kept();
            urls.extend(kept.urls);
            byte_cap = byte_cap.max(kept.byte_cap);
        }
        if let Some(warc) = &self.warc {
            let kept = warc.kept();
            urls.extend(kept.urls);
            byte_cap = byte_cap.max(kept.byte_cap);
        }
        Kept { urls, byte_cap }
    }

    fn kept_documents(&self) -> Vec<UrlPattern> {
        let mut urls = Vec::new();
        if let Some(capture) = &self.capture {
            urls.extend(capture.kept_documents());
        }
        if let Some(kept_responses) = &self.kept {
            urls.extend(kept_responses.kept_documents());
        }
        if let Some(warc) = &self.warc {
            urls.extend(warc.kept_documents());
        }
        urls
    }

    fn on_response(&self, response: &ObservedResponse<'_>, body: Option<&[u8]>) {
        if let Some(capture) = &self.capture {
            let cap = self.capture_cap;
            capture.on_response(response, body.map(|b| &b[..b.len().min(cap)]));
        }
        if let Some(kept) = &self.kept {
            let cap = self.kept_cap;
            kept.on_response(response, body.map(|b| &b[..b.len().min(cap)]));
        }
        if let Some(warc) = &self.warc {
            warc.on_response(response, body);
        }
    }

    fn on_page_request(
        &self,
        request: &goodfetch_engine::response_cache::CacheRequest,
        head: &goodfetch_engine::response_cache::ResponseHead,
        body: &[u8],
        truncated: bool,
    ) {
        if let Some(warc) = &self.warc {
            warc.on_page_request(request, head, body, truncated);
        }
    }
}

/// Formats `matcher` for error messages.
pub fn describe_matcher(matcher: &UrlMatcher) -> String {
    match matcher {
        UrlMatcher::Glob { pattern } => format!("glob `{pattern}`"),
        UrlMatcher::Regex { pattern } => format!("regex `{pattern}`"),
    }
}

/// Compiles a wire [`UrlMatcher`] into a [`UrlPattern`].
///
/// # Errors
///
/// `pattern_unsupported` when `matcher` is unsupported.
pub fn compile_matcher(matcher: &UrlMatcher) -> Result<UrlPattern, CallError> {
    match matcher {
        UrlMatcher::Glob { pattern } => UrlPattern::glob(pattern).map_err(CallError::from),
        UrlMatcher::Regex { pattern } => UrlPattern::regex(pattern).map_err(CallError::from),
    }
}

fn past_max_size(url: &str, request_id: &str, body_length: usize, max_size: u64) -> CallError {
    let setting = FETCH_KEPT_RESPONSES_MAX_SIZE.name;
    let fix = format!("raise `{setting}` (currently {max_size} bytes)");
    CallError::new(
        &BODY_UNAVAILABLE,
        format!(
            "the body of the kept response to {url} ({body_length} bytes) passed `{setting}` ({max_size} bytes): {fix}"
        ),
        &BodyUnavailableDetails {
            url: url.to_owned(),
            request_id: request_id.to_owned(),
            fix,
        },
    )
}

fn unavailable(url: &str, request_id: &str) -> CallError {
    let setting = FETCH_KEPT_RESPONSES_URLS.name;
    let fix = format!("ensure the response fits `network.max_body_size` and matches `{setting}`");
    CallError::new(
        &BODY_UNAVAILABLE,
        format!("the body of the kept response to {url} was unavailable from the browser: {fix}"),
        &BodyUnavailableDetails {
            url: url.to_owned(),
            request_id: request_id.to_owned(),
            fix,
        },
    )
}

fn attempt_ended(crawl_request_id: &str) -> CallError {
    CallError::new(
        &ATTEMPT_ENDED,
        format!("The attempt of crawl request `{crawl_request_id}` already ended."),
        &serde_json::json!({
            "crawl_request_id": crawl_request_id,
            "reason": "ended",
        }),
    )
}

fn wait_timed_out(limit: &Deadline, elapsed: Duration, matcher_text: &str) -> CallError {
    let urls_setting = FETCH_KEPT_RESPONSES_URLS.name;
    let limit_key = &limit.limit().key;
    let limit_value = &limit.limit().value;
    let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    CallError::new(
        &DEADLINE_EXCEEDED,
        format!(
            "`{limit_key}` ({limit_value} ms) passed before a kept response matching {matcher_text} arrived; check `{urls_setting}` or raise `{limit_key}`."
        ),
        &DeadlineExceededDetails {
            limit: limit.limit().clone(),
            elapsed: elapsed_ms,
            waited_for: WAITED_FOR_KEPT_RESPONSE,
            ended_by: None,
            observed: Some(format!(
                "no kept response matched {matcher_text}; check `{urls_setting}`"
            )),
        },
    )
}

#[cfg(test)]
mod tests;
