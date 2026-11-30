//! A Page's worlds (ADR 0146): the isolated worlds the engine keeps in the
//! Page's documents, a field of the value its owner holds and shared with
//! the page's reader so cross-document navigations and detaches drop stale
//! entries without enabling `Runtime` (ADR 0019).
//!
//! Each `(session, frame)` holds its own guard isolated world context ID,
//! created on first read in that frame's document (including a navigation's
//! composed detection read) and dropped when the browser reports
//! `Page.frameNavigated`, `Page.frameDetached`, or
//! `Target.detachedFromTarget`. Out-of-process frames have their own
//! sessions and therefore hold independent entries.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::sync::Mutex;

/// Opaque per-frame generation token returned by [`PageWorlds::guard`] and
/// checked by [`PageWorlds::keep_guard`] so an in-flight
/// `Page.createIsolatedWorld` never caches a context ID after that frame
/// navigated or detached (or its session detached), while unrelated frames
/// and sessions remain unaffected.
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
    /// Kept guard worlds keyed by `session_id -> frame_id`.
    sessions: BTreeMap<String, BTreeMap<String, FrameWorld>>,
}

#[derive(Debug)]
struct FrameWorld {
    /// Generation token for this `(session, frame)` entry; dropped when the
    /// frame navigates or detaches, or when its session detaches.
    generation: WorldGeneration,
    /// The execution context ID of the guard's isolated world in this
    /// frame's current document, once created.
    context: Option<i64>,
    /// Whether a guard world has already been created in this frame's
    /// current document (cleared when the frame navigates or detaches).
    created_in_document: bool,
}

impl PageWorlds {
    /// The context of the guard's world in `frame` on `session`, when one
    /// is kept, paired with that frame's current generation token.
    pub(crate) fn guard(&self, session: &str, frame: &str) -> (Option<i64>, WorldGeneration) {
        let mut state = self.0.lock();
        if let Some(world) = state
            .sessions
            .get(session)
            .and_then(|frames| frames.get(frame))
        {
            return (world.context, world.generation);
        }
        state.next_generation = state.next_generation.wrapping_add(1);
        let generation = WorldGeneration(state.next_generation);
        state
            .sessions
            .entry(session.to_owned())
            .or_default()
            .insert(
                frame.to_owned(),
                FrameWorld {
                    generation,
                    context: None,
                    created_in_document: false,
                },
            );
        (None, generation)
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
        let already_created = entry.created_in_document;
        entry.context = Some(context);
        entry.created_in_document = true;
        already_created
    }

    /// Forgets the guard's world `context` in `frame` on `session` (e.g.
    /// after Chromium dropped it), unless another call has kept a newer
    /// context since.
    pub(crate) fn forget_guard(&self, session: &str, frame: &str, context: i64) {
        let mut state = self.0.lock();
        if let Some(entry) = state
            .sessions
            .get_mut(session)
            .and_then(|frames| frames.get_mut(frame))
            && entry.context == Some(context)
        {
            entry.context = None;
        }
    }

    /// Drops the world kept for `frame` on `session` after a cross-document
    /// `Page.frameNavigated`.
    pub(crate) fn frame_navigated(&self, session: &str, frame: &str) {
        self.drop_frame(session, frame);
    }

    /// Drops the world kept for `frame` on `session` after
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
}
