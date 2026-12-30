//! Bounded same-process and OOPIF-swapped subframe ancestry tracking and
//! separated retiring deques for [`super::DocumentListBlocks`] (#1065).
//!
//! Keeps document-teardown subframes (`departing_frames`) isolated from
//! mid-document `Page.frameDetached(Remove)` subframes (`detached_frames`) so
//! transient iframe churn on a new document can never evict the previous
//! document's departing subframes.

use std::collections::VecDeque;

use crate::cdp::FrameDetachReason;

/// Maximum live same-process subframes tracked on an active document
/// (STYLE.md: every buffer is bounded).
pub(super) const MAX_TRACKED_SUBFRAMES: usize = 64;

/// Maximum OOPIF-swapped subframes tracked on an active document so they stay
/// unretired for same-document swap-back / `A->B->A` children and retire cleanly
/// on main-frame `commit()` or `reset()` (STYLE.md: every buffer is bounded).
pub(super) const MAX_SWAPPED_SUBFRAMES: usize = 64;

/// Bounded history of document-teardown subframe IDs retired on `commit()` or
/// `reset()` (plus late children of those subframes; STYLE.md: every buffer is
/// bounded).
pub(super) const MAX_DEPARTING_FRAMES: usize = 64;

/// Bounded history of mid-document `Page.frameDetached(Remove)` subframe IDs
/// and pruned descendants (STYLE.md: every buffer is bounded).
pub(super) const MAX_DETACHED_FRAMES: usize = 64;

/// Which retired-frame deque receives a retired subframe ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RetireBucket {
    Departing,
    Detached,
}

/// One active (same-process or OOPIF-swapped) child frame tracked on the
/// current document, together with its authoritative parent frame ID and
/// latest committed subframe `loaderId`.
pub(super) struct TrackedSubframe {
    pub(super) id: String,
    pub(super) parent_id: Option<String>,
    pub(super) loader_id: Option<String>,
}

/// Separated retired-frame histories: document-teardown frames (`departing`)
/// vs mid-document detached frames (`detached`).
#[derive(Default)]
pub(super) struct RetiredFrames {
    departing: VecDeque<String>,
    detached: VecDeque<String>,
}

impl RetiredFrames {
    pub(super) fn is_departing(&self, frame_id: &str) -> bool {
        self.departing.iter().any(|retired| retired == frame_id)
    }

    pub(super) fn is_detached(&self, frame_id: &str) -> bool {
        self.detached.iter().any(|retired| retired == frame_id)
    }

    pub(super) fn is_retired(&self, frame_id: &str) -> bool {
        self.is_departing(frame_id) || self.is_detached(frame_id)
    }

    pub(super) fn push(&mut self, bucket: RetireBucket, frame_id: String) {
        match bucket {
            RetireBucket::Departing => self.push_departing(frame_id),
            RetireBucket::Detached => self.push_detached(frame_id),
        }
    }

    pub(super) fn push_departing(&mut self, frame_id: String) {
        if frame_id.is_empty() || self.is_departing(&frame_id) {
            return;
        }
        if self.departing.len() >= MAX_DEPARTING_FRAMES {
            self.departing.pop_front();
        }
        self.departing.push_back(frame_id);
    }

    pub(super) fn push_detached(&mut self, frame_id: String) {
        if frame_id.is_empty() || self.is_retired(&frame_id) {
            return;
        }
        if self.detached.len() >= MAX_DETACHED_FRAMES {
            self.detached.pop_front();
        }
        self.detached.push_back(frame_id);
    }
}

/// Live same-process subframes and OOPIF-swapped subframes owned by an active
/// (`FreshInitial` or `Committed`) document.
#[derive(Default)]
pub(super) struct ActiveFrames {
    subframes: VecDeque<TrackedSubframe>,
    swapped_subframes: VecDeque<TrackedSubframe>,
}

impl ActiveFrames {
    pub(super) fn is_empty(&self) -> bool {
        self.subframes.is_empty() && self.swapped_subframes.is_empty()
    }

    pub(super) fn is_live_subframe(&self, frame_id: &str) -> bool {
        self.subframes.iter().any(|entry| entry.id == frame_id)
    }

    /// Registers or updates a subframe observed via `Page.frameAttached` or
    /// `Page.frameNavigated`. Late children of a retired parent are retired
    /// (along with any tracked descendants) into the parent's retired deque.
    pub(super) fn observe(
        &mut self,
        frame_id: &str,
        parent_id: Option<&str>,
        loader_id: Option<&str>,
        retired: &mut RetiredFrames,
    ) {
        if frame_id.is_empty() || retired.is_retired(frame_id) {
            return;
        }
        let parent = parent_id.filter(|p| !p.is_empty());
        if let Some(parent) = parent {
            if retired.is_departing(parent) {
                self.retire_subtree(frame_id, RetireBucket::Departing, retired);
                return;
            }
            if retired.is_detached(parent) {
                self.retire_subtree(frame_id, RetireBucket::Detached, retired);
                return;
            }
        }

        let loader = loader_id.filter(|l| !l.is_empty());
        let swapped = self.take_swapped(frame_id);
        let inherited_parent = swapped.as_ref().and_then(|entry| entry.parent_id.clone());
        let effective_parent = parent.map(str::to_owned).or(inherited_parent);

        if swapped.is_some() {
            self.prune_descendants(frame_id, |desc| retired.push_detached(desc));
        }

        if let Some(existing) = self.subframes.iter_mut().find(|entry| entry.id == frame_id) {
            if let Some(new_parent) = effective_parent {
                existing.parent_id = Some(new_parent);
            }
            if let Some(new_loader) = loader {
                let loader_changed = existing.loader_id.as_deref() != Some(new_loader);
                existing.loader_id = Some(new_loader.to_owned());
                if loader_changed {
                    self.prune_descendants(frame_id, |desc| retired.push_detached(desc));
                }
            }
            return;
        }

        if self.subframes.len() >= MAX_TRACKED_SUBFRAMES {
            self.subframes.pop_front();
        }
        self.subframes.push_back(TrackedSubframe {
            id: frame_id.to_owned(),
            parent_id: effective_parent,
            loader_id: loader.map(str::to_owned),
        });
    }

    /// Handles `Page.frameDetached(frame_id, reason)` on an active document.
    pub(super) fn detach(
        &mut self,
        frame_id: &str,
        reason: FrameDetachReason,
        retired: &mut RetiredFrames,
    ) {
        if frame_id.is_empty() {
            return;
        }
        let bucket = if retired.is_departing(frame_id) {
            RetireBucket::Departing
        } else {
            RetireBucket::Detached
        };
        match reason {
            FrameDetachReason::Remove => {
                self.retire_subtree(frame_id, bucket, retired);
            }
            FrameDetachReason::Swap => {
                let existing = self.take_live(frame_id);
                self.prune_descendants(frame_id, |desc| retired.push(bucket, desc));
                if !retired.is_retired(frame_id) {
                    let parent_id = existing.and_then(|entry| entry.parent_id);
                    self.record_swapped(frame_id, parent_id);
                }
            }
        }
    }

    /// Retires every tracked live and OOPIF-swapped subframe into
    /// `departing_frames` during main-frame `commit()` or `reset()`.
    pub(super) fn retire_all_into(&mut self, retired: &mut RetiredFrames) {
        for frame in self.subframes.drain(..) {
            retired.push_departing(frame.id);
        }
        for frame in self.swapped_subframes.drain(..) {
            retired.push_departing(frame.id);
        }
    }

    fn retire_subtree(
        &mut self,
        frame_id: &str,
        bucket: RetireBucket,
        retired: &mut RetiredFrames,
    ) {
        let _ = self.take_live(frame_id);
        let _ = self.take_swapped(frame_id);
        retired.push(bucket, frame_id.to_owned());
        self.prune_descendants(frame_id, |desc| retired.push(bucket, desc));
    }

    fn take_live(&mut self, frame_id: &str) -> Option<TrackedSubframe> {
        let pos = self
            .subframes
            .iter()
            .position(|entry| entry.id == frame_id)?;
        self.subframes.remove(pos)
    }

    fn take_swapped(&mut self, frame_id: &str) -> Option<TrackedSubframe> {
        let pos = self
            .swapped_subframes
            .iter()
            .position(|entry| entry.id == frame_id)?;
        self.swapped_subframes.remove(pos)
    }

    fn record_swapped(&mut self, frame_id: &str, parent_id: Option<String>) {
        if let Some(existing) = self
            .swapped_subframes
            .iter_mut()
            .find(|entry| entry.id == frame_id)
        {
            if let Some(parent) = parent_id {
                existing.parent_id = Some(parent);
            }
            existing.loader_id = None;
            return;
        }
        if self.swapped_subframes.len() >= MAX_SWAPPED_SUBFRAMES {
            self.swapped_subframes.pop_front();
        }
        self.swapped_subframes.push_back(TrackedSubframe {
            id: frame_id.to_owned(),
            parent_id,
            loader_id: None,
        });
    }

    /// Iteratively removes all descendants of `root_id` from both `subframes`
    /// and `swapped_subframes`, handing each removed descendant ID to
    /// `on_pruned`. Terminates in bounded steps because every non-empty
    /// iteration strictly shrinks the tracked deques.
    fn prune_descendants(&mut self, root_id: &str, mut on_pruned: impl FnMut(String)) {
        let mut frontier = vec![root_id.to_owned()];
        while !frontier.is_empty() {
            let mut next_frontier = Vec::new();
            let mut drain_matching = |deque: &mut VecDeque<TrackedSubframe>| {
                let mut idx = 0;
                while idx < deque.len() {
                    let is_child = deque[idx]
                        .parent_id
                        .as_deref()
                        .is_some_and(|parent| frontier.iter().any(|root| root == parent));
                    if is_child {
                        if let Some(removed) = deque.remove(idx) {
                            next_frontier.push(removed.id.clone());
                            on_pruned(removed.id);
                        }
                    } else {
                        idx += 1;
                    }
                }
            };
            drain_matching(&mut self.subframes);
            drain_matching(&mut self.swapped_subframes);
            frontier = next_frontier;
        }
    }
}
