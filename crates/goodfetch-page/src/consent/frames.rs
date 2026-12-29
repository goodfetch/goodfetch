//! The frames of one page as the Consent prompt runner knows them: each
//! target's session (the page's, and each out-of-process iframe's, attached
//! under its parent) and each frame's guard world in its current document.
//! Pure, so the way up from a frame to the page, which a click's point is
//! read along, is tested without a browser.

use std::collections::BTreeMap;

use goodfetch_protocol::page::PageId;

use crate::cdp::{ExecutionContextId, FrameId, FrameOwnerRect, TargetSession};
use crate::navigation_provenance::NavigationKey;

/// The browser's ID of a document's load.
type LoaderId = String;

/// One frame's document, by the guard's world in it, pinned to the owning
/// main-frame navigation across frames and Page reuse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Frame {
    /// The session of its target.
    pub(super) session: TargetSession,
    /// The frame's ID.
    pub(super) id: FrameId,
    /// The guard's world in its current document.
    pub(super) context: ExecutionContextId,
    /// The owning main-frame navigation key (`page_id`, main `loader_id`)
    /// snapshotted when this frame's document committed, so reusing a Page
    /// cannot move a frame's evidence to the next document (ADR 0140 Q4).
    pub(super) navigation: NavigationKey,
}

/// The page's frames.
pub(super) struct Frames {
    /// The page's own root target session.
    page_session: TargetSession,
    /// The page's own root main frame ID.
    page_main_frame: FrameId,
    /// Each target's main frame: the page's own, and an iframe target's,
    /// whose ID is its target's.
    mains: BTreeMap<TargetSession, FrameId>,
    /// Each iframe target's parent.
    parents: BTreeMap<TargetSession, TargetSession>,
    /// Each same-target subframe's parent frame ID, when reported by
    /// `Page.frameNavigated`.
    owners: BTreeMap<(TargetSession, FrameId), FrameId>,
    /// Each frame's guard world in its current document.
    contexts: BTreeMap<(TargetSession, FrameId), ExecutionContextId>,
    /// The browser's ID of each frame's current document's load.
    loaders: BTreeMap<(TargetSession, FrameId), LoaderId>,
    /// The owning main-frame navigation key snapshotted for each frame's
    /// current document when it committed.
    owning_navigations: BTreeMap<(TargetSession, FrameId), NavigationKey>,
}

impl Frames {
    /// The frames of the page whose session is `page` and main frame
    /// `main`.
    pub(super) fn new(page: TargetSession, main: FrameId) -> Self {
        Self {
            page_session: page.clone(),
            page_main_frame: main.clone(),
            mains: BTreeMap::from([(page, main)]),
            parents: BTreeMap::new(),
            owners: BTreeMap::new(),
            contexts: BTreeMap::new(),
            loaders: BTreeMap::new(),
            owning_navigations: BTreeMap::new(),
        }
    }

    /// The iframe target `child`, whose ID is `target`, attached under
    /// `parent`.
    pub(super) fn attach(&mut self, parent: &TargetSession, child: &TargetSession, target: String) {
        self.mains.insert(child.clone(), target);
        self.parents.insert(child.clone(), parent.clone());
    }

    /// Records that `frame` of `session` committed `loader` under `page_id`,
    /// dropping any prior document's guard world when `loader` differs from
    /// the current one so late events and slower `begin` tasks cannot act on a
    /// stale load. Pins subframes and out-of-process iframes to the page's
    /// current main-frame navigation key so Page reuse never moves their
    /// evidence to a subsequent navigation. Returns `true` when `loader` is a
    /// new load for this frame and `false` when it duplicates the frame's
    /// current loader.
    pub(super) fn navigated(
        &mut self,
        session: &TargetSession,
        frame: &str,
        loader: &str,
        page_id: &PageId,
    ) -> bool {
        let key = (session.clone(), frame.to_owned());
        if self.loaders.get(&key).map(String::as_str) == Some(loader) {
            false
        } else {
            self.contexts.remove(&key);
            self.loaders.insert(key.clone(), loader.to_owned());
            let is_page_main = session == &self.page_session && frame == self.page_main_frame;
            let navigation = if is_page_main {
                NavigationKey::new(page_id.clone(), loader)
            } else {
                self.owning_navigations
                    .get(&(self.page_session.clone(), self.page_main_frame.clone()))
                    .cloned()
                    .unwrap_or_else(|| NavigationKey::new(page_id.clone(), loader))
            };
            self.owning_navigations.insert(key, navigation);
            true
        }
    }

    /// Associates guard world `context` with `frame` of `session` for `loader`
    /// only when `loader` is still the frame's current committed load; returns
    /// `false` when a newer navigation already replaced it.
    pub(super) fn document(
        &mut self,
        session: &TargetSession,
        frame: &str,
        context: ExecutionContextId,
        loader: &str,
    ) -> bool {
        let key = (session.clone(), frame.to_owned());
        if self.loaders.get(&key).map(String::as_str) != Some(loader) {
            return false;
        }
        self.contexts.insert(key, context);
        true
    }

    /// Whether `frame` of `session` still holds `loader` with guard world
    /// `context`.
    pub(super) fn is_current(
        &self,
        session: &TargetSession,
        frame: &str,
        context: ExecutionContextId,
        loader: &str,
    ) -> bool {
        let key = (session.clone(), frame.to_owned());
        self.contexts.get(&key) == Some(&context)
            && self.loaders.get(&key).map(String::as_str) == Some(loader)
    }

    /// Records `parent` as the same-target parent frame of `frame` on
    /// `session`, or clears it when `parent` is `None`.
    pub(super) fn set_parent(
        &mut self,
        session: &TargetSession,
        frame: &str,
        parent: Option<&str>,
    ) {
        let key = (session.clone(), frame.to_owned());
        match parent {
            Some(parent_id) => {
                self.owners.insert(key, parent_id.to_owned());
            }
            None => {
                self.owners.remove(&key);
            }
        }
    }

    /// The page's current main-frame target session, frame ID, guard world
    /// context (if created), and committed loader ID (if navigated).
    pub(super) fn main_frame_document(
        &self,
    ) -> Option<(TargetSession, FrameId, Option<ExecutionContextId>, LoaderId)> {
        let key = (self.page_session.clone(), self.page_main_frame.clone());
        let loader = self.loaders.get(&key)?.clone();
        let context = self.contexts.get(&key).copied();
        Some((key.0, key.1, context, loader))
    }

    /// The browser's ID of the load of `frame`'s current document.
    pub(super) fn loader(&self, session: &TargetSession, frame: &FrameId) -> Option<LoaderId> {
        self.loaders.get(&(session.clone(), frame.clone())).cloned()
    }

    /// The page's current main-frame navigation key, if committed.
    pub(super) fn main_navigation(&self) -> Option<&NavigationKey> {
        self.owning_navigations
            .get(&(self.page_session.clone(), self.page_main_frame.clone()))
    }

    /// The owning main-frame navigation key snapshotted for `frame`'s current
    /// document, if known.
    pub(super) fn navigation_of(
        &self,
        session: &TargetSession,
        frame: &str,
    ) -> Option<NavigationKey> {
        self.owning_navigations
            .get(&(session.clone(), frame.to_owned()))
            .cloned()
    }

    /// Every `(frame_id, navigation)` currently tracked under `session`.
    pub(super) fn navigations_of_session(
        &self,
        session: &TargetSession,
    ) -> Vec<(FrameId, NavigationKey)> {
        self.owning_navigations
            .iter()
            .filter(|((owner, _), _)| owner == session)
            .map(|((_, frame), nav)| (frame.clone(), nav.clone()))
            .collect()
    }

    /// Every owning main-frame navigation key currently tracked for `frame`,
    /// checking `session` first and also any other session holding `frame`
    /// (such as an out-of-process iframe whose `Page.frameDetached` arrived on
    /// its parent target before `Target.detachedFromTarget`).
    pub(super) fn navigations_of_frame(
        &self,
        session: &TargetSession,
        frame: &FrameId,
    ) -> Vec<NavigationKey> {
        let mut navs = Vec::new();
        if let Some(nav) = self
            .owning_navigations
            .get(&(session.clone(), frame.clone()))
        {
            navs.push(nav.clone());
        }
        for ((owner, id), nav) in &self.owning_navigations {
            if owner != session && id == frame && !navs.contains(nav) {
                navs.push(nav.clone());
            }
        }
        navs
    }

    /// The guard's world in `frame`'s current document.
    pub(super) fn context(
        &self,
        session: &TargetSession,
        frame: &FrameId,
    ) -> Option<ExecutionContextId> {
        self.contexts
            .get(&(session.clone(), frame.clone()))
            .copied()
    }

    /// The frame whose current document's guard world is `context`.
    pub(super) fn frame_of(
        &self,
        session: &TargetSession,
        context: ExecutionContextId,
    ) -> Option<Frame> {
        self.contexts
            .iter()
            .find(|((owner, _), world)| owner == session && **world == context)
            .map(|((session, frame), context)| {
                let key = (session.clone(), frame.clone());
                let navigation = self
                    .owning_navigations
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| {
                        let fallback_loader = self.loaders.get(&key).cloned().unwrap_or_default();
                        NavigationKey::new(PageId(String::new()), fallback_loader)
                    });
                Frame {
                    session: session.clone(),
                    id: frame.clone(),
                    context: *context,
                    navigation,
                }
            })
    }

    /// Every live `(session, guard-world context)` currently tracked on this
    /// page, so an event such as Live view control release notifies every
    /// frame without polling (ADR 0048).
    pub(super) fn all_contexts(&self) -> Vec<(TargetSession, ExecutionContextId)> {
        self.contexts
            .iter()
            .map(|((session, _), context)| (session.clone(), *context))
            .collect()
    }

    /// Every live `(session, guard-world context)` whose owning main-frame
    /// navigation matches `navigation`, so Live view control takeover notifies
    /// only frames belonging to the snapshotted document load (ADR 0048).
    pub(super) fn contexts_for_navigation(
        &self,
        navigation: &NavigationKey,
    ) -> Vec<(TargetSession, ExecutionContextId)> {
        self.contexts
            .iter()
            .filter(|(key, _)| self.owning_navigations.get(*key) == Some(navigation))
            .map(|((session, _), context)| (session.clone(), *context))
            .collect()
    }

    /// The iframe target `session` detached.
    pub(super) fn forget_session(&mut self, session: &TargetSession) {
        self.mains.remove(session);
        self.parents.remove(session);
        self.owners.retain(|(owner, _), _| owner != session);
        self.contexts.retain(|(owner, _), _| owner != session);
        self.loaders.retain(|(owner, _), _| owner != session);
        self.owning_navigations
            .retain(|(owner, _), _| owner != session);
    }

    /// `frame` of `session` detached. When `removed` is `true` (not a
    /// cross-process `swap`), also forgets any out-of-process target session
    /// still holding `frame` so an in-flight `Failed` outcome arriving before
    /// `Target.detachedFromTarget` sees the frame is gone and flushes
    /// immediately.
    pub(super) fn forget_frame(&mut self, session: &TargetSession, frame: &FrameId, removed: bool) {
        if removed {
            self.owners.retain(|(_, id), _| id != frame);
            self.contexts.retain(|(_, id), _| id != frame);
            self.loaders.retain(|(_, id), _| id != frame);
            self.owning_navigations.retain(|(_, id), _| id != frame);
        } else {
            let key = (session.clone(), frame.clone());
            self.owners.remove(&key);
            self.contexts.remove(&key);
            self.loaders.remove(&key);
            self.owning_navigations.remove(&key);
        }
    }

    /// The owners between `frame` and the page, innermost first: each
    /// frame whose owner element the click's point goes through, with the
    /// session that holds that owner. An iframe in its own target's process
    /// is read in that target's main frame's viewport, so the way up jumps
    /// to that main frame; an out-of-process iframe's owner is in its
    /// parent target. `None` for a frame of a target no longer attached.
    pub(super) fn owner_chain(&self, frame: &Frame) -> Option<Vec<(TargetSession, FrameId)>> {
        let mut chain = Vec::new();
        let mut session = frame.session.clone();
        let mut current = frame.id.clone();
        loop {
            let main = self.mains.get(&session)?;
            if current != *main {
                chain.push((
                    session.clone(),
                    std::mem::replace(&mut current, main.clone()),
                ));
                continue;
            }
            let Some(parent) = self.parents.get(&session) else {
                return Some(chain);
            };
            let above = self.mains.get(parent)?.clone();
            chain.push((parent.clone(), std::mem::replace(&mut current, above)));
            session = parent.clone();
        }
    }
    /// Like [`Self::owner_chain`], returning `(owner_session, owner_frame_id,
    /// child_frame_id)` innermost first so each `DOM.getFrameOwner` lookup can
    /// resolve the `<iframe>` element inside the exact owning frame's isolated
    /// guard world (#4925).
    pub(super) fn owner_chain_with_host(
        &self,
        frame: &Frame,
    ) -> Option<Vec<(TargetSession, FrameId, FrameId)>> {
        let mut chain = Vec::new();
        let mut session = frame.session.clone();
        let mut current = frame.id.clone();
        let mut hops = 0usize;
        loop {
            hops += 1;
            if hops > 64 {
                return None;
            }
            let main = self.mains.get(&session)?;
            if current != *main {
                let host = self
                    .owners
                    .get(&(session.clone(), current.clone()))
                    .filter(|parent| *parent != &current)
                    .cloned()
                    .unwrap_or_else(|| main.clone());
                let child = std::mem::replace(&mut current, host.clone());
                chain.push((session.clone(), host, child));
                continue;
            }
            let Some(parent) = self.parents.get(&session) else {
                return Some(chain);
            };
            let above = self.mains.get(parent)?.clone();
            let host = self
                .owners
                .get(&(parent.clone(), current.clone()))
                .filter(|p| *p != &current)
                .cloned()
                .unwrap_or(above);
            let child = std::mem::replace(&mut current, host.clone());
            chain.push((parent.clone(), host, child));
            session = parent.clone();
        }
    }
}

/// Top-document obstruction verdict for a child-frame Consent prompt (#4925).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TopDocObstruction {
    /// Whether any non-empty portion of the frame is visible in the top
    /// document's viewport after ancestor clipping.
    pub(super) visible: bool,
    /// Whether the frame obstructs the top document (clipped visible area is at
    /// least half the top viewport, or it / a full-viewport backdrop covers the
    /// top viewport's center).
    pub(super) obstructs: bool,
    /// Unique CSS selector for the outermost `<iframe>` element in the top
    /// document, when known.
    pub(super) selector: Option<String>,
}

/// Evaluates ADR 0048's top-document obstruction rule on the clipped rectangle
/// of a child frame's outermost `<iframe>` in the top viewport (#4925).
pub(super) fn evaluate_top_doc_rect(rect: &FrameOwnerRect) -> TopDocObstruction {
    let viewport_area = rect.viewport_w.max(0.0) * rect.viewport_h.max(0.0);
    let width = (rect.right - rect.left).max(0.0);
    let height = (rect.bottom - rect.top).max(0.0);
    let visible = rect.visible && width > 0.0 && height > 0.0 && viewport_area > 0.0;
    let area = width * height;
    let obstructs = visible && (area >= viewport_area * 0.5 || rect.center_hit);
    TopDocObstruction {
        visible,
        obstructs,
        selector: rect.selector.clone(),
    }
}

#[cfg(test)]
mod tests;
