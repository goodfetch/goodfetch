//! Per-attempt ownership guards, zero-allocation lookup keys, attempt/Run
//! reclamation, and live table counts for [`super::Served`] (ADR 0148).

use std::borrow::Borrow;
use std::collections::BTreeSet;
use std::sync::Arc;

use goodfetch_page::BrowserRun;
use goodfetch_protocol::page::{PageAttempt, PageId};
use goodfetch_protocol::run::RunId;

use super::{PageState, Served, TableCounts, lock};
use crate::gate::HandOver;
use crate::pending_bytes::AttemptBytes;
use crate::sync::Mutex;
use crate::use_signals::UseSignals;

/// Borrowed lookup view for [`AttemptKey`] so read-path `BTreeMap` lookups
/// allocate zero `String`s on Shared paths F1 and C7 (STYLE.md).
pub(in crate::tiers) trait AttemptKeyLookup {
    fn key_parts(&self) -> (&str, &str, u64);
}

impl PartialEq for dyn AttemptKeyLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl Eq for dyn AttemptKeyLookup + '_ {}

impl PartialOrd for dyn AttemptKeyLookup + '_ {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for dyn AttemptKeyLookup + '_ {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key_parts().cmp(&other.key_parts())
    }
}

/// Borrowed attempt key used for zero-allocation lookups against
/// `BTreeMap<AttemptKey, _>`.
#[derive(Clone, Copy, Debug)]
pub(in crate::tiers) struct BorrowedAttemptKey<'a> {
    run_id: &'a str,
    crawl_request_id: &'a str,
    lease_epoch: u64,
}

impl<'a> BorrowedAttemptKey<'a> {
    pub(in crate::tiers) fn from_hand_over(hand_over: &'a HandOver) -> Self {
        Self {
            run_id: hand_over.run().identity.id().as_str(),
            crawl_request_id: hand_over.crawl_request.as_str(),
            lease_epoch: hand_over.lease_epoch,
        }
    }

    pub(super) fn from_attempt(run_id: &'a RunId, attempt: &'a PageAttempt) -> Self {
        Self {
            run_id: run_id.as_str(),
            crawl_request_id: attempt.crawl_request_id.as_str(),
            lease_epoch: attempt.lease_epoch,
        }
    }

    pub(super) fn as_lookup(&self) -> &(dyn AttemptKeyLookup + 'a) {
        self
    }
}

impl AttemptKeyLookup for BorrowedAttemptKey<'_> {
    fn key_parts(&self) -> (&str, &str, u64) {
        (self.run_id, self.crawl_request_id, self.lease_epoch)
    }
}

/// Key identifying one live crawl attempt in [`super::super::FetchTiers`].
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct AttemptKey {
    run_id: Arc<str>,
    crawl_request_id: Arc<str>,
    lease_epoch: u64,
}

impl Clone for AttemptKey {
    fn clone(&self) -> Self {
        Self {
            run_id: Arc::clone(&self.run_id),
            crawl_request_id: Arc::clone(&self.crawl_request_id),
            lease_epoch: self.lease_epoch,
        }
    }
}

impl AttemptKey {
    pub(super) fn from_hand_over(hand_over: &HandOver) -> Self {
        Self {
            run_id: Arc::from(hand_over.run().identity.id().as_str()),
            crawl_request_id: Arc::from(hand_over.crawl_request.as_str()),
            lease_epoch: hand_over.lease_epoch,
        }
    }

    pub(super) fn matches_run(&self, run_id: &RunId) -> bool {
        self.run_id.as_ref() == run_id.as_str()
    }
}

impl AttemptKeyLookup for AttemptKey {
    fn key_parts(&self) -> (&str, &str, u64) {
        (&self.run_id, &self.crawl_request_id, self.lease_epoch)
    }
}

impl<'a> Borrow<dyn AttemptKeyLookup + 'a> for AttemptKey {
    fn borrow(&self) -> &(dyn AttemptKeyLookup + 'a) {
        self
    }
}

/// Live hand-over state and owned pages for one crawl attempt.
pub(super) struct AttemptEntry {
    pub(super) hand_over: Arc<HandOver>,
    /// Monotonic token counter for active [`OwnOpening`] guards on this attempt.
    pub(super) next_own_token: u64,
    /// Active hand-overs during `open_browser_session` or `open_browser`,
    /// keyed by monotonic token so out-of-order drops during a tier race plus
    /// escalation never clear a newer opening's `own_hand_over`.
    pub(super) own_hand_overs: Vec<(u64, Arc<HandOver>)>,
    /// Every `PageId` owned by this attempt across document, `light_browser`,
    /// and browser tiers.
    pub(super) owned_pages: BTreeSet<PageId>,
}

/// Scoped guard registering an active `own_hand_over` for one attempt while its
/// own browser session or crawl page opens.
pub(in crate::tiers) struct OwnOpening {
    served: Arc<Served>,
    entry: Option<(AttemptKey, u64)>,
}

impl OwnOpening {
    pub(in crate::tiers) fn enter(
        served: &Arc<Served>,
        lookup: BorrowedAttemptKey<'_>,
        hand_over: Arc<HandOver>,
    ) -> Self {
        let entry = served.register_own_hand_over(lookup, hand_over);
        Self {
            served: Arc::clone(served),
            entry,
        }
    }
}

impl Drop for OwnOpening {
    fn drop(&mut self) {
        if let Some((key, token)) = self.entry.take() {
            self.served.unregister_own_hand_over_on_drop(&key, token);
        }
    }
}

/// RAII guard cleaning up an early-registered `LightPage` if `open_light`
/// fails, panics, or is cancelled while `open_browser` runs (ADR 0148).
pub(in crate::tiers) struct EarlyLightPageGuard<'a> {
    served: &'a Served,
    hand_over: &'a HandOver,
    page_id: Mutex<Option<PageId>>,
}

impl<'a> EarlyLightPageGuard<'a> {
    pub(in crate::tiers) fn new(served: &'a Served, hand_over: &'a HandOver) -> Self {
        Self {
            served,
            hand_over,
            page_id: Mutex::new(None),
        }
    }

    pub(in crate::tiers) fn track(&self, page_id: PageId) {
        *lock(&self.page_id) = Some(page_id);
    }

    pub(in crate::tiers) fn disarm(&self) -> Option<PageId> {
        lock(&self.page_id).take()
    }
}

impl Drop for EarlyLightPageGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut slot) = self.page_id.lock_on_drop()
            && let Some(page_id) = slot.take()
        {
            self.served.unregister_light_page_on_drop(
                BorrowedAttemptKey::from_hand_over(self.hand_over),
                &page_id,
            );
        }
    }
}

/// Ownership guard for one crawl attempt's pages across every tier.
///
/// Created once per attempt via [`super::super::FetchTiers::attempt_pages`] and
/// dropped when the attempt ends (normally, on panic, or on abrupt Run stop),
/// reclaiming every table entry owned by that attempt.
#[must_use = "the attempt's pages and table entries are reclaimed when this is dropped"]
pub struct AttemptPages {
    served: Arc<Served>,
    key: AttemptKey,
    run: Arc<BrowserRun>,
    attempt_bytes: AttemptBytes,
}

/// RAII guard returned by [`AttemptPages::scoped_hand_over`] that restores the
/// attempt's previous [`HandOver`] when dropped (safe on cancellation or panic
/// unwinding, ADR 0148).
#[must_use = "the attempt's previous hand-over is restored when this is dropped"]
pub struct HandOverScope {
    served: Arc<Served>,
    key: AttemptKey,
    previous: Option<Arc<HandOver>>,
}

impl Drop for HandOverScope {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take()
            && let Some(mut tables) = self.served.tables.lock_on_drop()
            && let Some(entry) = tables.attempts.get_mut(&self.key)
        {
            entry.hand_over = previous;
        }
    }
}

impl AttemptPages {
    /// Updates the attempt's live [`HandOver`] (for example, once
    /// `before_request` Hooks add secret headers).
    pub fn update_hand_over(&self, hand_over: Arc<HandOver>) {
        if let Some(entry) = lock(&self.served.tables).attempts.get_mut(&self.key) {
            entry.hand_over = hand_over;
        }
    }

    /// Replaces the attempt's live [`HandOver`] for the lifetime of the
    /// returned guard (for example, attaching a browser-sample `Capture`),
    /// restoring the previous [`HandOver`] on exit, cancellation, or panic.
    pub fn scoped_hand_over(&self, hand_over: Arc<HandOver>) -> HandOverScope {
        let previous = lock(&self.served.tables)
            .attempts
            .get_mut(&self.key)
            .map(|entry| std::mem::replace(&mut entry.hand_over, hand_over));
        HandOverScope {
            served: Arc::clone(&self.served),
            key: self.key.clone(),
            previous,
        }
    }
}

impl Drop for AttemptPages {
    fn drop(&mut self) {
        self.served.reclaim_attempt(&self.key, &self.run);
        self.attempt_bytes.release_all();
    }
}

impl Served {
    fn register_own_hand_over(
        &self,
        lookup: BorrowedAttemptKey<'_>,
        hand_over: Arc<HandOver>,
    ) -> Option<(AttemptKey, u64)> {
        let mut tables = lock(&self.tables);
        let key = tables
            .attempts
            .get_key_value(lookup.as_lookup())
            .map(|(key, _)| key.clone())?;
        let slot = tables.attempts.get_mut(&key)?;
        let token = slot.next_own_token;
        slot.next_own_token += 1;
        slot.own_hand_overs.push((token, hand_over));
        Some((key, token))
    }

    fn unregister_own_hand_over_on_drop(&self, key: &AttemptKey, token: u64) {
        if let Some(mut tables) = self.tables.lock_on_drop()
            && let Some(entry) = tables.attempts.get_mut(key)
        {
            entry.own_hand_overs.retain(|(active, _)| *active != token);
        }
    }

    /// Registers one crawl attempt under `(RunId, crawl_request_id, lease_epoch)`
    /// and returns the [`AttemptPages`] guard that owns every page opened for it
    /// until dropped.
    pub(in crate::tiers) fn register_attempt(
        self: &Arc<Self>,
        hand_over: Arc<HandOver>,
    ) -> AttemptPages {
        let key = AttemptKey::from_hand_over(&hand_over);
        let run = Arc::clone(hand_over.run());
        let attempt_bytes = hand_over.attempt_bytes.clone();
        lock(&self.tables).attempts.insert(
            key.clone(),
            AttemptEntry {
                hand_over,
                next_own_token: 0,
                own_hand_overs: Vec::new(),
                owned_pages: BTreeSet::new(),
            },
        );
        AttemptPages {
            served: Arc::clone(self),
            key,
            run,
            attempt_bytes,
        }
    }

    /// Looks up the live [`HandOver`] for `(run, attempt)`, preferring the
    /// active `own_hand_over` (carrying per-navigation `KeptResponses`) when
    /// `own` is true.
    pub(in crate::tiers) fn lookup_attempt(
        &self,
        run: &RunId,
        attempt: &PageAttempt,
        own: bool,
    ) -> Option<Arc<HandOver>> {
        let lookup = BorrowedAttemptKey::from_attempt(run, attempt);
        let tables = lock(&self.tables);
        let entry = tables.attempts.get(lookup.as_lookup())?;
        if own && let Some((_, own_hand_over)) = entry.own_hand_overs.last() {
            return Some(Arc::clone(own_hand_over));
        }
        Some(Arc::clone(&entry.hand_over))
    }

    /// Live entry counts across [`Served`]'s per-attempt and per-page tables.
    pub(in crate::tiers) fn table_counts(&self) -> TableCounts {
        let tables = lock(&self.tables);
        let mut counts = TableCounts {
            by_attempt: tables.attempts.len(),
            ..TableCounts::default()
        };
        for state in tables.pages.values() {
            match state {
                PageState::Document(doc) => {
                    counts.open += 1;
                    if !doc.links.is_empty() {
                        counts.links += 1;
                    }
                    if doc.use_signals != UseSignals::default() {
                        counts.use_signals += 1;
                    }
                    if doc.replay.is_some() {
                        counts.replays += 1;
                    }
                    if doc.pending_bytes.is_some() {
                        counts.pending_bytes += 1;
                    }
                }
                PageState::Light(entry) => {
                    counts.light_pages += 1;
                    if entry.browser.is_some() {
                        counts.browser += 1;
                    }
                    if entry.own_browser {
                        counts.own_browser_owners += 1;
                    }
                    if entry.pending_bytes.is_some() {
                        counts.pending_bytes += 1;
                    }
                }
                PageState::Browser(entry) => {
                    if entry.read.is_some() {
                        counts.browser += 1;
                    }
                    if entry.own_browser {
                        counts.own_browser_owners += 1;
                    }
                    if entry.pending_bytes.is_some() {
                        counts.pending_bytes += 1;
                    }
                }
            }
        }
        counts
    }

    /// Reclaims every table entry owned by `key` when its [`AttemptPages`]
    /// guard drops (normally, on panic, or on abrupt Run stop).
    fn reclaim_attempt(&self, key: &AttemptKey, run: &Arc<BrowserRun>) {
        let removed = {
            let Some(mut tables) = self.tables.lock_on_drop() else {
                return;
            };
            let Some(entry) = tables.attempts.remove(key) else {
                return;
            };
            let mut removed = Vec::with_capacity(entry.owned_pages.len());
            for page_id in entry.owned_pages {
                if let Some(state) = tables.pages.remove(&page_id) {
                    removed.push((page_id, state));
                }
            }
            removed
        };
        let browser_pages = self.browser.get().map(Arc::clone);
        let can_spawn =
            !run.identity.owner().is_cancelled() && tokio::runtime::Handle::try_current().is_ok();
        for (page_id, state) in removed {
            match state {
                PageState::Document(doc) => {
                    if let Some(replaying) = doc.replay
                        && let Some(kept) = replaying.kept
                    {
                        kept.end();
                    }
                }
                PageState::Light(entry) => {
                    if let Some(browser) = entry.browser
                        && let Some((kept, _)) = browser.kept_responses
                    {
                        kept.end();
                    }
                    if entry.own_browser
                        && can_spawn
                        && let Some(pages) = &browser_pages
                    {
                        let pages = Arc::clone(pages);
                        let light = entry.light;
                        run.identity.spawn(async move {
                            pages.close(&page_id).await;
                            drop(light);
                        });
                    }
                }
                PageState::Browser(entry) => {
                    if let Some(read) = entry.read
                        && let Some((kept, _)) = read.kept_responses
                    {
                        kept.end();
                    }
                    if entry.own_browser
                        && can_spawn
                        && let Some(pages) = &browser_pages
                    {
                        let pages = Arc::clone(pages);
                        run.identity.spawn(async move {
                            pages.close(&page_id).await;
                        });
                    }
                }
            }
        }
    }

    /// Sweeps every remaining table entry belonging to `run_id` when its
    /// crawl Run ends (safe to call from `Drop` during panic unwinding, ADR 0148).
    pub(in crate::tiers) fn sweep_run(&self, run_id: &RunId) {
        let removed = {
            let Some(mut tables) = self.tables.lock_on_drop() else {
                return;
            };
            let mut removed = Vec::new();
            let keys: Vec<AttemptKey> = tables
                .attempts
                .keys()
                .filter(|key| key.matches_run(run_id))
                .cloned()
                .collect();
            for key in keys {
                if let Some(entry) = tables.attempts.remove(&key) {
                    for page_id in entry.owned_pages {
                        if let Some(state) = tables.pages.remove(&page_id) {
                            removed.push(state);
                        }
                    }
                }
            }
            let stray: Vec<PageId> = tables
                .pages
                .iter()
                .filter(|(_, state)| state.belongs_to_run(run_id))
                .map(|(page_id, _)| page_id.clone())
                .collect();
            for page_id in stray {
                if let Some(state) = tables.pages.remove(&page_id) {
                    removed.push(state);
                }
            }
            removed
        };
        for state in removed {
            match state {
                PageState::Document(doc) => {
                    if let Some(replaying) = doc.replay
                        && let Some(kept) = replaying.kept
                    {
                        kept.end();
                    }
                }
                PageState::Light(entry) => {
                    if let Some(browser) = entry.browser
                        && let Some((kept, _)) = browser.kept_responses
                    {
                        kept.end();
                    }
                }
                PageState::Browser(entry) => {
                    if let Some(read) = entry.read
                        && let Some((kept, _)) = read.kept_responses
                    {
                        kept.end();
                    }
                }
            }
        }
    }
}
