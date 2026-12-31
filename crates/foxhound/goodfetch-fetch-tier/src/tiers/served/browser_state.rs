//! Browser-tier and live `light_browser` page state transitions on
//! [`super::Served`] (ADRs 0020, 0104, 0110, 0119, 0143, and 0148).

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use goodfetch_engine::CallError;
use goodfetch_page::BrowserRun;
use goodfetch_protocol::foxhound::provenance::{CertificateExceptionMark, EncodingProvenance};
use goodfetch_protocol::page::{BodyHandle, PageId};
use url::Url;

use super::super::http_tier::HttpTier;
use super::super::provenance::mark;
use super::{
    BorrowedAttemptKey, BrowserEntry, BrowserRead, LightEntry, LightPage, LiveLightSession,
    NotDocument, PageState, ReplacedBody, Served, escalate_or_refuse, lock, page_closed,
};
use crate::charset::Read;
use crate::choice::TierChoice;
use crate::gate::HandOver;
use crate::kept_responses::KeptResponses;
use crate::pending_bytes::PendingBytesGuard;

impl Served {
    /// Registers a newly opened `light_browser` page and links it to its
    /// owning attempt, preserving any browser-read or ownership state already
    /// recorded on `page_id`.
    pub(in crate::tiers) fn register_light_page(
        &self,
        page_id: &PageId,
        choice: &TierChoice,
        http: HttpTier,
        hand_over: &Arc<HandOver>,
        live: Option<LiveLightSession>,
    ) {
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        let light = Box::new(LightPage {
            choice: choice.clone(),
            escalated: None,
            http,
            hand_over: Arc::clone(hand_over),
            bodies: BTreeMap::new(),
            requests: 0,
            live,
        });
        let replaced = {
            let mut tables = lock(&self.tables);
            let owner = tables
                .attempts
                .get_key_value(lookup.as_lookup())
                .map(|(key, _)| key.clone());
            if let Some(key) = &owner
                && let Some(attempt) = tables.attempts.get_mut(key)
            {
                attempt.owned_pages.insert(page_id.clone());
            }
            match tables.pages.remove(page_id) {
                Some(PageState::Browser(entry)) => {
                    tables.pages.insert(
                        page_id.clone(),
                        PageState::Light(LightEntry {
                            light,
                            browser: entry.read,
                            own_browser: entry.own_browser,
                            owner: owner.or(entry.owner),
                            pending_bytes: entry.pending_bytes,
                        }),
                    );
                    None
                }
                Some(PageState::Light(mut entry)) => {
                    let old = std::mem::replace(&mut entry.light, light);
                    if entry.owner.is_none() {
                        entry.owner = owner;
                    }
                    tables
                        .pages
                        .insert(page_id.clone(), PageState::Light(entry));
                    Some(PageState::Light(LightEntry {
                        light: old,
                        browser: None,
                        own_browser: false,
                        owner: None,
                        pending_bytes: None,
                    }))
                }
                old @ (Some(PageState::Document(_)) | None) => {
                    tables.pages.insert(
                        page_id.clone(),
                        PageState::Light(LightEntry {
                            light,
                            browser: None,
                            own_browser: false,
                            owner,
                            pending_bytes: None,
                        }),
                    );
                    old
                }
            }
        };
        drop(replaced);
    }

    /// Attaches `live` to an early-registered `light_browser` page (preserving
    /// any `escalated`, `bodies`, `requests`, or browser-read state recorded
    /// during `before_navigation` / navigation), or promotes / inserts a fresh
    /// `LightPage` when `open_light` had no `before_navigate` hook.
    pub(in crate::tiers) fn finish_light_page(
        &self,
        page_id: &PageId,
        choice: &TierChoice,
        http: HttpTier,
        hand_over: &Arc<HandOver>,
        live: Option<LiveLightSession>,
    ) {
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        let dropped = {
            let mut tables = lock(&self.tables);
            let owner = tables
                .attempts
                .get_key_value(lookup.as_lookup())
                .map(|(key, _)| key.clone());
            if let Some(key) = &owner
                && let Some(attempt) = tables.attempts.get_mut(key)
            {
                attempt.owned_pages.insert(page_id.clone());
            }
            if let Some(PageState::Light(entry)) = tables.pages.get_mut(page_id) {
                if entry.owner.is_none() {
                    entry.owner = owner;
                }
                (std::mem::replace(&mut entry.light.live, live), None)
            } else {
                let light = Box::new(LightPage {
                    choice: choice.clone(),
                    escalated: None,
                    http,
                    hand_over: Arc::clone(hand_over),
                    bodies: BTreeMap::new(),
                    requests: 0,
                    live,
                });
                let (entry, stale) = match tables.pages.remove(page_id) {
                    Some(PageState::Browser(browser)) => (
                        LightEntry {
                            light,
                            browser: browser.read,
                            own_browser: browser.own_browser,
                            owner: owner.or(browser.owner),
                            pending_bytes: browser.pending_bytes,
                        },
                        None,
                    ),
                    stale @ (Some(PageState::Document(_) | PageState::Light(_)) | None) => (
                        LightEntry {
                            light,
                            browser: None,
                            own_browser: false,
                            owner,
                            pending_bytes: None,
                        },
                        stale,
                    ),
                };
                tables
                    .pages
                    .insert(page_id.clone(), PageState::Light(entry));
                (None, stale)
            }
        };
        drop(dropped);
    }

    /// Removes an early-registered `light_browser` page from `tables` and its
    /// owning attempt when `open_light` fails, panics, or is cancelled
    /// (ADR 0148: uses `lock_on_drop` for drop safety).
    pub(in crate::tiers) fn unregister_light_page_on_drop(
        &self,
        lookup: BorrowedAttemptKey<'_>,
        page_id: &PageId,
    ) {
        let removed = if let Some(mut tables) = self.tables.lock_on_drop() {
            let removed = if matches!(tables.pages.get(page_id), Some(PageState::Light(_))) {
                tables.pages.remove(page_id)
            } else {
                None
            };
            if let Some(attempt) = tables.attempts.get_mut(lookup.as_lookup()) {
                attempt.owned_pages.remove(page_id);
            }
            if let Some(owner) = removed.as_ref().and_then(PageState::owner)
                && let Some(attempt) = tables.attempts.get_mut(owner)
            {
                attempt.owned_pages.remove(page_id);
            }
            removed
        } else {
            None
        };
        if let Some(PageState::Light(entry)) = removed {
            if let Some(browser) = entry.browser
                && let Some((kept, _)) = browser.kept_responses
            {
                kept.end();
            }
            drop(entry.light);
        }
    }

    pub(in crate::tiers) fn light_escalated(&self, page_id: &PageId) -> Option<&'static str> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_light)
            .and_then(|entry| entry.light.escalated)
    }

    pub(in crate::tiers) fn light_exception(
        &self,
        page_id: &PageId,
        url: &str,
    ) -> Option<CertificateExceptionMark> {
        let parsed = Url::parse(url).ok()?;
        if parsed.scheme() != "https" {
            return None;
        }
        let host = parsed.host_str()?;
        let tables = lock(&self.tables);
        let entry = tables.pages.get(page_id)?.as_light()?;
        entry
            .light
            .live
            .as_ref()?
            .session
            .exception(host)
            .as_ref()
            .map(mark)
    }

    /// Atomically removes a browser or `light_browser` page from `tables` and
    /// its owning attempt, ending any kept-responses collector outside the
    /// lock and returning any held [`LightPage`] so the caller drops it after
    /// closing the CDP target.
    pub(in crate::tiers) fn take_browser_or_light(&self, page_id: &PageId) -> Option<LightPage> {
        let removed = {
            let mut tables = lock(&self.tables);
            if !matches!(
                tables.pages.get(page_id),
                Some(PageState::Browser(_) | PageState::Light(_))
            ) {
                return None;
            }
            let state = tables.pages.remove(page_id);
            if let Some(owner) = state.as_ref().and_then(PageState::owner)
                && let Some(attempt) = tables.attempts.get_mut(owner)
            {
                attempt.owned_pages.remove(page_id);
            }
            state
        };
        match removed {
            Some(PageState::Light(entry)) => {
                if let Some(browser) = entry.browser
                    && let Some((kept, _)) = browser.kept_responses
                {
                    kept.end();
                }
                Some(*entry.light)
            }
            Some(PageState::Browser(entry)) => {
                if let Some(read) = entry.read
                    && let Some((kept, _)) = read.kept_responses
                {
                    kept.end();
                }
                None
            }
            Some(PageState::Document(_)) | None => None,
        }
    }

    pub(in crate::tiers) fn release_light(&self, page_id: &PageId) {
        let Some(held) = self.take_browser_or_light(page_id) else {
            return;
        };
        if let Some(pages) = self.browser.get()
            && !held.hand_over.run().identity.owner().is_cancelled()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let pages = Arc::clone(pages);
            let page_id = page_id.clone();
            let run = Arc::clone(held.hand_over.run());
            run.identity.spawn(async move {
                pages.close(&page_id).await;
                drop(held);
            });
            return;
        }
        drop(held);
    }

    pub(in crate::tiers) fn record_own_browser_page(
        &self,
        lookup: BorrowedAttemptKey<'_>,
        page_id: &PageId,
        hand_over: &HandOver,
    ) {
        let mut tables = lock(&self.tables);
        let Some(owner_key) = tables
            .attempts
            .get_key_value(lookup.as_lookup())
            .map(|(key, _)| key.clone())
        else {
            return;
        };
        if let Some(attempt) = tables.attempts.get_mut(&owner_key) {
            attempt.owned_pages.insert(page_id.clone());
        }
        let kept = hand_over
            .kept_responses()
            .map(|kept| (kept.clone(), Arc::clone(hand_over.run())));
        match tables.pages.get_mut(page_id) {
            Some(PageState::Light(entry)) => {
                entry.own_browser = true;
                entry.owner = Some(owner_key);
                if let Some(kept) = kept {
                    entry
                        .browser
                        .get_or_insert_with(|| Box::new(BrowserRead::default()))
                        .kept_responses = Some(kept);
                }
            }
            Some(PageState::Browser(entry)) => {
                entry.own_browser = true;
                entry.owner = Some(owner_key);
                if let Some(kept) = kept {
                    entry
                        .read
                        .get_or_insert_with(|| Box::new(BrowserRead::default()))
                        .kept_responses = Some(kept);
                }
            }
            Some(PageState::Document(_)) => {}
            None => {
                let read = kept.map(|kept| {
                    Box::new(BrowserRead {
                        kept_responses: Some(kept),
                        ..BrowserRead::default()
                    })
                });
                tables.pages.insert(
                    page_id.clone(),
                    PageState::Browser(BrowserEntry {
                        read,
                        own_browser: true,
                        owner: Some(owner_key),
                        pending_bytes: None,
                    }),
                );
            }
        }
    }

    pub(in crate::tiers) fn browser_refused(&self, page_id: &PageId) -> Option<String> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::browser_read)
            .and_then(|read| read.refused.clone())
    }

    pub(in crate::tiers) fn browser_encoding(
        &self,
        page_id: &PageId,
        encoding: Option<&str>,
    ) -> Option<EncodingProvenance> {
        let own = lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::browser_read)
            .and_then(|read| read.own);
        let encoding = encoding
            .map(str::to_owned)
            .or_else(|| own.map(|read| read.encoding.name().to_owned()))?;
        Some(EncodingProvenance {
            encoding,
            source: own.map(|read| read.source.provenance()),
        })
    }

    pub(in crate::tiers) fn browser_ended_at(&self, page_id: &PageId) -> Option<String> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::browser_read)
            .and_then(|read| read.ended_at.clone())
    }

    pub(in crate::tiers) fn browser_kept_responses(
        &self,
        page_id: &PageId,
    ) -> Option<KeptResponses> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::browser_read)
            .and_then(|read| read.kept_responses.as_ref().map(|(kept, _)| kept.clone()))
    }

    /// Updates a browser or `light_browser` page's learned state while its
    /// owning attempt is live.
    fn learn_browser(
        &self,
        hand_over: &HandOver,
        page_id: &PageId,
        change: impl FnOnce(&mut BrowserRead),
    ) {
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        let mut tables = lock(&self.tables);
        let Some(owner_key) = tables
            .attempts
            .get_key_value(lookup.as_lookup())
            .map(|(key, _)| key.clone())
        else {
            return;
        };
        if let Some(attempt) = tables.attempts.get_mut(&owner_key) {
            attempt.owned_pages.insert(page_id.clone());
        }
        match tables.pages.get_mut(page_id) {
            Some(PageState::Light(entry)) => {
                if entry.owner.is_none() {
                    entry.owner = Some(owner_key);
                }
                change(
                    entry
                        .browser
                        .get_or_insert_with(|| Box::new(BrowserRead::default())),
                );
            }
            Some(PageState::Browser(entry)) => {
                if entry.owner.is_none() {
                    entry.owner = Some(owner_key);
                }
                change(
                    entry
                        .read
                        .get_or_insert_with(|| Box::new(BrowserRead::default())),
                );
            }
            Some(PageState::Document(_)) => {}
            None => {
                let mut read = BrowserRead::default();
                change(&mut read);
                tables.pages.insert(
                    page_id.clone(),
                    PageState::Browser(BrowserEntry {
                        read: Some(Box::new(read)),
                        own_browser: false,
                        owner: Some(owner_key),
                        pending_bytes: None,
                    }),
                );
            }
        }
    }

    pub(in crate::tiers) fn learn_browser_ended_at(
        &self,
        hand_over: &HandOver,
        page_id: &PageId,
        url: &str,
    ) {
        self.learn_browser(hand_over, page_id, |read| {
            read.ended_at = Some(url.to_owned());
        });
    }

    pub(in crate::tiers) fn learn_browser_refused(
        &self,
        hand_over: &HandOver,
        page_id: &PageId,
        refused: String,
    ) {
        self.learn_browser(hand_over, page_id, |read| {
            read.refused = Some(refused);
        });
    }

    pub(in crate::tiers) fn learn_browser_not_document(
        &self,
        hand_over: &HandOver,
        page_id: &PageId,
        not_document: NotDocument,
    ) {
        self.learn_browser(hand_over, page_id, |read| {
            read.not_document = Some(not_document);
        });
    }

    pub(in crate::tiers) fn clear_browser_not_document(
        &self,
        hand_over: &HandOver,
        page_id: &PageId,
    ) {
        self.learn_browser(hand_over, page_id, |read| {
            read.not_document = None;
        });
    }

    pub(in crate::tiers) fn record_browser_own_document(
        &self,
        hand_over: &HandOver,
        page_id: &PageId,
        found: Option<Read>,
        guard: PendingBytesGuard,
    ) {
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        let dropped_guard = {
            let mut tables = lock(&self.tables);
            let Some(owner_key) = tables
                .attempts
                .get_key_value(lookup.as_lookup())
                .map(|(key, _)| key.clone())
            else {
                drop(tables);
                drop(guard);
                return;
            };
            if let Some(attempt) = tables.attempts.get_mut(&owner_key) {
                attempt.owned_pages.insert(page_id.clone());
            }
            match tables.pages.get_mut(page_id) {
                Some(PageState::Light(entry)) => {
                    if entry.owner.is_none() {
                        entry.owner = Some(owner_key);
                    }
                    let read = entry
                        .browser
                        .get_or_insert_with(|| Box::new(BrowserRead::default()));
                    read.not_document = None;
                    read.own = found;
                    entry.pending_bytes.replace(guard)
                }
                Some(PageState::Browser(entry)) => {
                    if entry.owner.is_none() {
                        entry.owner = Some(owner_key);
                    }
                    let read = entry
                        .read
                        .get_or_insert_with(|| Box::new(BrowserRead::default()));
                    read.not_document = None;
                    read.own = found;
                    entry.pending_bytes.replace(guard)
                }
                Some(PageState::Document(_)) => Some(guard),
                None => {
                    tables.pages.insert(
                        page_id.clone(),
                        PageState::Browser(BrowserEntry {
                            read: Some(Box::new(BrowserRead {
                                own: found,
                                ..BrowserRead::default()
                            })),
                            own_browser: false,
                            owner: Some(owner_key),
                            pending_bytes: Some(guard),
                        }),
                    );
                    None
                }
            }
        };
        drop(dropped_guard);
    }

    /// Detaches browser-read and pending-bytes state for `page_id` on
    /// `page.close` (#4865), ending any kept-responses collector outside the
    /// lock. Removes a `Browser` entry completely; for a `Light` page, clears
    /// browser-read, own-browser, and pending-bytes state while keeping
    /// `PageState::Light` owned by its attempt so `close_light`,
    /// `release_light`, or `AttemptPages::drop` still reclaims its
    /// [`LightPage`].
    pub(in crate::tiers) fn detach_browser_page(&self, page_id: &PageId) {
        let (kept, dropped_pending, dropped_browser) = {
            let mut tables = lock(&self.tables);
            match tables.pages.get_mut(page_id) {
                Some(PageState::Browser(_)) => {
                    if let Some(PageState::Browser(entry)) = tables.pages.remove(page_id) {
                        if let Some(owner) = &entry.owner
                            && let Some(attempt) = tables.attempts.get_mut(owner)
                        {
                            attempt.owned_pages.remove(page_id);
                        }
                        let mut read = entry.read;
                        let kept = read
                            .as_mut()
                            .and_then(|read| read.kept_responses.take())
                            .map(|(kept, _)| kept);
                        (kept, entry.pending_bytes, read)
                    } else {
                        (None, None, None)
                    }
                }
                Some(PageState::Light(entry)) => {
                    entry.own_browser = false;
                    let pending = entry.pending_bytes.take();
                    let mut browser = entry.browser.take();
                    let kept = browser
                        .as_mut()
                        .and_then(|read| read.kept_responses.take())
                        .map(|(kept, _)| kept);
                    (kept, pending, browser)
                }
                Some(PageState::Document(_)) | None => (None, None, None),
            }
        };
        drop(dropped_pending);
        drop(dropped_browser);
        if let Some(kept) = kept {
            kept.end();
        }
    }

    /// Replaces a browser or `light_browser` page's stored non-document
    /// response body, if any. Returns `true` when `page_id` holds a
    /// non-document response so the caller skips injecting HTML via
    /// `document.write`.
    pub(in crate::tiers) fn replace_browser_not_document_body(
        &self,
        page_id: &PageId,
        body: Bytes,
    ) -> bool {
        let mut tables = lock(&self.tables);
        if let Some(browser) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::browser_read_mut)
            && let Some(not_document) = &mut browser.not_document
        {
            if let Some(doc) = &mut not_document.selected_doc {
                *doc = doc.with_body(body.clone());
            }
            not_document.body = body;
            return true;
        }
        false
    }

    /// Stores replaced main-document response bytes on a live browser page so
    /// subsequent `response.body` calls see the `after_response` replacement
    /// rather than the original CDP network bytes (ADR 0104).
    pub(in crate::tiers) fn replace_browser_body(
        &self,
        page_id: &PageId,
        request_id: String,
        body: Bytes,
        encoding: goodfetch_engine::run_files::BodyEncodingHint<'_>,
        run: Arc<BrowserRun>,
    ) {
        let replaced = ReplacedBody {
            request_id,
            body,
            document_encoding: encoding.document_encoding.map(str::to_owned),
            content_type: encoding.content_type.map(str::to_owned),
            run,
        };
        let mut tables = lock(&self.tables);
        match tables.pages.get_mut(page_id) {
            Some(PageState::Browser(entry)) => {
                entry
                    .read
                    .get_or_insert_with(|| Box::new(BrowserRead::default()))
                    .replaced_body = Some(replaced);
            }
            Some(PageState::Light(entry)) => {
                entry
                    .browser
                    .get_or_insert_with(|| Box::new(BrowserRead::default()))
                    .replaced_body = Some(replaced);
            }
            Some(PageState::Document(_)) => {}
            None => {
                tables.pages.insert(
                    page_id.clone(),
                    PageState::Browser(BrowserEntry {
                        read: Some(Box::new(BrowserRead {
                            replaced_body: Some(replaced),
                            ..BrowserRead::default()
                        })),
                        own_browser: false,
                        owner: None,
                        pending_bytes: None,
                    }),
                );
            }
        }
    }

    /// Allocates the next `page.request` ID on the live `light_browser` page
    /// `page_id`, or `closed` if it has already closed.
    pub(in crate::tiers) fn next_light_request(
        &self,
        page_id: &PageId,
    ) -> Result<String, CallError> {
        let mut tables = lock(&self.tables);
        let Some(entry) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_light_mut)
        else {
            return Err(page_closed(page_id));
        };
        entry.light.requests += 1;
        Ok(format!("light-request-{}", entry.light.requests))
    }

    /// Keeps `body`, the response body of `page_id`'s `page.request`
    /// `request_id`, for `response.body`.
    pub(in crate::tiers) fn keep_light_body(
        &self,
        page_id: &PageId,
        request_id: String,
        body: BodyHandle,
    ) {
        if let Some(entry) = lock(&self.tables)
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_light_mut)
        {
            entry.light.bodies.insert(request_id, body);
        }
    }

    /// Records `call` as the escalation of the live `light_browser` page
    /// `page_id` under `auto`, or returns `browser_required` when forced.
    pub(in crate::tiers) fn unserved_light(
        &self,
        page_id: &PageId,
        call: &'static str,
    ) -> CallError {
        let mut tables = lock(&self.tables);
        let Some(entry) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_light_mut)
        else {
            return page_closed(page_id);
        };
        escalate_or_refuse(&entry.light.choice, &mut entry.light.escalated, call, false)
    }
}
