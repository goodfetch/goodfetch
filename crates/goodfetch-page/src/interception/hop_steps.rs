//! Shared Interception Steps 5–7 helpers used by both [`super::pipeline`] and
//! [`crate::browser_fetch`] (ADR 0140 C5, spec #5114, ticket #5140).
//!
//! Concrete internal module owned by `interception` (no speculative traits):
//! - Step 5: Response recording lookup classification (`Recorded`,
//!   `RecordedCut`, `NotRecorded`), `response_recording` Provenance entry
//!   formatting (`E5.formatting_off`-safe), outgoing-request capture, and
//!   `mode: "record"` completed/observed hop capture.
//! - Step 6: Live-hop navigation-gate + mandatory proxy `Permit` admission
//!   with rollback and optional per-await Lease rechecks (`#4914`),
//!   send-to-response latency measurement, and proxy refusal classification
//!   and reporting on responses and pre-response failures.
//! - Step 7: Secret placeholder pre-send admission and post-admission header /
//!   JSON-body filling with Permit rollback and optional post-fill Lease
//!   rechecks across both `Placeholders` and `HeaderPlaceholders`.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::net_error::NetError;
use goodfetch_engine::response_cache::{
    CacheRequest, Caching, KeptOut, ResponseHead, Served, Source,
};
use goodfetch_engine::response_recording::not_recorded_error;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_protocol::page::PageId;

use crate::cdp::driver::{PageDriver, cdp_response};
use crate::cdp::{ContinueRequest, PausedRequest};
use crate::errors::network_error;
use crate::page_value::{Navigation, Observer, Permit, Refusal};
use crate::placeholders::{HeaderPlaceholders, Placeholders};
use crate::proxy::{self, PROXY_STATUS, ProxyPermit};

/// Result of classifying a Response recording [`Source`] lookup (Step 5).
pub(crate) enum RecordingLookup {
    /// Complete recorded response ready to serve or decode.
    Recorded {
        served: Arc<Served>,
        recorded_at: Option<SystemTime>,
    },
    /// Truncated recorded response (`WARC-Truncated`), with decoded byte count
    /// and declared `Content-Length` already extracted.
    RecordedCut {
        served: Arc<Served>,
        received: u64,
        expected: Option<u64>,
    },
    /// Request was absent from the active Response recording.
    NotRecorded(CallError),
}

/// Permits held for one admitted live navigation hop (Step 6).
#[derive(Default)]
#[must_use = "store permits for the hop lifetime or drop on rollback"]
pub(crate) struct AdmittedHop {
    pub(crate) site: Option<Permit>,
    pub(crate) proxy: Option<ProxyPermit>,
}

impl AdmittedHop {
    /// Drops any acquired site and proxy Permits immediately.
    pub(crate) fn release(&mut self) {
        self.site = None;
        self.proxy = None;
    }
}

/// Why live-hop admission failed before the request left the browser (Step 6).
pub(crate) enum HopAdmissionError<L = CallError> {
    /// The page's navigation gate refused the hop.
    Gate(Refusal),
    /// The mandatory proxy Permit could not be obtained.
    Proxy(CallError),
    /// The page's attempt Lease ended before or after an await (`#4914`).
    Lease(L),
}

/// Concrete Secret placeholder payload attached to an outgoing hop (Step 7).
#[derive(Clone, Copy)]
pub(crate) enum HopSecrets<'a> {
    /// Bound `page.request` or route-override placeholders (headers and
    /// optional JSON body), checked against browser trust, TLS exceptions,
    /// and bound domains.
    Placeholders {
        placeholders: &'a Placeholders,
        carries_body: bool,
    },
    /// Bound crawl-request or before-request Hook header placeholders, with
    /// cross-origin `Authorization` stripping (`drop_authorization`, ADR 0118).
    Headers {
        placeholders: &'a HeaderPlaceholders,
        drop_authorization: bool,
    },
}

/// Why filling Secret placeholders after live-hop admission failed (Step 7).
pub(crate) enum HopSecretFillError<L = CallError> {
    /// Placeholder resolution, header validation, or domain check refused.
    Refused(CallError),
    /// The attempt Lease expired while resolving placeholders (`#4914`).
    Lease(L),
}

/// Marks a response answered from the Run's Response recording in the Run
/// trace's Provenance log when `provenance.log` is on, skipping all JSON
/// allocation when off (`E5.formatting_off`, ADRs 0105 and 0140).
pub(crate) async fn record_recording_provenance(
    trace: &RunTrace,
    method: &str,
    url: &str,
    status: u16,
    recorded_at: Option<SystemTime>,
    page_id: Option<&PageId>,
) {
    crate::trace::provenance_with(trace, || {
        let mut origin = serde_json::json!({ "kind": "response_recording" });
        if let Some(at) = recorded_at
            && let Ok(ts) = goodfetch_protocol::point_in_time::to_rfc3339(at)
        {
            origin["recorded_at"] = serde_json::json!(ts);
        }
        let mut entry = serde_json::json!({
            "action": "response_recording",
            "method": method,
            "url": url,
            "status": status,
            "origin": origin,
        });
        if let Some(page_id) = page_id {
            entry["page_id"] = serde_json::json!(page_id);
        }
        entry
    })
    .await;
}

/// Classifies the recording-specific [`Source`] variants (`Recorded`,
/// `RecordedCut`, `NotRecorded`), returning any cache/network variant in `Err`
/// for cache-aware callers.
pub(crate) fn classify_recording_source(source: Source) -> Result<RecordingLookup, Source> {
    match source {
        Source::Recorded {
            served,
            recorded_at,
        } => Ok(RecordingLookup::Recorded {
            served,
            recorded_at,
        }),
        Source::RecordedCut(served) => {
            let expected =
                cdp_response::declared_length(&cdp_response::headers_of_list(&served.head.headers));
            let received = u64::try_from(served.body.len()).unwrap_or(u64::MAX);
            Ok(RecordingLookup::RecordedCut {
                served,
                received,
                expected,
            })
        }
        Source::NotRecorded(miss) => Ok(RecordingLookup::NotRecorded(not_recorded_error(&miss))),
        other => Err(other),
    }
}

/// Queries `caching` for a recorded response to `request`, mapping non-recording
/// [`Source`] variants to `net::ERR_FAILED`.
pub(crate) async fn lookup_recording(
    caching: &Caching,
    request: &CacheRequest,
    kept_out: Option<KeptOut>,
    url: &str,
) -> Result<RecordingLookup, CallError> {
    let source = caching.source(request, kept_out).await;
    classify_recording_source(source).map_err(|_| network_error(url, "net::ERR_FAILED"))
}

/// Headers that leave with `command` (or `paused`'s own headers when `command`
/// carries no header override).
pub(crate) fn outgoing_headers(
    paused: &PausedRequest,
    command: &ContinueRequest,
) -> Vec<(String, String)> {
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

/// Decoded outgoing request body from `command.post_data` or `paused`.
pub(crate) fn outgoing_body(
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

/// Captures an outgoing paused hop into a [`CacheRequest`] for `mode: "record"`
/// or response observation.
pub(crate) fn capture_outgoing_request(
    paused: &PausedRequest,
    method: &str,
    url: &str,
    command: &ContinueRequest,
) -> Option<CacheRequest> {
    let parsed_url = url::Url::parse(url).ok()?;
    let headers = outgoing_headers(paused, command);
    let body = outgoing_body(paused, command, url).unwrap_or_default();
    Some(CacheRequest::new(
        method,
        &parsed_url,
        &headers,
        Bytes::from(body),
    ))
}

/// Normalizes a completed hop's response head for recording/cache storage:
/// preserves original headers when `truncated` (`WARC-Truncated`), and strips
/// `Content-Encoding` / `Content-Length` when the body is decoded and complete.
pub(crate) fn recorded_response_head(head: ResponseHead, truncated: bool) -> ResponseHead {
    if truncated {
        head
    } else {
        ResponseHead {
            status: head.status,
            headers: cdp_response::strip_decoded_headers(head.headers),
        }
    }
}

/// Captures a completed hop into `caching` when `mode: "record"` is active,
/// returning the recording sequence number for optional late disconnect updates.
pub(crate) async fn record_completed_hop(
    caching: &Caching,
    request: CacheRequest,
    head: ResponseHead,
    body: Bytes,
    truncated: bool,
) -> Option<u64> {
    if !caching.recording() {
        return None;
    }
    let recorded_head = recorded_response_head(head, truncated);
    caching
        .record(request, recorded_head, body, truncated)
        .await
}

/// Notifies `observer` and/or captures a completed hop into `caching` when
/// `mode: "record"` is active, stripping decoded headers once when `!truncated`.
pub(crate) async fn record_observed_hop(
    caching: Option<&Caching>,
    observer: Option<&Observer>,
    request: CacheRequest,
    head: ResponseHead,
    body: &[u8],
    truncated: bool,
) -> Option<u64> {
    let caching = caching.filter(|caching| caching.recording());
    if caching.is_none() && observer.is_none() {
        return None;
    }
    let recorded_head = recorded_response_head(head, truncated);
    if let Some(observer) = observer {
        observer.on_page_request(&request, &recorded_head, body, truncated);
    }
    if let Some(caching) = caching {
        caching
            .record(
                request,
                recorded_head,
                Bytes::copy_from_slice(body),
                truncated,
            )
            .await
    } else {
        None
    }
}

/// Acquires the site navigation-gate [`Permit`] (when `navigation` is `Some`)
/// and then the mandatory proxy [`ProxyPermit`] for a live hop to `url` on
/// `driver` (Step 6), invoking `before_proxy` before proxy admission and
/// `check_lease` before and after each await.
///
/// If proxy admission or any lease recheck fails, every already-acquired Permit
/// is dropped immediately before returning.
pub(crate) async fn admit_live_hop<L>(
    driver: &PageDriver,
    navigation: Option<&Navigation>,
    url: &str,
    mut before_proxy: impl FnMut(),
    mut check_lease: impl FnMut() -> Result<(), L>,
) -> Result<AdmittedHop, HopAdmissionError<L>> {
    check_lease().map_err(HopAdmissionError::Lease)?;
    let site = match navigation {
        Some(navigation) => driver
            .admit(navigation)
            .await
            .map_err(HopAdmissionError::Gate)?,
        None => None,
    };
    if let Err(error) = check_lease() {
        drop(site);
        return Err(HopAdmissionError::Lease(error));
    }
    before_proxy();
    let proxy = match driver.proxy_permit(url).await {
        Ok(permit) => permit,
        Err(error) => {
            drop(site);
            return Err(HopAdmissionError::Proxy(error));
        }
    };
    if let Err(error) = check_lease() {
        drop(proxy);
        drop(site);
        return Err(HopAdmissionError::Lease(error));
    }
    Ok(AdmittedHop { site, proxy })
}

/// Captures the monotonic send instant of a gated hop when `driver` carries a
/// navigation gate and `clock` is available (Step 6).
pub(crate) fn capture_sent_at(
    driver: &PageDriver,
    clock: Option<Clock>,
) -> Option<tokio::time::Instant> {
    driver.value().gate().and(clock).map(|clock| clock.now())
}

/// Reports send-to-response latency to `driver`'s navigation gate when a send
/// instant was captured (Step 6, #1621).
pub(crate) async fn report_answered(
    driver: &PageDriver,
    clock: Option<Clock>,
    url: &str,
    sent_at: Option<tokio::time::Instant>,
) {
    if let (Some(sent), Some(clock)) = (sent_at, clock) {
        driver
            .answered(url, clock.now().saturating_duration_since(sent))
            .await;
    }
}

/// Whether the paused response `(url, paused, status)` is `driver`'s proxy
/// refusing the hop (the proxy-or-site rule on `Proxy-Status` and HTTP status).
pub(crate) fn is_proxy_response_refusal(
    driver: &PageDriver,
    url: &str,
    paused: &PausedRequest,
    status: u16,
) -> bool {
    driver.proxy().is_some_and(|proxy| {
        let proxy_status = paused.response_header(PROXY_STATUS);
        let answer = proxy.response(url, proxy_status);
        proxy.refusal(url, answer, Some(status))
    })
}

/// Reports a proxy refusal on a paused response, taking the hop's
/// [`ProxyPermit`] lazily via `take_permit` only when the response is a proxy
/// refusal. Returns `true` if a refusal was reported.
pub(crate) async fn report_proxy_response_refusal(
    driver: &PageDriver,
    url: &str,
    paused: &PausedRequest,
    status: u16,
    take_permit: impl FnOnce() -> Option<ProxyPermit>,
) -> bool {
    if !is_proxy_response_refusal(driver, url, paused, status) {
        return false;
    }
    if let Some(permit) = take_permit() {
        permit.refused().await;
        return true;
    }
    false
}

/// Whether a pre-response network failure `error` on `url` is `driver`'s proxy
/// refusing the hop (Step 6).
pub(crate) fn is_proxy_failure_refusal(driver: &PageDriver, url: &str, error: &NetError) -> bool {
    driver
        .proxy()
        .is_some_and(|proxy| proxy.refusal(url, proxy::Answer::Failure { error }, None))
}

/// Classifies a pre-response failure `error` on `url` against `driver`'s proxy
/// and awaits `permit.refused()` if the proxy refused the hop (Step 6).
/// Returns `true` if a refusal was reported.
pub(crate) async fn report_proxy_failure_refusal(
    driver: &PageDriver,
    url: &str,
    error: &NetError,
    permit: Option<ProxyPermit>,
) -> bool {
    let Some(permit) = permit else {
        return false;
    };
    if is_proxy_failure_refusal(driver, url, error) {
        permit.refused().await;
        return true;
    }
    false
}

/// Runs Step 7 pre-send Secret placeholder trust/domain checks for `url` on
/// `driver`.
pub(crate) fn admit_hop_secrets(
    driver: &PageDriver,
    url: &str,
    secrets: HopSecrets<'_>,
) -> Result<(), CallError> {
    match secrets {
        HopSecrets::Placeholders {
            placeholders,
            carries_body,
        } => placeholders.admit_driver(driver, url, carries_body),
        HopSecrets::Headers {
            placeholders,
            drop_authorization,
        } => placeholders.admit_for_hop(url, drop_authorization),
    }
}

/// Runs Step 7 domain checks for a replay redirect hop to `url`.
pub(crate) fn admit_replay_redirect_secrets(
    url: &str,
    secrets: HopSecrets<'_>,
) -> Result<(), CallError> {
    match secrets {
        HopSecrets::Placeholders {
            placeholders,
            carries_body,
        } => placeholders.admit(url, carries_body),
        HopSecrets::Headers {
            placeholders,
            drop_authorization,
        } => placeholders.admit_for_hop(url, drop_authorization),
    }
}

/// Resolves and fills `secrets` onto `command` for an admitted or replayed hop
/// to `url`.
pub(crate) async fn fill_hop_secrets(
    url: &str,
    paused: &PausedRequest,
    command: &mut ContinueRequest,
    secrets: HopSecrets<'_>,
) -> Result<(), CallError> {
    match secrets {
        HopSecrets::Placeholders {
            placeholders,
            carries_body,
        } => {
            placeholders
                .fill(url, carries_body, paused.headers(), command)
                .await
        }
        HopSecrets::Headers {
            placeholders,
            drop_authorization,
        } => {
            placeholders
                .fill_command_for_hop(url, drop_authorization, paused.headers(), command)
                .await
        }
    }
}

/// Resolves and fills `secrets` onto `command` after live-hop admission
/// (Step 7), invoking `rollback` to release acquired Permits if filling or the
/// post-fill `check_lease` fails.
pub(crate) async fn fill_admitted_hop_secrets<L>(
    url: &str,
    paused: &PausedRequest,
    command: &mut ContinueRequest,
    secrets: HopSecrets<'_>,
    rollback: impl FnOnce(),
    check_lease: impl FnOnce() -> Result<(), L>,
) -> Result<(), HopSecretFillError<L>> {
    if let Err(refused) = fill_hop_secrets(url, paused, command, secrets).await {
        rollback();
        return Err(HopSecretFillError::Refused(refused));
    }
    if let Err(lease) = check_lease() {
        rollback();
        return Err(HopSecretFillError::Lease(lease));
    }
    Ok(())
}

/// Runs Step 7 pre-send trust/domain admission and filling on an already-admitted
/// hop, invoking `rollback` to release acquired Permits on any refusal.
pub(crate) async fn admit_and_fill_admitted_hop_secrets(
    driver: &PageDriver,
    url: &str,
    paused: &PausedRequest,
    command: &mut ContinueRequest,
    secrets: HopSecrets<'_>,
    rollback: impl FnOnce(),
) -> Result<(), CallError> {
    if let Err(refused) = admit_hop_secrets(driver, url, secrets) {
        rollback();
        return Err(refused);
    }
    match fill_admitted_hop_secrets(url, paused, command, secrets, rollback, || {
        Ok::<(), Infallible>(())
    })
    .await
    {
        Ok(()) => Ok(()),
        Err(HopSecretFillError::Refused(refused)) => Err(refused),
        Err(HopSecretFillError::Lease(never)) => match never {},
    }
}

#[cfg(test)]
mod tests;
