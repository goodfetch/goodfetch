//! The browser tier's document reader (spec #579; ADR 0119): the
//! interception settings Foxhound sets on a handler's browser page, no
//! part of its value (ADR 0087), so the browser reads each document as the
//! document tiers read it and never starts a download.
//!
//! - A response whose type is no HTML or XHTML document, its type its
//!   `Content-Type`'s or, with none, the one Chromium's sniffer gives its
//!   body, is read whole at the interception and its navigation stopped:
//!   the page holds no document, whose calls fail with
//!   `response_not_document`, and `response.body` reads the bytes kept.
//! - The crawl request's own document is first judged by its Label's
//!   `crawl.content_types`, as the document tiers judge it: a type it does
//!   not take, of a response that would reach the handler, is stopped from
//!   its head alone, its body unread, and its request ends `skipped`.
//! - A document is read in ADR 0119's order: where `fetch.encoding` (the
//!   crawl request's own document only) or a valid UTF-8 body that
//!   declares nothing decides, the browser is given that charset; a BOM,
//!   the `Content-Type` charset and a `<meta>` the browser reads itself.
//!   The handler's response keeps the site's headers either way.
//!
//! A handler's own navigations are not judged by `crawl.content_types`.

use std::sync::Arc;

use bytes::Bytes;
use goodfetch_encoding::Kind;
use goodfetch_engine::response_limits::Limits;
use goodfetch_page::BrowserRun;
use goodfetch_page::page_value::{DocumentReader, ReadDocument, Reading};
use url::Url;

use super::{BorrowedAttemptKey, Served, lock};
use crate::chain::{self, Stop};
use crate::charset::{self, Read, Source};
use crate::content_types::{Accepts, declared, is_document, typed};
use crate::gate::HandOver;
use crate::refresh::{self, Refresh};

/// What the document reader learned of one browser page's documents.
#[derive(Clone, Default)]
pub(super) struct BrowserRead {
    /// The type of its crawl request's own document, when its Label does
    /// not take it: its request ends `skipped`.
    pub(super) refused: Option<String>,
    /// The encoding its crawl request's own document was read in, and
    /// where that came from; none when only the browser's guess read it.
    pub(super) own: Option<Read>,
    /// While the page holds no document: what its response was.
    pub(super) not_document: Option<NotDocument>,
    /// The URL of the last main-frame document it reached, its own or a
    /// later one a script or the handler navigated to.
    pub(super) ended_at: Option<String>,
    /// Kept responses collected for this browser page's attempt, so
    /// `response.body` serves them (ADRs 0110 and 0121).
    pub(super) kept_responses: Option<(crate::kept_responses::KeptResponses, Arc<BrowserRun>)>,
}

/// A response a browser page holds instead of a document.
#[derive(Clone)]
pub(super) struct NotDocument {
    /// Its type.
    pub(super) content_type: String,
    /// The browser's ID of its request, by which `response.body` asks.
    pub(super) request_id: String,
    /// Its body, after any content coding.
    pub(super) body: Bytes,
    /// The Run its body is stored in once `response.body` asks.
    pub(super) run: Arc<BrowserRun>,
}

/// The document reader of the browser pages one attempt hands over.
pub(super) struct BrowserReader {
    pub(super) served: Arc<Served>,
    pub(super) hand_over: Arc<HandOver>,
}

impl std::fmt::Debug for BrowserReader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BrowserReader")
            .field("run", self.hand_over.run().identity.id())
            .finish_non_exhaustive()
    }
}

impl BrowserReader {
    /// Changes what the page `document` is on learned, as `change` says, while
    /// its owning attempt is still live.
    fn learn(&self, document: &ReadDocument<'_>, change: impl FnOnce(&mut BrowserRead)) {
        let lookup = BorrowedAttemptKey::from_hand_over(&self.hand_over);
        let mut pages = lock(&self.served.pages);
        let Some(owned) = pages.by_attempt.get_mut(lookup.as_lookup()) else {
            return;
        };
        owned.browser.insert(document.page_id.clone());
        change(pages.browser.entry(document.page_id.clone()).or_default());
    }

    /// Records the crawl request's own browser document read and binds its
    /// pending-bytes guard to the page's owning attempt. Bodies exceeding
    /// `network.max_body_size` are discarded by `stage_read_paused` as
    /// `StagedBody::PastLimit` and are never charged past `max_body_size`
    /// (spec #2194; #3250).
    fn record_own_document(&self, document: &ReadDocument<'_>, body: &[u8], found: Option<Read>) {
        if self.hand_over.is_navigation_cancelled() {
            return;
        }
        let limits = Limits::of_run(self.hand_over.run().identity.settings());
        let decoded = u64::try_from(body.len()).unwrap_or(u64::MAX);
        let declared = header_content_length(document.headers);
        let charged = if limits
            .judge_decoded(document.url, decoded, declared)
            .is_ok()
        {
            decoded
        } else {
            0
        };
        let guard = self.hand_over.attempt_bytes.body_fetched(charged);
        let lookup = BorrowedAttemptKey::from_hand_over(&self.hand_over);
        let mut pages = lock(&self.served.pages);
        if let Some(owned) = pages.by_attempt.get_mut(lookup.as_lookup()) {
            owned.browser.insert(document.page_id.clone());
            let read = pages.browser.entry(document.page_id.clone()).or_default();
            read.not_document = None;
            read.own = found;
            pages.pending_bytes.insert(document.page_id.clone(), guard);
        }
    }

    /// Turns a followable refresh directive on the crawl request's own document
    /// into [`Reading::Redirect`] (or [`Reading::Abort`] when `fetch.redirect.max`
    /// is exceeded, ADR 0118).
    fn follow_refresh(&self, url: &Url, refresh: &Refresh) -> Option<Reading> {
        let following = &self.hand_over.of_run.following;
        if !chain::follows(refresh, following.refresh_max_delay, url) {
            return None;
        }
        match self.hand_over.browser_chain.check_limit(url, following.max) {
            Ok(()) => {
                self.hand_over
                    .browser_chain
                    .stage_refresh(url.clone(), refresh.url.clone());
                Some(Reading::Redirect(refresh.url.to_string()))
            }
            Err(error) => {
                let message = error.message().to_owned();
                self.hand_over.browser_stop.record(Stop::failed(error));
                Some(Reading::Abort(message))
            }
        }
    }
    fn record_not_document(
        &self,
        document: &ReadDocument<'_>,
        essence: String,
        body: &[u8],
    ) -> Reading {
        let limits = Limits::of_run(self.hand_over.run().identity.settings());
        let decoded = u64::try_from(body.len()).unwrap_or(u64::MAX);
        let declared = header_content_length(document.headers);
        if let Err(exceeded) = limits.judge_decoded(document.url, decoded, declared) {
            if document.own {
                self.hand_over
                    .browser_stop
                    .record(Stop::failed(exceeded.error()));
                return Reading::Abort(exceeded.error().message().to_owned());
            }
            return Reading::Stop;
        }
        let not_document = NotDocument {
            content_type: essence,
            request_id: document.request_id.to_owned(),
            body: Bytes::copy_from_slice(body),
            run: Arc::clone(self.hand_over.run()),
        };
        self.learn(document, |read| read.not_document = Some(not_document));
        Reading::Stop
    }
}

impl DocumentReader for BrowserReader {
    fn read(&self, document: &ReadDocument<'_>, body: Option<&[u8]>) -> Reading {
        self.learn(document, |read| {
            read.ended_at = Some(document.url.to_owned());
        });
        let following = &self.hand_over.of_run.following;
        let parsed_url = Url::parse(document.url).ok();
        let refresh_allowed =
            document.own && following.refresh && !following.handled.contains(&document.status);
        let header = document
            .headers
            .iter()
            .find(|(name, _)| name == "content-type")
            .map(|(_, value)| value.as_str());
        let declared_type = declared(header);
        let path = parsed_url
            .as_ref()
            .map(|url| url.path().to_owned())
            .unwrap_or_default();
        let (essence, charset) = match (declared_type, body) {
            (Some(header), _) => typed(Some(header), &[], &path),
            (None, None) => return Reading::Body,
            (None, Some(body)) => typed(None, body, &path),
        };
        if document.own {
            if let Some(kept) = &self.hand_over.kept_responses {
                kept.exclude_own_document(document.request_id);
            }
            let accepts = Accepts {
                types: self.hand_over.content_types.clone(),
                handled: following.handled.clone(),
            };
            if let Some(refused) = accepts.refused(document.status, &essence) {
                self.learn(document, |read| read.refused = Some(refused));
                return Reading::Stop;
            }
        }
        // Check `Refresh` headers only after `crawl.content_types` accepts the
        // response, matching HTTP's `chain.rs` order (ADRs 0118 and 0119).
        if refresh_allowed
            && (body.is_none() || declared_type.is_none())
            && let Some(url) = &parsed_url
            && let Some(refresh) = document
                .headers
                .iter()
                .filter(|(name, _)| name == "refresh")
                .find_map(|(_, value)| refresh::parse(value, url))
            && let Some(action) = self.follow_refresh(url, &refresh)
        {
            return action;
        }
        let Some(body) = body else {
            return Reading::Body;
        };
        if !is_document(&essence) {
            return self.record_not_document(document, essence, body);
        }
        let forced = self.hand_over.encoding.filter(|_| document.own);
        let found = charset::read(body, Kind::of(&essence), charset.as_deref(), forced);
        if refresh_allowed && let Some(url) = &parsed_url {
            let html: std::borrow::Cow<'_, str> = match found {
                Some(Read { encoding, .. }) if encoding != encoding_rs::UTF_8 => {
                    encoding.decode(body).0
                }
                _ => String::from_utf8_lossy(body),
            };
            let work = self.hand_over.run().identity.metrics().counted_work();
            if let Some(refresh) = self.hand_over.untouched.markup_refresh(url, &html, work)
                && let Some(action) = self.follow_refresh(url, &refresh)
            {
                return action;
            }
        }
        if document.own {
            self.record_own_document(document, body, found);
        } else {
            self.learn(document, |read| {
                read.not_document = None;
            });
        }
        match found {
            Some(Read {
                encoding,
                source: Source::Setting | Source::Utf8,
            }) => Reading::Charset(encoding.name().to_owned()),
            _ => Reading::AsItCame,
        }
    }
}

fn header_content_length(headers: &[(String, String)]) -> Option<u64> {
    headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.trim().parse::<u64>().ok())
}
