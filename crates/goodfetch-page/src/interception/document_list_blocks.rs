//! Per-document Filter-list-blocked request tracking and navigation scoping
//! (ADR 0047, ADR 0140 C4/C5; ticket #1065).
//!
//! Keeps the explicit document phase (`FreshInitial`, `ParkedAfterReset`,
//! `Committed`), any pending uncommitted navigation, unconfirmed main-frame
//! blocks awaiting `Network.requestWillBeSent`, bounded `networkId -> loaderId`
//! associations, monotonic `navigation_epoch`, departing-document history, and
//! separated retiring frame deques under one [`PageState`] mutex so:
//! - non-committing navigations (`204 No Content`, downloads, aborted/failed
//!   loads) never clobber the committed document's URL, epoch, or blocks, and
//!   always return an explicit [`CancelOutcome`] so `in_flight.document` is
//!   restored even on `FreshInitial` or `ParkedAfterReset`;
//! - departing-page `pagehide`/`visibilitychange` beacons (including
//!   `ResourceType::Ping`, `Referrer-Policy: no-referrer`, origin-only
//!   `Referer`, departing same-process iframes, late children of retired
//!   subframes, and dying out-of-process frames) cannot bleed into the incoming
//!   navigation and trigger a spurious `filter_retry`;
//! - same-URL reloads (`L1 -> L2`) never alias unconfirmed departing blocks
//!   onto confirmed `L2` entries during deduplication;
//! - legitimate subresources, same-process iframes (even across transient
//!   iframe churn or OOPIF swap-back), and active out-of-process frames of the
//!   current document still record cleanly;
//! - cross-origin frames can check whether their owning top-level document's
//!   domain was learned off (`ADR 0047` "document or frames");
//! - `has_document_list_blocks` stays strictly synchronized with `has_any()`
//!   so ordinary zero-block pages stay lock-free without atomic/mutex races.

use std::collections::VecDeque;
use std::sync::Arc;

use goodfetch_clean_up_rules::list::List;

use crate::cdp::FrameDetachReason;

mod frame_tree;
mod loader_tracker;
mod origin_match;
#[cfg(test)]
mod tests;

use self::frame_tree::{ActiveFrames, RetiredFrames};
use self::loader_tracker::{LoaderTracker, ResolvedLoader};
use self::origin_match::{
    DepartingUrls, is_origin_only_referer, referer_matches_document, urls_equal_ignoring_fragment,
};

/// Maximum distinct Filter-list-blocked requests recorded in memory per
/// document for challenge filter-retry and `filter_vendor_flagged` reporting
/// (ADR 0047, ADR 0140 C5; ticket #1065).
pub(crate) const MAX_DOCUMENT_LIST_BLOCKS: usize = 32;

/// Maximum unconfirmed main-frame blocked requests buffered while awaiting
/// `Network.requestWillBeSent` loader identification (STYLE.md: every buffer
/// is bounded).
const MAX_UNCONFIRMED_LIST_BLOCKS: usize = 64;

/// One request of the current document that a Filter list blocked or answered
/// with a stand-in, held in memory on [`super::PageState`] (ADR 0047;
/// ticket #1065).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListBlockedRequest {
    /// Monotonic `lists_blocked` sequence assigned when this request was blocked.
    pub(crate) seq: u64,
    /// The blocked request's URL (reference-counted to avoid per-navigation
    /// `String` clones on the C4 hot path).
    pub(crate) url: Arc<str>,
    /// The Filter list whose rule blocked or stood in for it.
    pub(crate) list: List,
}

/// Result of recording a blocked request against [`DocumentListBlocks`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::interception) enum RecordOutcome {
    /// Immediately confirmed into the committed or pending document's blocks.
    Confirmed,
    /// Buffered awaiting `Network.requestWillBeSent` `loaderId` reconciliation
    /// (never visible in [`DocumentListBlocks::snapshot`] until confirmed).
    Unconfirmed,
    /// Rejected as belonging to a departing document or dying/detached frame.
    Rejected,
}

/// Result of cancelling a pending navigation on [`DocumentListBlocks`],
/// distinguishing "did not match the active pending navigation" from "matched
/// and cancelled, restore `in_flight.document` to `restored_url`" (`""` when
/// `FreshInitial` or `ParkedAfterReset`, committed URL when `Committed`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::interception) enum CancelOutcome {
    NotMatched,
    Cancelled { restored_url: Arc<str> },
}

/// Origin metadata of a request blocked by Filter lists, used to reject
/// departing-document beacons while recording legitimate requests of the
/// current document and its frames.
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::interception) struct ListBlockOrigin<'a> {
    /// CDP `networkId` of the blocked request, when present.
    pub(in crate::interception) network_id: Option<&'a str>,
    /// Optional override for unit tests; when `None`, `record()` resolves
    /// `network_id` against `self.loaders` strictly inside the lock.
    pub(in crate::interception) loader_id: Option<&'a str>,
    /// CDP `frameId` of the paused request, when known.
    pub(in crate::interception) frame_id: Option<&'a str>,
    /// HTTP `Referer` header sent on the blocked request, when present.
    pub(in crate::interception) referer: Option<&'a str>,
    /// HTTP `Origin` header sent on the blocked request, when present.
    pub(in crate::interception) origin_header: Option<&'a str>,
    /// Whether the request is `ResourceType::Ping` (e.g. `navigator.sendBeacon`).
    pub(in crate::interception) is_ping: bool,
    /// Whether the paused request belongs to the page's main frame.
    pub(in crate::interception) is_main_frame: bool,
    /// Navigation epoch captured when an out-of-process frame (`Sender::Frame`)
    /// attached; `None` for the page's own target (`Sender::Page`).
    pub(in crate::interception) frame_epoch: Option<u64>,
    /// Whether an out-of-process frame's cancellation token (`child.gone`) has
    /// already fired, indicating the frame is detached/dying.
    pub(in crate::interception) is_frame_detached: bool,
}

enum CommittedState {
    /// Uncommitted fresh page (or reset before any document, subframe, or
    /// pending navigation existed).
    FreshInitial {
        blocks: Vec<ListBlockedRequest>,
        frames: ActiveFrames,
    },
    /// Pooled page reused via `replace_request()` (`SparePageMode::Live`)
    /// parked on a retired earlier-request document until the next request
    /// commits its own main-frame document.
    ParkedAfterReset,
    /// Active committed main-frame document.
    Committed {
        loader_id: String,
        url: Arc<str>,
        blocks: Vec<ListBlockedRequest>,
        frames: ActiveFrames,
    },
}

struct PendingNavigation {
    loader_id: Option<String>,
    url: Arc<str>,
    blocks: Vec<ListBlockedRequest>,
}

struct UnconfirmedListBlock {
    network_id: String,
    request: ListBlockedRequest,
    pending_loader_at_record: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordTarget {
    Reject,
    ConfirmCommitted,
    ConfirmPending,
    BufferUnconfirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfirmTarget {
    Committed,
    Pending,
}

/// Document-scoped Filter-list-blocked state held under one mutex on
/// [`super::PageState`].
pub(in crate::interception) struct DocumentListBlocks {
    committed: CommittedState,
    pending: Option<PendingNavigation>,
    unconfirmed: VecDeque<UnconfirmedListBlock>,
    loaders: LoaderTracker,
    navigation_epoch: u64,
    departing_urls: DepartingUrls,
    retired_frames: RetiredFrames,
}

impl Default for DocumentListBlocks {
    fn default() -> Self {
        Self::new()
    }
}

impl DocumentListBlocks {
    pub(in crate::interception) fn new() -> Self {
        Self {
            committed: CommittedState::FreshInitial {
                blocks: Vec::new(),
                frames: ActiveFrames::default(),
            },
            pending: None,
            unconfirmed: VecDeque::new(),
            loaders: LoaderTracker::default(),
            navigation_epoch: 0,
            departing_urls: DepartingUrls::default(),
            retired_frames: RetiredFrames::default(),
        }
    }

    /// Monotonic main-frame navigation epoch read by attaching out-of-process
    /// frames (`Sender::Frame`) strictly under the state mutex.
    pub(in crate::interception) fn navigation_epoch(&self) -> u64 {
        self.navigation_epoch
    }

    /// Whether the currently committed (or initial) document holds zero
    /// confirmed blocked requests.
    pub(in crate::interception) fn is_empty(&self) -> bool {
        self.committed_blocks().is_empty()
    }

    /// Whether any confirmed, pending, or unconfirmed blocked request is
    /// currently stored (drives `PageState::has_document_list_blocks`).
    pub(in crate::interception) fn has_any(&self) -> bool {
        !self.is_empty()
            || !self.unconfirmed.is_empty()
            || self
                .pending
                .as_ref()
                .is_some_and(|pending| !pending.blocks.is_empty())
    }

    /// Owning top-level document URL (`committed.url` once committed; falls
    /// back to `pending.url` or `""` before first commit or while parked),
    /// checked when deciding `lists_off` for subresources and frames (ADR 0047).
    pub(in crate::interception) fn top_document(&self) -> Arc<str> {
        match &self.committed {
            CommittedState::Committed { url, .. } => Arc::clone(url),
            CommittedState::FreshInitial { .. } | CommittedState::ParkedAfterReset => self
                .pending
                .as_ref()
                .map_or_else(|| Arc::from(""), |pending| Arc::clone(&pending.url)),
        }
    }

    /// Resets per-request document tracking when a pooled page replaces its
    /// request part (`PageInterception::replace_request`, ADR 0146) while
    /// tombstoning all pre-reset `request_loaders` entries in place, retiring
    /// any active document (`Committed` or `FreshInitial` subframes) and any
    /// uncommitted `pending` navigation into departing history, and advancing
    /// `navigation_epoch` monotonically. Under `SparePageMode::Live`, the tab
    /// stays parked on the previous request's live document across
    /// `clear_for_release()` / `activate_for_request()`, so its loader, URL,
    /// and subframes stay retired in `ParkedAfterReset` across reuse (#1065).
    pub(in crate::interception) fn reset(&mut self) {
        self.loaders.cancel_all_requests();
        let had_pending = self.pending.is_some();
        if let Some(pending) = self.pending.take()
            && let Some(loader_id) = pending.loader_id
        {
            self.loaders.retire(loader_id);
        }

        let previous = std::mem::replace(&mut self.committed, CommittedState::ParkedAfterReset);
        let next_state = match previous {
            CommittedState::Committed {
                loader_id,
                url,
                mut frames,
                ..
            } => {
                self.loaders.retire(loader_id);
                self.departing_urls.push(url);
                frames.retire_all_into(&mut self.retired_frames);
                CommittedState::ParkedAfterReset
            }
            CommittedState::ParkedAfterReset => CommittedState::ParkedAfterReset,
            CommittedState::FreshInitial { mut frames, .. } => {
                let had_frames = !frames.is_empty();
                frames.retire_all_into(&mut self.retired_frames);
                if had_frames || had_pending {
                    CommittedState::ParkedAfterReset
                } else {
                    CommittedState::FreshInitial {
                        blocks: Vec::new(),
                        frames: ActiveFrames::default(),
                    }
                }
            }
        };
        self.committed = next_state;
        self.unconfirmed.clear();
        self.navigation_epoch = self.navigation_epoch.wrapping_add(1);
    }

    /// Records a starting main-frame navigation to `url` with optional
    /// `loader_id` (`Fetch.requestPaused.network_id`) into `pending` without
    /// mutating any committed/initial document, departing history, retired
    /// frames, or `navigation_epoch`.
    pub(in crate::interception) fn begin_navigation(&mut self, url: &str, loader_id: Option<&str>) {
        if let Some(pending) = &mut self.pending
            && loader_id.is_some()
            && pending.loader_id.as_deref() == loader_id
        {
            pending.url = Arc::from(url);
            return;
        }
        if let Some(prev_pending) = self.pending.take() {
            self.cleanup_aborted_pending(prev_pending.loader_id);
        }
        if let Some(loader_id) = loader_id {
            self.loaders.unretire(loader_id);
        }
        self.pending = Some(PendingNavigation {
            loader_id: loader_id.map(str::to_owned),
            url: Arc::from(url),
            blocks: Vec::new(),
        });
    }

    /// Cancels `pending` when a non-committing navigation (`204`/`205`,
    /// aborted/failed load) ends matching `loader_id`, leaving committed state
    /// intact and returning [`CancelOutcome::Cancelled`] with `restored_url`
    /// (`""` on `FreshInitial`/`ParkedAfterReset`, `committed.url` on
    /// `Committed`) so `in_flight.document` is always restored. Disarms any
    /// buffered `unconfirmed` entries stamped with the cancelled loader (or
    /// clears `unconfirmed` when no committed loader exists), tombstones its
    /// `request_loaders` entries, and retires its `loader_id` until a
    /// subsequent `commit` (such as `chrome-error://...`) explicitly commits
    /// under that `loaderId`.
    pub(in crate::interception) fn cancel_pending_navigation(
        &mut self,
        loader_id: Option<&str>,
    ) -> CancelOutcome {
        let matches = self
            .pending
            .as_ref()
            .is_some_and(|pending| match loader_id {
                Some(id) => pending.loader_id.as_deref() == Some(id),
                None => pending.loader_id.is_none(),
            });
        if !matches {
            return CancelOutcome::NotMatched;
        }
        self.finish_cancel_pending()
    }

    /// Cancels `pending` when `Page.downloadWillBegin` turns a pending
    /// navigation to `url` into a download, returning [`CancelOutcome::Cancelled`]
    /// with `restored_url` so `in_flight.document` is always restored.
    pub(in crate::interception) fn cancel_pending_navigation_by_url(
        &mut self,
        url: &str,
    ) -> CancelOutcome {
        let matches = self
            .pending
            .as_ref()
            .is_some_and(|pending| urls_equal_ignoring_fragment(&pending.url, url));
        if !matches {
            return CancelOutcome::NotMatched;
        }
        self.finish_cancel_pending()
    }

    /// Commits a main-frame cross-document navigation (`Page.frameNavigated`)
    /// for `loader_id` at `url`: promotes matching `pending.blocks`, retires
    /// the previously committed (or initial) loader/URL/subframes into
    /// departing history, prunes unrelated `unconfirmed` blocks, and advances
    /// `navigation_epoch`.
    pub(in crate::interception) fn commit(&mut self, loader_id: &str, url: &str) {
        self.loaders.unretire(loader_id);
        if let CommittedState::Committed {
            loader_id: cur,
            url: cur_url,
            blocks,
            ..
        } = &mut self.committed
            && cur == loader_id
        {
            *cur_url = Arc::from(url);
            if self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.loader_id.as_deref() == Some(loader_id))
                && let Some(pending) = self.pending.take()
            {
                for req in pending.blocks {
                    push_confirmed(blocks, req);
                }
            }
            return;
        }

        let promoted_blocks = match self.pending.take() {
            Some(pending) if pending.loader_id.as_deref() == Some(loader_id) => pending.blocks,
            Some(other) => {
                if let Some(other_loader) = other.loader_id
                    && other_loader != loader_id
                {
                    self.loaders.retire(other_loader);
                }
                Vec::new()
            }
            None => Vec::new(),
        };

        self.unconfirmed
            .retain(|entry| entry.pending_loader_at_record.as_deref() == Some(loader_id));

        let previous = std::mem::replace(
            &mut self.committed,
            CommittedState::Committed {
                loader_id: loader_id.to_owned(),
                url: Arc::from(url),
                blocks: promoted_blocks,
                frames: ActiveFrames::default(),
            },
        );
        match previous {
            CommittedState::Committed {
                loader_id: prev_loader,
                url: prev_url,
                mut frames,
                ..
            } => {
                if prev_loader != loader_id {
                    self.loaders.retire(prev_loader);
                }
                self.departing_urls.push(prev_url);
                frames.retire_all_into(&mut self.retired_frames);
            }
            CommittedState::FreshInitial { mut frames, .. } => {
                frames.retire_all_into(&mut self.retired_frames);
            }
            CommittedState::ParkedAfterReset => {}
        }
        self.navigation_epoch = self.navigation_epoch.wrapping_add(1);
    }

    /// Updates the committed document URL on same-document navigation
    /// (`history.pushState`/`replaceState`) without clearing blocks, retiring
    /// the loader, pushing departing URLs, or advancing `navigation_epoch`.
    ///
    /// Returns `true` iff `in_flight.document` should also be updated to `url`
    /// (only when `Committed` AND `pending.is_none()` so parked
    /// `NavigatedWithinDocument` never leaks Request-1 URLs and mid-pending
    /// `pushState` never clobbers `loading_failed`'s URL).
    pub(in crate::interception) fn update_committed_url_within_document(
        &mut self,
        url: &str,
    ) -> bool {
        if let CommittedState::Committed { url: cur_url, .. } = &mut self.committed {
            *cur_url = Arc::from(url);
            self.pending.is_none()
        } else {
            false
        }
    }

    /// Tracks a same-process subframe observed via authoritative
    /// `Page.frameAttached` or `Page.frameNavigated` carrying `parent_id` and
    /// optional `loader_id`. Late children of retired parents and subframes
    /// observed while `ParkedAfterReset` are retired immediately instead of
    /// entering `live_subframes`.
    pub(in crate::interception) fn observe_subframe(
        &mut self,
        frame_id: &str,
        parent_id: Option<&str>,
        loader_id: Option<&str>,
    ) {
        if frame_id.is_empty() || self.retired_frames.is_retired(frame_id) {
            return;
        }
        match &mut self.committed {
            CommittedState::ParkedAfterReset => {
                self.retired_frames.push_departing(frame_id.to_owned());
            }
            CommittedState::FreshInitial { frames, .. }
            | CommittedState::Committed { frames, .. } => {
                frames.observe(frame_id, parent_id, loader_id, &mut self.retired_frames);
            }
        }
    }

    /// Handles `Page.frameDetached(frame_id, reason)` for a non-main frame:
    /// `Remove` removes the frame and iteratively retires it and all tracked
    /// descendants into `detached_frames` (or `departing_frames` when parked);
    /// `Swap` prunes descendants into `detached_frames` and tracks the frame
    /// itself in `swapped_subframes` (unretired until main-frame `commit()` or
    /// `reset()`).
    pub(in crate::interception) fn detach_subframe(
        &mut self,
        frame_id: &str,
        reason: FrameDetachReason,
    ) {
        if frame_id.is_empty() {
            return;
        }
        match &mut self.committed {
            CommittedState::ParkedAfterReset => {
                if reason == FrameDetachReason::Remove {
                    self.retired_frames.push_departing(frame_id.to_owned());
                }
            }
            CommittedState::FreshInitial { frames, .. }
            | CommittedState::Committed { frames, .. } => {
                frames.detach(frame_id, reason, &mut self.retired_frames);
            }
        }
    }

    /// Records a main-frame subrequest `networkId -> loaderId` association from
    /// `Network.requestWillBeSent` and reconciles any buffered `unconfirmed`
    /// entry for `network_id`, moving `network_id` and interning `loader_id`
    /// via `last_loader` with zero extra heap allocations on the hot path.
    pub(in crate::interception) fn observe_request_loader(
        &mut self,
        network_id: String,
        loader_id: &str,
    ) {
        if !self.unconfirmed.is_empty() {
            let already_cancelled = self.loaders.is_cancelled_request(&network_id);
            self.reconcile_unconfirmed(&network_id, loader_id, already_cancelled);
        }
        self.loaders.observe(network_id, loader_id);
    }

    /// Records a Filter-list-blocked request `(seq, url, list)` according to
    /// its `origin`: immediately confirms clearly current requests, buffers
    /// ambiguous main-frame requests in `unconfirmed` awaiting
    /// `observe_request_loader`, and rejects departing documents or dying
    /// frames.
    pub(in crate::interception) fn record(
        &mut self,
        seq: u64,
        url: &str,
        list: List,
        origin: &ListBlockOrigin<'_>,
    ) -> RecordOutcome {
        let resolved_loader = origin
            .loader_id
            .map(ResolvedLoader::Active)
            .or_else(|| origin.network_id.and_then(|id| self.loaders.lookup(id)));
        let target = self.classify_record(url, origin, resolved_loader);
        match target {
            RecordTarget::Reject => RecordOutcome::Rejected,
            RecordTarget::ConfirmCommitted => {
                let req = ListBlockedRequest {
                    seq,
                    url: Arc::from(url),
                    list,
                };
                if let Some(blocks) = self.committed_blocks_mut() {
                    push_confirmed(blocks, req);
                    RecordOutcome::Confirmed
                } else {
                    RecordOutcome::Rejected
                }
            }
            RecordTarget::ConfirmPending => {
                let req = ListBlockedRequest {
                    seq,
                    url: Arc::from(url),
                    list,
                };
                if let Some(pending) = &mut self.pending {
                    push_confirmed(&mut pending.blocks, req);
                    RecordOutcome::Confirmed
                } else {
                    RecordOutcome::Rejected
                }
            }
            RecordTarget::BufferUnconfirmed => {
                let Some(network_id) = origin.network_id else {
                    return RecordOutcome::Rejected;
                };
                let pending_loader_at_record = self
                    .pending
                    .as_ref()
                    .and_then(|pending| pending.loader_id.clone());
                if self.unconfirmed.len() >= MAX_UNCONFIRMED_LIST_BLOCKS {
                    self.unconfirmed.pop_front();
                }
                self.unconfirmed.push_back(UnconfirmedListBlock {
                    network_id: network_id.to_owned(),
                    request: ListBlockedRequest {
                        seq,
                        url: Arc::from(url),
                        list,
                    },
                    pending_loader_at_record,
                });
                RecordOutcome::Unconfirmed
            }
        }
    }

    /// Returns a cloned snapshot of confirmed [`ListBlockedRequest`]s for the
    /// committed (or initial) document, optionally restricted to entries with
    /// `seq > since_seq`. Never exposes `unconfirmed` or uncommitted `pending`
    /// blocks.
    pub(in crate::interception) fn snapshot(
        &self,
        since_seq: Option<u64>,
    ) -> Vec<ListBlockedRequest> {
        let blocks = self.committed_blocks();
        match since_seq {
            Some(before) => blocks
                .iter()
                .filter(|entry| entry.seq > before)
                .cloned()
                .collect(),
            None => blocks.to_vec(),
        }
    }

    fn committed_blocks(&self) -> &[ListBlockedRequest] {
        match &self.committed {
            CommittedState::FreshInitial { blocks, .. }
            | CommittedState::Committed { blocks, .. } => blocks,
            CommittedState::ParkedAfterReset => &[],
        }
    }

    fn committed_blocks_mut(&mut self) -> Option<&mut Vec<ListBlockedRequest>> {
        match &mut self.committed {
            CommittedState::FreshInitial { blocks, .. }
            | CommittedState::Committed { blocks, .. } => Some(blocks),
            CommittedState::ParkedAfterReset => None,
        }
    }

    fn committed_loader(&self) -> Option<&str> {
        match &self.committed {
            CommittedState::Committed { loader_id, .. } => Some(loader_id.as_str()),
            CommittedState::FreshInitial { .. } | CommittedState::ParkedAfterReset => None,
        }
    }

    fn committed_url(&self) -> Option<&str> {
        match &self.committed {
            CommittedState::Committed { url, .. } => Some(url.as_ref()),
            CommittedState::FreshInitial { .. } | CommittedState::ParkedAfterReset => None,
        }
    }

    fn committed_url_or_empty(&self) -> Arc<str> {
        match &self.committed {
            CommittedState::Committed { url, .. } => Arc::clone(url),
            CommittedState::FreshInitial { .. } | CommittedState::ParkedAfterReset => Arc::from(""),
        }
    }

    fn finish_cancel_pending(&mut self) -> CancelOutcome {
        let cancelled_loader = self.pending.take().and_then(|pending| pending.loader_id);
        self.cleanup_aborted_pending(cancelled_loader);
        CancelOutcome::Cancelled {
            restored_url: self.committed_url_or_empty(),
        }
    }

    fn cleanup_aborted_pending(&mut self, aborted_loader: Option<String>) {
        if self.committed_loader().is_none() {
            self.unconfirmed.clear();
        } else if let Some(loader_id) = aborted_loader.as_deref() {
            for entry in &mut self.unconfirmed {
                if entry.pending_loader_at_record.as_deref() == Some(loader_id) {
                    entry.pending_loader_at_record = None;
                }
            }
        }
        if let Some(loader_id) = aborted_loader
            && self.committed_loader() != Some(loader_id.as_str())
        {
            self.loaders.retire(loader_id);
        }
    }

    fn is_retired_frame(&self, frame_id: &str) -> bool {
        self.retired_frames.is_retired(frame_id)
    }

    fn reconcile_unconfirmed(
        &mut self,
        network_id: &str,
        loader_id: &str,
        already_cancelled: bool,
    ) {
        if !self
            .unconfirmed
            .iter()
            .any(|entry| entry.network_id == network_id)
        {
            return;
        }
        let target = if already_cancelled || self.loaders.is_retired(loader_id) {
            None
        } else if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.loader_id.as_deref() == Some(loader_id))
        {
            Some(ConfirmTarget::Pending)
        } else if self.committed_loader() == Some(loader_id) {
            Some(ConfirmTarget::Committed)
        } else {
            None
        };
        let mut idx = 0;
        while idx < self.unconfirmed.len() {
            if self.unconfirmed[idx].network_id == network_id {
                if let Some(entry) = self.unconfirmed.remove(idx) {
                    match target {
                        Some(ConfirmTarget::Committed) => {
                            if let Some(blocks) = self.committed_blocks_mut() {
                                push_confirmed(blocks, entry.request);
                            }
                        }
                        Some(ConfirmTarget::Pending) => {
                            if entry.pending_loader_at_record.as_deref() == Some(loader_id)
                                && let Some(pending) = &mut self.pending
                            {
                                push_confirmed(&mut pending.blocks, entry.request);
                            }
                        }
                        None => {}
                    }
                }
            } else {
                idx += 1;
            }
        }
    }

    fn classify_record(
        &self,
        req_url: &str,
        origin: &ListBlockOrigin<'_>,
        resolved_loader: Option<ResolvedLoader<'_>>,
    ) -> RecordTarget {
        // 1. Out-of-process frames (`Sender::Frame`) carry the navigation epoch
        //    captured synchronously at attach time plus their detach token and
        //    frame ID. Reject if detached, parked on a retired document, frame
        //    ID was retired (`Page.frameDetached(Remove)` ahead of target
        //    detach), or epoch is stale.
        if let Some(frame_epoch) = origin.frame_epoch {
            if origin.is_frame_detached
                || matches!(self.committed, CommittedState::ParkedAfterReset)
                || origin
                    .frame_id
                    .is_some_and(|frame_id| self.is_retired_frame(frame_id))
            {
                return RecordTarget::Reject;
            }
            return if frame_epoch == self.navigation_epoch {
                RecordTarget::ConfirmCommitted
            } else {
                RecordTarget::Reject
            };
        }

        // 2. Departing or mid-document detached same-process subframes.
        if !origin.is_main_frame
            && origin
                .frame_id
                .is_some_and(|frame_id| self.is_retired_frame(frame_id))
        {
            return RecordTarget::Reject;
        }

        // 3. Authoritative main-frame `loaderId` from `Network.requestWillBeSent`.
        if let Some(resolved) = resolved_loader {
            let req_loader = match resolved {
                ResolvedLoader::Cancelled => return RecordTarget::Reject,
                ResolvedLoader::Active(loader) => loader,
            };
            if self.loaders.is_retired(req_loader) {
                return RecordTarget::Reject;
            }
            if self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.loader_id.as_deref() == Some(req_loader))
            {
                return RecordTarget::ConfirmPending;
            }
            match &self.committed {
                CommittedState::Committed { loader_id, .. } if req_loader == loader_id => {
                    return RecordTarget::ConfirmCommitted;
                }
                CommittedState::FreshInitial { .. } if self.pending.is_none() => {
                    return RecordTarget::ConfirmCommitted;
                }
                CommittedState::Committed { .. }
                | CommittedState::FreshInitial { .. }
                | CommittedState::ParkedAfterReset
                    if origin.is_main_frame =>
                {
                    return RecordTarget::Reject;
                }
                CommittedState::Committed { .. }
                | CommittedState::FreshInitial { .. }
                | CommittedState::ParkedAfterReset => {}
            }
        }

        // 4. `ResourceType::Ping` (`navigator.sendBeacon`) is never confirmed
        //    from `Referer` or fallback without a Step-3 loader match.
        if origin.is_ping {
            return RecordTarget::Reject;
        }

        // 5–6. Document-scoped Origin/Referer and live-subframe classification.
        match &self.committed {
            CommittedState::ParkedAfterReset => self.classify_parked(req_url, origin),
            CommittedState::FreshInitial { frames, .. } => {
                self.classify_fresh_initial(frames, req_url, origin)
            }
            CommittedState::Committed {
                url: committed_url,
                frames,
                ..
            } => self.classify_committed(committed_url, frames, req_url, origin),
        }
    }

    fn classify_against_pending(
        &self,
        pending: &PendingNavigation,
        req_url: &str,
        origin: &ListBlockOrigin<'_>,
    ) -> RecordTarget {
        if let Some(origin_hdr) = origin.origin_header
            && self
                .departing_urls
                .origin_matches_cross_origin(origin_hdr, &pending.url)
        {
            return RecordTarget::Reject;
        }
        if let Some(ref_url) = origin.referer
            && self
                .departing_urls
                .referer_matches_any(ref_url, &pending.url, req_url)
        {
            return RecordTarget::Reject;
        }
        if origin.referer.is_some_and(|referer| {
            self.departing_urls.referer_unambiguously_matches_document(
                referer,
                &pending.url,
                req_url,
            )
        }) {
            RecordTarget::ConfirmPending
        } else if origin.is_main_frame && origin.network_id.is_some() {
            RecordTarget::BufferUnconfirmed
        } else {
            RecordTarget::Reject
        }
    }

    fn classify_parked(&self, req_url: &str, origin: &ListBlockOrigin<'_>) -> RecordTarget {
        match &self.pending {
            Some(pending) => self.classify_against_pending(pending, req_url, origin),
            None => RecordTarget::Reject,
        }
    }

    fn classify_fresh_initial(
        &self,
        frames: &ActiveFrames,
        req_url: &str,
        origin: &ListBlockOrigin<'_>,
    ) -> RecordTarget {
        if !origin.is_main_frame
            && origin
                .frame_id
                .is_some_and(|frame_id| frames.is_live_subframe(frame_id))
        {
            return RecordTarget::ConfirmCommitted;
        }
        match &self.pending {
            Some(pending) => self.classify_against_pending(pending, req_url, origin),
            None => RecordTarget::ConfirmCommitted,
        }
    }

    fn classify_committed(
        &self,
        committed_url: &str,
        frames: &ActiveFrames,
        req_url: &str,
        origin: &ListBlockOrigin<'_>,
    ) -> RecordTarget {
        if !origin.is_main_frame
            && origin
                .frame_id
                .is_some_and(|frame_id| frames.is_live_subframe(frame_id))
        {
            return RecordTarget::ConfirmCommitted;
        }
        if let Some(origin_hdr) = origin.origin_header
            && self
                .departing_urls
                .origin_matches_cross_origin(origin_hdr, committed_url)
        {
            return RecordTarget::Reject;
        }
        if let Some(ref_url) = origin.referer
            && self
                .departing_urls
                .referer_matches_any(ref_url, committed_url, req_url)
        {
            return RecordTarget::Reject;
        }
        if let Some(pending) = &self.pending
            && let Some(ref_url) = origin.referer
            && !urls_equal_ignoring_fragment(&pending.url, committed_url)
            && referer_matches_document(ref_url, &pending.url, req_url)
            && !referer_matches_document(ref_url, committed_url, req_url)
            && !(is_origin_only_referer(ref_url)
                && self
                    .departing_urls
                    .has_same_origin_as(&pending.url, self.committed_url()))
        {
            return RecordTarget::ConfirmPending;
        }
        if origin.is_main_frame {
            if origin.referer.is_some_and(|ref_url| {
                self.departing_urls.referer_unambiguously_matches_document(
                    ref_url,
                    committed_url,
                    req_url,
                )
            }) {
                RecordTarget::ConfirmCommitted
            } else if origin.network_id.is_some() {
                RecordTarget::BufferUnconfirmed
            } else {
                RecordTarget::Reject
            }
        } else {
            RecordTarget::ConfirmCommitted
        }
    }
}

fn push_confirmed(blocks: &mut Vec<ListBlockedRequest>, incoming: ListBlockedRequest) {
    if let Some(existing) = blocks
        .iter_mut()
        .find(|existing| existing.url == incoming.url && existing.list == incoming.list)
    {
        existing.seq = existing.seq.max(incoming.seq);
    } else if blocks.len() < MAX_DOCUMENT_LIST_BLOCKS {
        blocks.push(incoming);
    }
}
