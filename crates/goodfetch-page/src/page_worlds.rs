//! A Page's worlds (ADR 0146): the isolated worlds the engine keeps in the
//! Page's documents, a field of the value its owner holds and shared with
//! the page's reader so cross-document navigations and detaches drop stale
//! entries without enabling `Runtime` (ADR 0019).
//!
//! Each `(session, frame)` holds independent slots for:
//! - the guard's isolated world (`goodfetch-guard`) along with the
//!   remote-object handle of its installed guard bundle (`check`, `disarm`,
//!   `setValue`, `settled`), created and installed once per frame and
//!   document; and
//! - the page-functions isolated world (`goodfetch-page-functions`) along with
//!   the remote-object handle of its installed result walker (`walk.js`),
//!   created and installed once per frame and document.
//!
//! Both slots are dropped together when the browser reports
//! `Page.frameNavigated`, `Page.frameDetached`, or
//! `Target.detachedFromTarget`. Out-of-process frames have their own
//! sessions and therefore hold independent entries.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::sync::Mutex;

/// Opaque per-frame generation token returned by [`PageWorlds::guard`] and
/// [`PageWorlds::page_function`] and checked by the `keep_*` methods so an
/// in-flight `Page.createIsolatedWorld` or walker install never caches a
/// context ID or handle after that frame navigated or detached (or its
/// session detached), while unrelated frames and sessions remain unaffected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WorldGeneration(u64);

/// The worlds the engine keeps in one Page's documents; its clones share
/// them.
#[derive(Clone, Debug, Default)]
pub(crate) struct PageWorlds(Arc<Mutex<State>>);

#[derive(Debug, Default)]
struct State {
    /// Monotonic counter supplying distinct generation tokens per frame entry.
    next_generation: u64,
    /// Kept worlds keyed by `session_id -> frame_id`.
    sessions: BTreeMap<String, BTreeMap<String, FrameWorld>>,
}

#[derive(Debug)]
struct FrameWorld {
    /// Generation token for this `(session, frame)` entry; dropped when the
    /// frame navigates or detaches, or when its session detaches.
    generation: WorldGeneration,
    /// The guard's isolated world in this frame's current document.
    guard: GuardWorld,
    /// The page-functions isolated world and its installed walker handle in
    /// this frame's current document.
    page_function: PageFunctionWorld,
}

#[derive(Debug, Default)]
struct GuardWorld {
    /// The execution context ID of the guard's isolated world once created.
    context: Option<i64>,
    /// The `Runtime.RemoteObjectId` of the guard helper bundle installed in
    /// `context`, cleared whenever `context` changes or is dropped.
    bundle: Option<Arc<str>>,
    /// Whether a guard world has already been created in this frame's
    /// current document (cleared when the frame navigates or detaches).
    created_in_document: bool,
    /// Whether the guard helper bundle has already been evaluated in this
    /// frame's current document (cleared when the frame navigates or detaches).
    bundle_installed_in_document: bool,
}

#[derive(Debug, Default)]
struct PageFunctionWorld {
    /// The execution context ID of the page-functions isolated world once
    /// created.
    context: Option<i64>,
    /// The `Runtime.RemoteObjectId` of the walker helper bundle installed in
    /// `context`, cleared whenever `context` changes or is dropped.
    walker: Option<Arc<str>>,
    /// Whether a page-functions isolated world has already been created in
    /// this frame's current document (cleared when the frame navigates or
    /// detaches).
    created_in_document: bool,
}

impl State {
    fn entry_mut(&mut self, session: &str, frame: &str) -> &mut FrameWorld {
        if let Some(frames) = self.sessions.get(session)
            && frames.contains_key(frame)
        {
            return self
                .sessions
                .get_mut(session)
                .and_then(|frames| frames.get_mut(frame))
                .expect("invariant: checked frame presence above");
        }
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = WorldGeneration(self.next_generation);
        self.sessions
            .entry(session.to_owned())
            .or_default()
            .entry(frame.to_owned())
            .or_insert_with(|| FrameWorld {
                generation,
                guard: GuardWorld::default(),
                page_function: PageFunctionWorld::default(),
            })
    }
}

impl PageWorlds {
    /// The context of the guard's world in `frame` on `session`, when one
    /// is kept, paired with that frame's current generation token.
    pub(crate) fn guard(&self, session: &str, frame: &str) -> (Option<i64>, WorldGeneration) {
        let mut state = self.0.lock();
        let entry = state.entry_mut(session, frame);
        (entry.guard.context, entry.generation)
    }

    /// Keeps `context` as the guard's world in `frame` on `session`, unless
    /// that frame navigated or detached (or its session detached) since
    /// `generation` was read.
    ///
    /// Returns `true` if a guard world had already been created for this
    /// frame's current document before this call (i.e. this creation is
    /// past the document's first, counted on `C2.world_creations`).
    pub(crate) fn keep_guard(
        &self,
        session: &str,
        frame: &str,
        context: i64,
        generation: WorldGeneration,
    ) -> bool {
        let mut state = self.0.lock();
        let Some(entry) = state
            .sessions
            .get_mut(session)
            .and_then(|frames| frames.get_mut(frame))
        else {
            return false;
        };
        if entry.generation != generation {
            return false;
        }
        let already_created = entry.guard.created_in_document;
        if entry.guard.context != Some(context) {
            entry.guard.context = Some(context);
            entry.guard.bundle = None;
        }
        entry.guard.created_in_document = true;
        already_created
    }

    /// The guard's isolated world context and installed helper bundle handle
    /// in `frame` on `session`, when kept, paired with that frame's current
    /// generation token.
    pub(crate) fn guard_bundle(
        &self,
        session: &str,
        frame: &str,
    ) -> (Option<i64>, Option<Arc<str>>, WorldGeneration) {
        let mut state = self.0.lock();
        let entry = state.entry_mut(session, frame);
        (
            entry.guard.context,
            entry.guard.bundle.clone(),
            entry.generation,
        )
    }

    /// Keeps `bundle`, the remote-object handle of the installed guard helper
    /// bundle, for `context` in `frame` on `session`, unless that frame
    /// navigated/detached or `context` was replaced since `generation`.
    ///
    /// Returns `true` if the guard bundle had already been evaluated for this
    /// frame's current document before this call (counted on
    /// `C3.script_sends`).
    pub(crate) fn keep_guard_bundle(
        &self,
        session: &str,
        frame: &str,
        context: i64,
        bundle: Arc<str>,
        generation: WorldGeneration,
    ) -> bool {
        let mut state = self.0.lock();
        let Some(entry) = state
            .sessions
            .get_mut(session)
            .and_then(|frames| frames.get_mut(frame))
        else {
            return false;
        };
        if entry.generation != generation || entry.guard.context != Some(context) {
            return false;
        }
        let already_installed = entry.guard.bundle_installed_in_document;
        entry.guard.bundle = Some(bundle);
        entry.guard.bundle_installed_in_document = true;
        already_installed
    }

    /// The kept guard bundle handle for an explicit guard world `context` in
    /// `frame` on `session` (such as a Consent prompt runner element in any
    /// frame), when one is kept for that exact context.
    pub(crate) fn guard_bundle_for_context(
        &self,
        session: &str,
        frame: &str,
        context: i64,
    ) -> (Option<Arc<str>>, WorldGeneration) {
        let mut state = self.0.lock();
        let entry = state.entry_mut(session, frame);
        let bundle = (entry.guard.context == Some(context))
            .then(|| entry.guard.bundle.clone())
            .flatten();
        (bundle, entry.generation)
    }

    /// Keeps `bundle` for an explicit guard world `context` in `frame` on
    /// `session`, registering `context` if none was recorded yet for that
    /// frame, unless the frame navigated or detached since `generation`.
    ///
    /// Returns `true` if a guard bundle had already been evaluated for this
    /// frame's current document before this call.
    pub(crate) fn keep_guard_bundle_for_context(
        &self,
        session: &str,
        frame: &str,
        context: i64,
        bundle: Arc<str>,
        generation: WorldGeneration,
    ) -> bool {
        let mut state = self.0.lock();
        let Some(entry) = state
            .sessions
            .get_mut(session)
            .and_then(|frames| frames.get_mut(frame))
        else {
            return false;
        };
        if entry.generation != generation {
            return false;
        }
        let already_installed = entry.guard.bundle_installed_in_document;
        entry.guard.context = Some(context);
        entry.guard.bundle = Some(bundle);
        entry.guard.created_in_document = true;
        entry.guard.bundle_installed_in_document = true;
        already_installed
    }

    /// Forgets the guard's world `context` and its bundle handle in `frame` on
    /// `session` (e.g. after Chromium dropped it), unless another call has
    /// kept a newer context since.
    pub(crate) fn forget_guard(&self, session: &str, frame: &str, context: i64) {
        let mut state = self.0.lock();
        if let Some(entry) = state
            .sessions
            .get_mut(session)
            .and_then(|frames| frames.get_mut(frame))
            && entry.guard.context == Some(context)
        {
            entry.guard.context = None;
            entry.guard.bundle = None;
        }
    }

    /// The page-functions isolated world context and installed walker handle
    /// in `frame` on `session`, when kept, paired with that frame's current
    /// generation token.
    pub(crate) fn page_function(
        &self,
        session: &str,
        frame: &str,
    ) -> (Option<i64>, Option<Arc<str>>, WorldGeneration) {
        let mut state = self.0.lock();
        let entry = state.entry_mut(session, frame);
        (
            entry.page_function.context,
            entry.page_function.walker.clone(),
            entry.generation,
        )
    }

    /// Keeps `context` as the page-functions isolated world in `frame` on
    /// `session`, unless that frame navigated or detached (or its session
    /// detached) since `generation` was read.
    ///
    /// Returns `true` if a page-functions world had already been created for
    /// this frame's current document before this call (counted on
    /// `C2.world_creations`).
    pub(crate) fn keep_page_function_world(
        &self,
        session: &str,
        frame: &str,
        context: i64,
        generation: WorldGeneration,
    ) -> bool {
        let mut state = self.0.lock();
        let Some(entry) = state
            .sessions
            .get_mut(session)
            .and_then(|frames| frames.get_mut(frame))
        else {
            return false;
        };
        if entry.generation != generation {
            return false;
        }
        let already_created = entry.page_function.created_in_document;
        if entry.page_function.context != Some(context) {
            entry.page_function.context = Some(context);
            entry.page_function.walker = None;
        }
        entry.page_function.created_in_document = true;
        already_created
    }

    /// Keeps `walker`, the remote-object handle of the installed walker
    /// bundle, for `context` in `frame` on `session`, unless that frame
    /// navigated/detached or `context` was replaced since `generation`.
    pub(crate) fn keep_page_function_walker(
        &self,
        session: &str,
        frame: &str,
        context: i64,
        walker: Arc<str>,
        generation: WorldGeneration,
    ) -> bool {
        let mut state = self.0.lock();
        let Some(entry) = state
            .sessions
            .get_mut(session)
            .and_then(|frames| frames.get_mut(frame))
        else {
            return false;
        };
        if entry.generation != generation || entry.page_function.context != Some(context) {
            return false;
        }
        entry.page_function.walker = Some(walker);
        true
    }

    /// Forgets the page-functions world `context` and its walker handle in
    /// `frame` on `session` (e.g. after Chromium dropped it), unless another
    /// call has kept a newer context since.
    pub(crate) fn forget_page_function(&self, session: &str, frame: &str, context: i64) {
        let mut state = self.0.lock();
        if let Some(entry) = state
            .sessions
            .get_mut(session)
            .and_then(|frames| frames.get_mut(frame))
            && entry.page_function.context == Some(context)
        {
            entry.page_function.context = None;
            entry.page_function.walker = None;
        }
    }

    /// Drops the worlds kept for `frame` on `session` after a cross-document
    /// `Page.frameNavigated`.
    pub(crate) fn frame_navigated(&self, session: &str, frame: &str) {
        self.drop_frame(session, frame);
    }

    /// Drops the worlds kept for `frame` on `session` after
    /// `Page.frameDetached`.
    pub(crate) fn frame_detached(&self, session: &str, frame: &str) {
        self.drop_frame(session, frame);
    }

    /// Drops all worlds kept on `session` after `Target.detachedFromTarget`.
    pub(crate) fn session_detached(&self, session: &str) {
        let mut state = self.0.lock();
        state.sessions.remove(session);
    }

    fn drop_frame(&self, session: &str, frame: &str) {
        let mut state = self.0.lock();
        if let Some(frames) = state.sessions.get_mut(session) {
            frames.remove(frame);
            if frames.is_empty() {
                state.sessions.remove(session);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::PageWorlds;

    /// Unrelated subframe navigations/detaches and other-session detaches
    /// must not discard an in-flight world creation on another frame.
    #[test]
    fn unrelated_frame_or_session_events_do_not_drop_in_flight_keep_guard() {
        let worlds = PageWorlds::default();

        let (kept, main_gen) = worlds.guard("page", "main");
        assert_eq!(kept, None);

        // Unrelated subframe navigates and detaches, and an unrelated OOPIF
        // session detaches, all while `main`'s world creation is in flight.
        worlds.frame_navigated("page", "ad-frame");
        worlds.frame_detached("page", "ad-frame");
        worlds.session_detached("oopif-1");

        // `main`'s in-flight creation still caches cleanly as its first world.
        assert!(!worlds.keep_guard("page", "main", 11, main_gen));
        assert_eq!(worlds.guard("page", "main").0, Some(11));

        // A second keep in the same document reports `already_created = true`.
        let (_, same_gen) = worlds.guard("page", "main");
        assert!(worlds.keep_guard("page", "main", 12, same_gen));
        assert_eq!(worlds.guard("page", "main").0, Some(12));
    }

    /// Navigation or detach of the same frame, or detach of its session,
    /// rejects a stale in-flight `keep_guard` even after a newer read starts.
    #[test]
    fn same_frame_or_session_invalidation_rejects_stale_in_flight_keep_guard() {
        let worlds = PageWorlds::default();

        // Same-frame navigation while in flight, with a newer read started.
        let (_, old_gen) = worlds.guard("page", "main");
        worlds.frame_navigated("page", "main");
        let (_, new_gen) = worlds.guard("page", "main");
        assert!(!worlds.keep_guard("page", "main", 1, old_gen));
        assert_eq!(worlds.guard("page", "main").0, None);
        assert!(!worlds.keep_guard("page", "main", 2, new_gen));
        assert_eq!(worlds.guard("page", "main").0, Some(2));

        // Same-frame detach while in flight.
        let (_, sub_gen) = worlds.guard("page", "sub");
        worlds.frame_detached("page", "sub");
        assert!(!worlds.keep_guard("page", "sub", 3, sub_gen));
        assert_eq!(worlds.guard("page", "sub").0, None);

        // Same-session detach while in flight.
        let (_, oopif_gen) = worlds.guard("oopif-2", "child");
        worlds.session_detached("oopif-2");
        assert!(!worlds.keep_guard("oopif-2", "child", 4, oopif_gen));
        assert_eq!(worlds.guard("oopif-2", "child").0, None);
    }

    /// The page-functions world and its walker handle live independently of
    /// the guard world, share the frame's generation, and drop together on
    /// navigation (including reused-page navigations) and detach.
    #[test]
    fn page_function_world_and_walker_stay_independent_and_drop_on_navigation() {
        let worlds = PageWorlds::default();

        // Guard world creation does not mark page-functions world created.
        let (_, guard_gen) = worlds.guard("page", "main");
        assert!(!worlds.keep_guard("page", "main", 10, guard_gen));

        let (pf_ctx, pf_walker, pf_gen) = worlds.page_function("page", "main");
        assert_eq!(pf_ctx, None);
        assert!(pf_walker.is_none());
        assert_eq!(pf_gen, guard_gen);

        assert!(!worlds.keep_page_function_world("page", "main", 20, pf_gen));
        assert!(worlds.keep_page_function_walker(
            "page",
            "main",
            20,
            Arc::from("walker-20"),
            pf_gen
        ));

        let (kept_ctx, kept_walker, _) = worlds.page_function("page", "main");
        assert_eq!(kept_ctx, Some(20));
        assert_eq!(kept_walker.as_deref(), Some("walker-20"));
        // Guard world stays intact.
        assert_eq!(worlds.guard("page", "main").0, Some(10));

        // Forgetting the page-functions context clears its walker too, without touching guard.
        worlds.forget_page_function("page", "main", 20);
        assert_eq!(worlds.page_function("page", "main").0, None);
        assert!(worlds.page_function("page", "main").1.is_none());
        assert_eq!(worlds.guard("page", "main").0, Some(10));

        // Recreating within the same document reports `already_created = true`.
        let (_, _, same_gen) = worlds.page_function("page", "main");
        assert!(worlds.keep_page_function_world("page", "main", 21, same_gen));
        // Stale walker for old context 20 is rejected.
        assert!(!worlds.keep_page_function_walker(
            "page",
            "main",
            20,
            Arc::from("walker-20"),
            same_gen
        ));
        assert!(worlds.keep_page_function_walker(
            "page",
            "main",
            21,
            Arc::from("walker-21"),
            same_gen
        ));

        // Navigation (e.g. a reused page loading its next document) drops both worlds
        // and resets `created_in_document` so the next document starts clean.
        worlds.frame_navigated("page", "main");
        assert_eq!(worlds.guard("page", "main").0, None);
        let (next_ctx, next_walker, next_gen) = worlds.page_function("page", "main");
        assert_eq!(next_ctx, None);
        assert!(next_walker.is_none());
        // Stale in-flight keeps from old generation are rejected.
        assert!(!worlds.keep_page_function_world("page", "main", 22, same_gen));
        assert!(!worlds.keep_page_function_walker(
            "page",
            "main",
            21,
            Arc::from("walker-21"),
            same_gen
        ));
        // First creation on the new document reports `already_created = false`.
        assert!(!worlds.keep_page_function_world("page", "main", 30, next_gen));
    }
}
