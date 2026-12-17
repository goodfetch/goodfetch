//! Step 5 of a page's pipeline: the Run's Response cache and a replaying
//! Run's Response recording (ADR 0046), asked through its Session's
//! `Caching`, the engine's, which the HTTP tier's transport asks alike, so
//! an entry one tier stored is served to the other where the key matches.
//!
//! A request is judged as it leaves, with the Session's cookies the
//! browser would add, which keep a credentialed request in the Session's
//! own partition. A fresh entry, or one the recording holds, answers it
//! with no request, its content coding decoded, since the browser takes a
//! fulfilled body as it is; a stale one sends it with the cache's
//! conditions, and a 304 answering them serves the stored body. A response
//! the cache stores pauses on its way back, and its body, as the browser
//! decoded it, is stored with its head less its `Content-Encoding` and
//! `Content-Length`, so either tier serves it as it reads. A request to a
//! host reached through a certificate exception, or carrying a resolved
//! secret, is answered from the cache only where its outcome allows, and
//! never stored.
//!
//! A request a service worker answers never pauses on its page, so it is a
//! miss. A main-frame navigation whose page has a navigation gate or a
//! document reader (a handler's page), and a service worker's request when
//! a gate may judge the navigation it carries, go on to the network: the
//! gate and the reader judge what the site sends.
//!
//! Size: step 5 (Response cache and Response recording) of a page's pipeline,
//! kept together so request-stage lookup, response-stage storage and 304
//! revalidation share one implementation.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_engine::CallError;
use goodfetch_engine::mask::Scope;
use goodfetch_engine::response_cache::{
    CacheRequest, EntryScope, KeptOut, ResponseHead, Source, Stale,
};
use goodfetch_engine::response_limits::Decoding;
use goodfetch_engine::response_recording::not_recorded_error;
use goodfetch_protocol::page::PageResponse;
use goodfetch_protocol::page::route::{AbortReason, RouteFetched};

use super::super::answers::Reply;
use super::{COOKIE, Held, PageContext, ReadBody, Routed, Sender, Stage, Taken, lock};
use crate::cdp::driver::cdp_response;
use crate::cdp::{ContinueRequest, Header, NetworkId, PausedRequest};
use crate::errors::{network_error, truncated};
use crate::proxy::{self, PROXY_STATUS};

/// The response header naming a body's content codings.
const CONTENT_ENCODING: &str = "content-encoding";

/// The response headers a body served decoded no longer matches.
const DECODED_AWAY: [&str; 2] = [CONTENT_ENCODING, "content-length"];

/// Main-frame cache-hit and observation metadata applied before `fulfill_whole`
/// delivers a stored or recorded response to the browser (ADR 0123).
pub(super) struct ServedNavigation {
    cache_hit: bool,
    observation: super::super::NavigationObservation,
}

/// A request sent on to the network whose response the cache may store,
/// or answers once a 304 revalidated its stale entry.
pub(super) struct Storing {
    /// Its network ID, by which its failure drops it.
    pub(super) network_id: Option<NetworkId>,
    pub(super) request: CacheRequest,
    pub(super) kept_out: Option<KeptOut>,
    /// The stale entry its conditions name.
    pub(super) stale: Option<Stale>,
    /// Whether this request is a document navigation.
    pub(super) navigation: bool,
    /// Scope tag to store the response under (e.g. `EntryScope::wall_refetch`).
    pub(super) scope: EntryScope,
}

impl Storing {
    /// Whether the load the network ID `network_id` names sent it.
    pub(super) fn sent_as(&self, network_id: &str) -> bool {
        self.network_id.as_ref().map(NetworkId::as_str) == Some(network_id)
    }
}

/// A request as the cache is asked about it.
struct Asked {
    request: CacheRequest,
    kept_out: Option<KeptOut>,
}

/// What [`PageContext::answered_from_store`] did with a paused response.
enum StoreOutcome {
    /// Fulfilled the paused response from the cache.
    Answered,
    /// Read the response body once (and staged its outcome for page events).
    ReadBody,
    /// Left the response body unread, returning any body already read before
    /// this stage (for example by the navigation gate).
    Unread(Option<ReadBody>),
}

impl PageContext {
    /// Clears any recorded-response truncation tracking for this page.
    pub(super) fn clear_recorded_responses(&self) {
        lock(&self.recorded_responses).clear();
    }

    /// Tracks `network_id -> sequence` (bounded to 256 entries) so a later
    /// disconnect can mark the recorded exchange truncated.
    fn note_recorded_response(&self, network_id: &NetworkId, sequence: u64) {
        let mut recorded = lock(&self.recorded_responses);
        if recorded.len() >= 256
            && let Some(oldest) = recorded.keys().next().cloned()
        {
            recorded.remove(&oldest);
        }
        recorded.insert(network_id.as_str().to_owned(), sequence);
    }

    /// Whether `url` is answered from the Run's Response recording rather than
    /// reached live (ADR 0105, issue 801).
    pub(super) fn replays_url(&self, url: &str) -> bool {
        self.state
            .caching
            .as_ref()
            .is_some_and(|caching| caching.replays_url(url))
    }

    /// Marks a response answered from the Response cache in Provenance (when
    /// `provenance.log` is on, allocating nothing when off) and charges
    /// `cache_hits` through `ledger::charging` from held Slices (ADRs 0046
    /// and 0140, issue 803).
    async fn record_cache_hit(
        &self,
        method: &str,
        url: &str,
        status: u16,
        fetched_at: std::time::SystemTime,
        run_id: Option<&goodfetch_protocol::run::RunId>,
    ) {
        if let Some(charging) = &self.run.charging {
            let _ = charging
                .charge(goodfetch_protocol::usage::CACHE_HITS, 1)
                .await;
        }
        if !self.run.lists.trace.logs_provenance() {
            return;
        }
        let mut origin = serde_json::json!({ "kind": "response_cache" });
        if let Ok(ts) = goodfetch_protocol::point_in_time::to_rfc3339(fetched_at) {
            origin["fetched_at"] = serde_json::json!(ts);
        }
        if let Some(run_id) = run_id {
            origin["run_id"] = serde_json::json!(run_id.as_str());
        }
        let mut entry = serde_json::json!({
            "action": "response_cache",
            "method": method,
            "url": url,
            "status": status,
            "origin": origin,
        });
        if let Some(page_id) = self.sender.page_id() {
            entry["page_id"] = serde_json::json!(page_id);
        }
        crate::trace::provenance(&self.run.lists.trace, entry).await;
    }

    /// Serves a fresh cache hit and records its Usage and Provenance.
    async fn serve_fresh_hit(
        &self,
        held: &Held,
        hit: goodfetch_engine::response_cache::Hit,
    ) -> bool {
        let (status, fetched_at, run_id) = (hit.head.status, hit.fetched_at, hit.run_id);
        let served = self
            .serve_with_observation(
                held,
                hit.head,
                &hit.body,
                Some(ServedNavigation {
                    cache_hit: true,
                    observation: super::super::NavigationObservation::At(fetched_at),
                }),
            )
            .await;
        if served {
            self.record_cache_hit(
                held.method(),
                held.url(),
                status,
                fetched_at,
                run_id.as_ref(),
            )
            .await;
        }
        served
    }

    async fn serve_recorded(
        &self,
        held: &Held,
        served: &goodfetch_engine::response_cache::Served,
        recorded_at: Option<std::time::SystemTime>,
    ) -> Result<bool, CallError> {
        let observation = recorded_at.map_or(
            super::super::NavigationObservation::Unknown,
            super::super::NavigationObservation::At,
        );
        if self
            .serve_with_observation(
                held,
                served.head.clone(),
                &served.body,
                Some(ServedNavigation {
                    cache_hit: false,
                    observation,
                }),
            )
            .await
        {
            self.record_recording_provenance(held, served.head.status, recorded_at)
                .await;
            return Ok(true);
        }
        let error = network_error(held.url(), "net::ERR_CONTENT_DECODING_FAILED");
        if held.navigation {
            self.state.leave(error.clone());
        }
        self.fail(held.paused.id(), AbortReason::Failed).await;
        Err(error)
    }

    /// Serves a 304-revalidated cache hit and records its Usage and Provenance.
    pub(super) async fn serve_revalidated_hit(
        &self,
        paused: &PausedRequest,
        method: &str,
        navigation: bool,
        hit: goodfetch_engine::response_cache::Hit,
    ) -> bool {
        let (status, fetched_at, run_id) = (hit.head.status, hit.fetched_at, hit.run_id);
        let answered = self
            .answer_with_observation(
                paused,
                method,
                navigation,
                hit.head,
                &hit.body,
                Some(ServedNavigation {
                    cache_hit: true,
                    observation: super::super::NavigationObservation::At(fetched_at),
                }),
            )
            .await;
        if answered {
            self.record_cache_hit(method, paused.url(), status, fetched_at, run_id.as_ref())
                .await;
        }
        answered
    }

    /// Marks a response answered from the Run's Response recording in the
    /// Run trace's Provenance log when `provenance.log` is on, allocating
    /// nothing when off (`E5.formatting_off`, ADRs 0105 and 0140, issue 802).
    async fn record_recording_provenance(
        &self,
        held: &Held,
        status: u16,
        recorded_at: Option<std::time::SystemTime>,
    ) {
        if !self.run.lists.trace.logs_provenance() {
            return;
        }
        let mut origin = serde_json::json!({ "kind": "response_recording" });
        if let Some(at) = recorded_at
            && let Ok(ts) = goodfetch_protocol::point_in_time::to_rfc3339(at)
        {
            origin["recorded_at"] = serde_json::json!(ts);
        }
        let mut entry = serde_json::json!({
            "action": "response_recording",
            "method": held.method(),
            "url": held.url(),
            "status": status,
            "origin": origin,
        });
        if let Some(page_id) = self.sender.page_id() {
            entry["page_id"] = serde_json::json!(page_id);
        }
        crate::trace::provenance(&self.run.lists.trace, entry).await;
    }

    /// Records the observation timestamp for a route-fulfilled main-frame
    /// navigation (ADR 0123) and, on a replaying Run with an HTTP `Date`
    /// header, registers that timestamp so the document's JS `Date` starts
    /// from it (ADR 0105, issue 801).
    pub(super) async fn note_routed_document_date(
        &self,
        held: &Held,
        fulfillment: &super::Fulfillment,
        already_fetched: bool,
    ) {
        if !held.navigation {
            return;
        }
        let network_id = held.paused.network_id().map(NetworkId::as_str);
        if !self.replays_url(held.url()) {
            self.state
                .note_navigation_observation(network_id, super::super::NavigationObservation::Live);
            return;
        }
        let headers: Vec<(String, String)> = fulfillment
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let http_date = goodfetch_engine::response_recording::http_date_from_headers(&headers);
        if let Some(at) = http_date {
            self.state.note_navigation_observation(
                network_id,
                super::super::NavigationObservation::At(at),
            );
        } else if !already_fetched {
            self.state.note_navigation_observation(
                network_id,
                super::super::NavigationObservation::Unknown,
            );
        }
        let Some(millis) =
            http_date.and_then(goodfetch_engine::response_recording::system_time_millis)
        else {
            return;
        };
        let snippet = goodfetch_engine::response_recording::routed_date_script(held.url(), millis);
        if let Err(failure) = self.cdp.add_init_script_opening(snippet).await {
            tracing::debug!(%failure, "routed document Date init script was not installed");
        }
    }

    /// Answers `held`, which `command` sends on, from the Session's
    /// sources when one holds its response: whether it did. Else, when
    /// the cache holds it stale, `command` carries its conditions; and when
    /// its response may be stored, `command` pauses it on its way back.
    ///
    /// # Errors
    ///
    /// While replaying a Response recording: `response_not_recorded` for a
    /// missing navigation, `response_truncated` for a recorded cut
    /// navigation, or `navigation_failed` if a recorded body cannot be
    /// decoded.
    pub(super) async fn served_from_cache(
        &self,
        held: &Held,
        command: &mut ContinueRequest,
    ) -> Result<bool, CallError> {
        if held.navigation {
            self.state.note_navigation_observation(
                held.paused.network_id().map(NetworkId::as_str),
                super::super::NavigationObservation::Live,
            );
        }
        let Some(caching) = self.state.caching.clone() else {
            return Ok(false);
        };
        let replaying = caching.replays_url(held.url());
        let recording = caching.recording();
        if !replaying && !recording && !self.consults_cache(held) {
            return Ok(false);
        }
        if !caching.takes(held.method()) {
            return Ok(false);
        }
        let Some(asked) = self.asked(held, Some(command), replaying).await else {
            if replaying {
                let error = network_error(held.url(), "net::ERR_FAILED");
                if held.navigation {
                    self.state.leave(error.clone());
                }
                self.fail(held.paused.id(), AbortReason::Failed).await;
                return Err(error);
            }
            return Ok(false);
        };
        if let Some(domain) = self.state.wall_refetch_domain()
            && !replaying
        {
            self.queue_wall_refetch_store(held, command, asked, &domain);
            return Ok(false);
        }
        let stale = match caching.source(&asked.request, asked.kept_out).await {
            Source::Routed(served) => {
                return Ok(self.serve(held, served.head, &served.body).await);
            }
            Source::Recorded {
                served,
                recorded_at,
            } => return self.serve_recorded(held, &served, recorded_at).await,
            Source::RecordedCut(served) => {
                let expected = cdp_response::declared_length(&cdp_response::headers_of_list(
                    &served.head.headers,
                ));
                let received = u64::try_from(served.body.len()).unwrap_or(u64::MAX);
                self.fail(held.paused.id(), AbortReason::Failed).await;
                if held.navigation {
                    let error = truncated(held.url(), received, expected);
                    self.state.leave(error.clone());
                    return Err(error);
                }
                return Ok(true);
            }
            Source::NotRecorded(miss) => {
                if held.navigation {
                    let error = not_recorded_error(&miss);
                    self.state.leave(error.clone());
                    self.fail(held.paused.id(), AbortReason::BlockedByClient)
                        .await;
                    return Err(error);
                }
                self.fail(held.paused.id(), AbortReason::Failed).await;
                return Ok(true);
            }
            Source::Fresh(hit) => return Ok(self.serve_fresh_hit(held, hit).await),
            Source::Network if caching.may_store(&asked.request, asked.kept_out) => None,
            Source::Network => return Ok(false),
            Source::Stale(stale) => {
                command.headers = Some(conditional(sent(held, command), &stale.conditions));
                Some(stale)
            }
        };
        command.intercept_response = true;
        lock(&self.storing).insert(
            held.paused.id().clone(),
            Storing {
                network_id: held.paused.network_id().cloned(),
                request: asked.request,
                kept_out: asked.kept_out,
                stale,
                navigation: held.navigation,
                scope: EntryScope::default(),
            },
        );
        Ok(false)
    }

    /// Answers a route's `route.fetch()` from the Run's Response recording
    /// when replaying, so even fetched routes never touch the network.
    pub(super) async fn fetch_from_recording(
        &self,
        held: &Held,
        stage: &mut Stage,
    ) -> (Result<Reply, CallError>, Option<Routed>) {
        let Some(caching) = self.state.caching.clone() else {
            self.fail(held.paused.id(), AbortReason::Failed).await;
            return (
                Err(network_error(held.url(), "net::ERR_FAILED")),
                Some(Routed::Ended),
            );
        };
        let Some(asked) = self.asked(held, None, true).await else {
            self.fail(held.paused.id(), AbortReason::Failed).await;
            return (
                Err(network_error(held.url(), "net::ERR_FAILED")),
                Some(Routed::Ended),
            );
        };
        match caching.source(&asked.request, asked.kept_out).await {
            Source::Recorded {
                served,
                recorded_at,
            } => {
                self.record_recording_provenance(held, served.head.status, recorded_at)
                    .await;
                let Some((status, headers, decoded)) =
                    self.decoded(held.url(), served.head.clone(), &served.body)
                else {
                    self.fail(held.paused.id(), AbortReason::Failed).await;
                    return (
                        Err(network_error(
                            held.url(),
                            "net::ERR_CONTENT_DECODING_FAILED",
                        )),
                        Some(Routed::Ended),
                    );
                };
                if held.navigation {
                    self.state.note_navigation_observation(
                        held.paused.network_id().map(NetworkId::as_str),
                        recorded_at.map_or(
                            super::super::NavigationObservation::Unknown,
                            super::super::NavigationObservation::At,
                        ),
                    );
                }
                let map = header_map(&headers);
                let decoded = Bytes::from(decoded);
                let body_base64 = BASE64.encode(&decoded);
                let reply = Reply::Fetched(RouteFetched {
                    status,
                    status_text: String::new(),
                    headers: map,
                    body: body_base64.clone(),
                });
                *stage = Stage::Fetched {
                    taken: Taken::Body {
                        status,
                        headers,
                        body: decoded,
                        body_base64,
                    },
                    carried: None,
                };
                (Ok(reply), None)
            }
            Source::RecordedCut(served) => {
                let expected = cdp_response::declared_length(&cdp_response::headers_of_list(
                    &served.head.headers,
                ));
                let received = u64::try_from(served.body.len()).unwrap_or(u64::MAX);
                self.fail(held.paused.id(), AbortReason::Failed).await;
                (
                    Err(truncated(held.url(), received, expected)),
                    Some(Routed::Ended),
                )
            }
            Source::NotRecorded(miss) => {
                self.fail(held.paused.id(), AbortReason::BlockedByClient)
                    .await;
                (Err(not_recorded_error(&miss)), Some(Routed::Ended))
            }
            _ => {
                self.fail(held.paused.id(), AbortReason::Failed).await;
                (
                    Err(network_error(held.url(), "net::ERR_FAILED")),
                    Some(Routed::Ended),
                )
            }
        }
    }

    /// Lets the response paused at `paused` go on, stored and/or recorded
    /// first when `storing` waits for it; a 304 answering a stale entry's
    /// conditions is answered with the stored body instead. `already_read`
    /// carries the body when the navigation gate read it already so no second
    /// `Fetch.getResponseBody` is issued.
    pub(super) async fn stored_or_sent_on(
        &self,
        paused: &PausedRequest,
        storing: Option<Storing>,
        already_read: Option<ReadBody>,
    ) {
        let mut read = already_read;
        if let Some(storing) = storing
            && paused.responded()
        {
            if cdp_response::redirects(paused.status()) {
                if let Some(caching) = self.state.caching.as_ref()
                    && caching.recording()
                {
                    let head = ResponseHead {
                        status: paused.status(),
                        headers: paused.response_header_list(),
                    };
                    caching
                        .record(storing.request, head, Bytes::new(), false)
                        .await;
                }
            } else {
                match self.answered_from_store(paused, storing, read.take()).await {
                    StoreOutcome::Answered => return,
                    StoreOutcome::ReadBody => {
                        self.continue_response(paused.id()).await;
                        return;
                    }
                    StoreOutcome::Unread(unread) => read = unread,
                }
            }
        }
        if let Some(read) = read {
            self.stage_read_paused(paused, &read);
        } else {
            self.stage_response_body(paused).await;
        }
        self.continue_response(paused.id()).await;
    }

    /// Whether the cache's sources answer `held`'s requests: a page's
    /// navigation its gate or its reader judges, and a service worker's
    /// request whose navigation a gate may judge, are the site's to answer.
    fn consults_cache(&self, held: &Held) -> bool {
        let gated = self.driver.value().gate().is_some();
        if held.navigation {
            return !gated && self.driver.reader().is_none();
        }
        !(gated && matches!(self.sender, Sender::ServiceWorker { .. }))
    }

    /// `held`, sent on with `command`, as the cache is asked about it, the
    /// cookies the browser adds for its URL included; none when its body
    /// or (when not replaying) the browser's cookies cannot be read.
    async fn asked(
        &self,
        held: &Held,
        command: Option<&ContinueRequest>,
        replaying: bool,
    ) -> Option<Asked> {
        let url = url::Url::parse(held.url()).ok()?;
        let body = match command.and_then(|command| command.post_data.as_ref()) {
            Some(encoded) => BASE64.decode(encoded.as_bytes()).ok()?,
            None => match &held.overrides.post_data {
                Some(encoded) => BASE64.decode(encoded.as_bytes()).ok()?,
                None if held.paused.has_body() => held.paused.body()?,
                None => Vec::new(),
            },
        };
        let cookies = if replaying {
            String::new()
        } else {
            match self.cdp.cookie_header(held.url()).await {
                Ok(cookies) => cookies,
                Err(failure) => {
                    tracing::debug!(
                        ?failure,
                        "the browser named no cookies, so the request goes on past the cache"
                    );
                    return None;
                }
            }
        };
        let not_cookie = |name: &str| !name.eq_ignore_ascii_case(COOKIE);
        let mut headers: Vec<(String, String)> =
            match command.and_then(|command| command.headers.as_ref()) {
                Some(sent) => sent
                    .iter()
                    .filter(|header| not_cookie(&header.name))
                    .map(|header| (header.name.clone(), header.value.clone()))
                    .collect(),
                None => match &held.overrides.headers {
                    Some(sent) => sent
                        .iter()
                        .filter(|(name, _)| not_cookie(name))
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect(),
                    None => held
                        .paused
                        .headers()
                        .iter()
                        .filter(|(name, _)| not_cookie(name))
                        .map(|(name, value)| (name.to_owned(), value.to_owned()))
                        .collect(),
                },
            };
        if !cookies.is_empty() {
            headers.push((COOKIE.to_owned(), cookies));
        }
        let kept_out = self.kept_out(&url, &headers, &body);
        Some(Asked {
            request: CacheRequest::new(held.method(), &url, &headers, Bytes::from(body)),
            kept_out,
        })
    }

    /// Why a response to the request to `url` with `headers` and `body`
    /// is never stored: a declared Effect's body is running, its host is
    /// reached through a certificate exception, or it carries a resolved
    /// secret.
    fn kept_out(
        &self,
        url: &url::Url,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Option<KeptOut> {
        if self.state.caching.as_ref().is_some_and(|c| c.in_effect()) {
            return Some(KeptOut::Effect);
        }
        let excepted = url.scheme() == "https"
            && url
                .host_str()
                .zip(self.driver.relay())
                .is_some_and(|(host, relay)| relay.custom_tls(&host.to_ascii_lowercase()));
        if excepted {
            return Some(KeptOut::CertificateException);
        }
        let masks = self.run.secrets.mask().masks();
        let carries = |bytes: &[u8]| matches!(masks.apply_bytes(bytes, Scope::Kept), Cow::Owned(_));
        let secret = carries(url.as_str().as_bytes())
            || headers.iter().any(|(_, value)| carries(value.as_bytes()))
            || carries(body);
        secret.then_some(KeptOut::ResolvedSecret)
    }

    /// Answers `held` with `stored` and `body`, a stored response: whether
    /// it did. A main-frame document is handed to its page as the site's,
    /// and a service worker's request is traced as one it sent.
    pub(super) async fn serve(&self, held: &Held, stored: ResponseHead, body: &[u8]) -> bool {
        self.serve_with_observation(held, stored, body, None).await
    }

    /// Answers `held` with `stored` and `body`, recording any main-frame
    /// cache-hit flag and observation time strictly before `fulfill_whole`
    /// sends the response to the browser.
    async fn serve_with_observation(
        &self,
        held: &Held,
        stored: ResponseHead,
        body: &[u8],
        nav: Option<ServedNavigation>,
    ) -> bool {
        let Some((status, headers, decoded)) = self.decoded(held.url(), stored, body) else {
            return false;
        };
        let decoded = Bytes::from(decoded);
        if held.navigation {
            if let Some(nav) = nav {
                if nav.cache_hit {
                    self.state.mark_navigation_cache_hit();
                }
                self.state.note_navigation_observation(
                    held.paused.network_id().map(NetworkId::as_str),
                    nav.observation,
                );
            }
            if let Some(on_document) = &self.state.on_document {
                on_document.received(held.url(), &self.state.engine_requests);
            }
            *lock(&self.document) = Arc::from(held.url());
            self.state
                .prepare_page_scriptlets(&self.cdp, held.url())
                .await;
        }
        self.stage_fulfilled(
            held.paused.network_id(),
            held.navigation,
            held.method(),
            held.url(),
            status,
            &decoded,
        );
        if !self
            .fulfill_whole(held.paused.id(), status, headers, &decoded)
            .await
            && held.navigation
        {
            self.state.note_navigation_observation(
                held.paused.network_id().map(NetworkId::as_str),
                super::super::NavigationObservation::Live,
            );
        }
        self.trace_service_worker(held, None);
        true
    }

    /// Queues a Wall-refetch response for Response-cache storage tagged with
    /// `EntryScope::wall_refetch(&domain)` without reading the cache (ADR 0052:123).
    fn queue_wall_refetch_store(
        &self,
        held: &Held,
        command: &mut ContinueRequest,
        asked: Asked,
        domain: &str,
    ) {
        if self
            .state
            .caching
            .as_ref()
            .is_some_and(|caching| caching.may_store(&asked.request, asked.kept_out))
        {
            command.intercept_response = true;
            lock(&self.storing).insert(
                held.paused.id().clone(),
                Storing {
                    network_id: held.paused.network_id().cloned(),
                    request: asked.request,
                    kept_out: asked.kept_out,
                    stale: None,
                    navigation: held.navigation,
                    scope: EntryScope::wall_refetch(domain),
                },
            );
        }
    }

    fn response_head_with_cookies(
        &self,
        paused: &PausedRequest,
        network_id: Option<&NetworkId>,
    ) -> ResponseHead {
        let mut response_headers = paused.response_header_list();
        if !response_headers
            .iter()
            .any(|(name, _)| name == "set-cookie")
        {
            for value in self
                .state
                .take_set_cookie(network_id.map(NetworkId::as_str))
            {
                response_headers.push(("set-cookie".to_owned(), value));
            }
        }
        ResponseHead {
            status: paused.status(),
            headers: response_headers,
        }
    }

    /// Records a live browser-tier document read by `read_document` when
    /// `Response recording` is active (`mode: "record"`), preserving original
    /// headers when `truncated` is true (`WARC-Truncated: disconnect`) and
    /// stripping decoded headers when complete. Never writes to the Response
    /// cache on cut documents (ADR 0105, #4915).
    pub(super) async fn record_live_document(
        &self,
        paused: &PausedRequest,
        storing: Storing,
        body: &[u8],
        truncated: bool,
    ) {
        let Some(caching) = self.state.caching.as_ref() else {
            return;
        };
        if !caching.recording() {
            return;
        }
        let head = self.response_head_with_cookies(paused, storing.network_id.as_ref());
        let recorded_head = if truncated {
            head
        } else {
            ResponseHead {
                status: head.status,
                headers: without_codings(head.headers),
            }
        };
        let body_bytes = Bytes::copy_from_slice(body);
        if let Some(sequence) = caching
            .record(storing.request, recorded_head, body_bytes, truncated)
            .await
            && !truncated
            && let Some(network_id) = storing.network_id.as_ref()
        {
            self.note_recorded_response(network_id, sequence);
        }
    }

    /// Records a paused response whose body has already been read once into
    /// `read`, marking `truncated = true` if the body failed to read or fell
    /// short of `Content-Length` (ADR 0105, #4915).
    pub(super) async fn record_live_read_body(
        &self,
        paused: &PausedRequest,
        storing: Storing,
        read: &ReadBody,
    ) {
        match read {
            ReadBody::Whole(bytes) => {
                let headers = cdp_response::headers_of_list(&paused.response_header_list());
                let short = cdp_response::short_of_declared(
                    Some(&storing.request.method),
                    paused.status(),
                    &headers,
                    bytes.len(),
                );
                self.record_live_document(paused, storing, bytes, short)
                    .await;
            }
            ReadBody::PastAMessage | ReadBody::Missing => {
                self.record_live_document(paused, storing, &[], true).await;
            }
        }
    }

    /// Stores the response paused at `paused` for `storing`'s request,
    /// or answers it with the stored body a 304 revalidated: whether it
    /// answered it, read its body once, or left it unread.
    async fn answered_from_store(
        &self,
        paused: &PausedRequest,
        storing: Storing,
        already_read: Option<ReadBody>,
    ) -> StoreOutcome {
        let Some(caching) = self.state.caching.as_ref() else {
            return StoreOutcome::Unread(already_read);
        };
        let status = paused.status();
        let head = self.response_head_with_cookies(paused, storing.network_id.as_ref());
        if status == 304
            && let Some(stale) = storing.stale
        {
            let Some(hit) = caching.revalidated(stale, &storing.request, &head).await else {
                tracing::debug!(
                    url.origin = goodfetch_engine::log::origin(paused.url()),
                    "a stale entry left the cache before its 304 came: the 304 goes on as it came"
                );
                return StoreOutcome::Unread(already_read);
            };
            return if self
                .serve_revalidated_hit(paused, &storing.request.method, storing.navigation, hit)
                .await
            {
                StoreOutcome::Answered
            } else {
                StoreOutcome::Unread(already_read)
            };
        }
        let recording = caching.recording();
        let store_in_cache = caching.stores(&storing.request, &head, storing.kept_out);
        if !recording && !store_in_cache {
            return StoreOutcome::Unread(already_read);
        }
        // The browser gives the body decoded: the head stored says so.
        let read = match already_read {
            Some(read) => read,
            None => self.read_paused_body(paused.id()).await,
        };
        match read {
            ReadBody::Whole(body_bytes) => {
                self.store_read_body(
                    caching,
                    paused,
                    storing,
                    head,
                    body_bytes,
                    (recording, store_in_cache),
                )
                .await;
                StoreOutcome::ReadBody
            }
            ReadBody::PastAMessage => {
                self.stage_read_paused(paused, &ReadBody::PastAMessage);
                if recording {
                    caching
                        .record(storing.request, head, Bytes::new(), true)
                        .await;
                }
                StoreOutcome::ReadBody
            }
            ReadBody::Missing => {
                if recording {
                    caching
                        .record(storing.request, head, Bytes::new(), true)
                        .await;
                }
                StoreOutcome::ReadBody
            }
        }
    }

    /// Stages, records, and/or caches a paused response body that was read
    /// whole once (`answered_from_store`).
    async fn store_read_body(
        &self,
        caching: &goodfetch_engine::response_cache::Caching,
        paused: &PausedRequest,
        storing: Storing,
        head: ResponseHead,
        body_bytes: Bytes,
        (recording, store_in_cache): (bool, bool),
    ) {
        let headers = cdp_response::headers_of_list(&head.headers);
        let short = cdp_response::short_of_declared(
            Some(&storing.request.method),
            head.status,
            &headers,
            body_bytes.len(),
        );
        let decoded_head = ResponseHead {
            status: head.status,
            headers: without_codings(head.headers.clone()),
        };
        self.stage_read_paused_with_headers(paused, &headers, &ReadBody::Whole(body_bytes.clone()));
        if recording {
            let recorded_head = if short {
                head.clone()
            } else {
                decoded_head.clone()
            };
            if let Some(sequence) = caching
                .record(
                    storing.request.clone(),
                    recorded_head,
                    body_bytes.clone(),
                    short,
                )
                .await
                && !short
                && let Some(network_id) = storing.network_id.as_ref()
            {
                self.note_recorded_response(network_id, sequence);
            }
        }
        if store_in_cache && !short {
            if self.is_blocked(paused.url(), &head, &body_bytes, storing.navigation)
                && !caching.stores(&storing.request, &head, Some(KeptOut::Blocked))
            {
                return;
            }
            if storing.navigation {
                // Hold main-frame navigations until Block classification,
                // Page check and consent handling pass so a failed page never
                // enters the cache (ADRs 0006, 0046, 0048).
                *lock(&self.state.pending_cache) = Some(super::super::PendingCacheStore {
                    network_id: storing.network_id.map(|id| id.as_str().to_owned()),
                    request: storing.request,
                    head: decoded_head,
                    body: body_bytes,
                    scope: storing.scope,
                });
            } else {
                caching
                    .store_scoped(&storing.request, &decoded_head, body_bytes, &storing.scope)
                    .await;
            }
        }
    }

    /// Whether the Product's Block classifier names a Block cause for this
    /// site response, keeping challenge and refusal pages out of the Response
    /// cache with no extra document read (ADRs 0046, 0053, 0140; #871).
    fn is_blocked(&self, url: &str, head: &ResponseHead, body: &[u8], navigation: bool) -> bool {
        let html = head.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("content-type") && value.to_ascii_lowercase().contains("html")
        });
        if !navigation && head.status < 400 && !html {
            return false;
        }
        let headers = cdp_response::headers_of_list(&head.headers);
        let party = self.driver.proxy().map_or(proxy::Party::Site, |proxy| {
            let proxy_status = headers.get(PROXY_STATUS).map(String::as_str);
            proxy::party(proxy.response(url, proxy_status))
        });
        if party == proxy::Party::Proxy {
            return false;
        }
        let response = PageResponse {
            url: url.to_owned(),
            status: head.status,
            status_text: String::new(),
            headers,
            encoding: None,
            request_id: String::new(),
            from_service_worker: false,
            redirect_chain: Vec::new(),
        };
        let matched: Vec<&str> = self
            .state
            .blocks
            .markers(head.status)
            .iter()
            .copied()
            .filter(|marker| contains_ascii_case_insensitive(body, marker.as_bytes()))
            .collect();
        let markup = matched.join("\n");
        self.state
            .blocks
            .classify(&response, party, &markup)
            .is_some()
    }

    /// Answers `paused` with `head` and `body`, recording any main-frame
    /// cache-hit flag and observation time strictly before `fulfill_whole`
    /// sends the response to the browser.
    pub(super) async fn answer_with_observation(
        &self,
        paused: &PausedRequest,
        method: &str,
        navigation: bool,
        head: ResponseHead,
        body: &[u8],
        nav: Option<ServedNavigation>,
    ) -> bool {
        let Some((status, headers, decoded)) = self.decoded(paused.url(), head, body) else {
            return false;
        };
        let decoded = Bytes::from(decoded);
        if navigation && let Some(nav) = nav {
            if nav.cache_hit {
                self.state.mark_navigation_cache_hit();
            }
            self.state.note_navigation_observation(
                paused.network_id().map(NetworkId::as_str),
                nav.observation,
            );
        }
        self.stage_fulfilled(
            paused.network_id(),
            navigation,
            method,
            paused.url(),
            status,
            &decoded,
        );
        if !self
            .fulfill_whole(paused.id(), status, headers, &decoded)
            .await
            && navigation
        {
            self.state.note_navigation_observation(
                paused.network_id().map(NetworkId::as_str),
                super::super::NavigationObservation::Live,
            );
        }
        true
    }

    /// The status, headers and body the browser is answered with for
    /// `head` and `body`, a stored response to `url`: its content codings
    /// decoded under the Run's limits; none when they do not decode.
    fn decoded(
        &self,
        url: &str,
        head: ResponseHead,
        body: &[u8],
    ) -> Option<(u16, Vec<Header>, Vec<u8>)> {
        let codings = head
            .headers
            .iter()
            .filter(|(name, _)| name == CONTENT_ENCODING)
            .map(|(_, value)| value.as_str());
        let mut decoding = Decoding::new(url, codings, self.response_limits);
        let decoded = decoding.push(body).and_then(|()| decoding.finish());
        let decoded = match decoded {
            Ok(decoded) => decoded,
            Err(failure) => {
                tracing::debug!(
                    ?failure,
                    url.origin = goodfetch_engine::log::origin(url),
                    "a stored body did not decode: the request goes on to the network"
                );
                return None;
            }
        };
        let headers = without_codings(head.headers)
            .into_iter()
            .map(|(name, value)| Header { name, value })
            .collect();
        Some((head.status, headers, decoded))
    }
}

/// `headers`, names in lower case, less those a decoded body no longer
/// matches.
fn without_codings(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .filter(|(name, _)| !DECODED_AWAY.contains(&name.as_str()))
        .collect()
}

/// The headers `held` leaves with as `command` sends it on, without the
/// cookies the browser adds.
fn sent(held: &Held, command: &ContinueRequest) -> Vec<Header> {
    command.headers.clone().unwrap_or_else(|| {
        held.paused
            .headers()
            .iter()
            .map(|(name, value)| Header {
                name: name.to_owned(),
                value: value.to_owned(),
            })
            .collect()
    })
}

/// `sent` with `conditions` in place of any header of their names.
fn conditional(mut sent: Vec<Header>, conditions: &[(String, String)]) -> Vec<Header> {
    sent.retain(|header| {
        !conditions
            .iter()
            .any(|(name, _)| header.name.eq_ignore_ascii_case(name))
    });
    sent.extend(conditions.iter().map(|(name, value)| Header {
        name: name.clone(),
        value: value.clone(),
    }));
    sent
}

/// Whether `haystack` contains `needle`, matching ASCII letters
/// case-insensitively without allocating a lowercased copy of `haystack`.
fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// Joins `headers` into a lowercase-keyed map, repeated values separated by
/// `\n`, as `RouteFetched` and `PageResponse` represent them.
fn header_map(headers: &[Header]) -> BTreeMap<String, String> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for header in headers {
        map.entry(header.name.to_ascii_lowercase())
            .and_modify(|existing| {
                existing.push('\n');
                existing.push_str(&header.value);
            })
            .or_insert_with(|| header.value.clone());
    }
    map
}

#[cfg(test)]
mod tests;
