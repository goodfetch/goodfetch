//! A Page's worlds (ADR 0146): the isolated worlds the engine keeps in the
//! Page's documents, a field of the value its owner holds and shared with
//! the page's reader so cross-document navigations and detaches drop stale
//! entries without enabling `Runtime` (ADR 0019).
//!
//! Each `(session, frame)` holds its own guard isolated world context ID,
//! created on first read in that frame's document and dropped when the
//! browser reports `Page.frameNavigated`, `Page.frameDetached`, or
//! `Target.detachedFromTarget`. Out-of-process frames have their own
//! sessions and therefore hold independent entries.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::sync::Mutex;

/// The worlds the engine keeps in one Page's documents; its clones share
/// them.
#[derive(Clone, Debug, Default)]
pub(crate) struct PageWorlds(Arc<Mutex<State>>);

#[derive(Debug, Default)]
struct State {
    /// Monotonic generation bumped on every navigation or detach so an
    /// in-flight `Page.createIsolatedWorld` started before the event never
    /// caches a context ID from the previous document.
    generation: u64,
    /// Kept guard worlds keyed by `session_id -> frame_id`.
    sessions: BTreeMap<String, BTreeMap<String, FrameWorld>>,
}

#[derive(Debug, Default)]
struct FrameWorld {
    /// The execution context ID of the guard's isolated world in this
    /// frame's current document, once created.
    context: Option<i64>,
    /// Whether a guard world has already been created in this frame's
    /// current document (cleared when the frame navigates or detaches).
    created_in_document: bool,
}

impl PageWorlds {
    /// The context of the guard's world in `frame` on `session`, when one
    /// is kept, paired with the registry's current generation.
    pub(crate) fn guard(&self, session: &str, frame: &str) -> (Option<i64>, u64) {
        let state = self.0.lock();
        let context = state
            .sessions
            .get(session)
            .and_then(|frames| frames.get(frame))
            .and_then(|world| world.context);
        (context, state.generation)
    }

    /// Keeps `context` as the guard's world in `frame` on `session`, unless
    /// a navigation or detach happened since `generation` was read.
    ///
    /// Returns `true` if a guard world had already been created for this
    /// frame's current document before this call (i.e. this creation is
    /// past the document's first, counted on `C2.world_creations`).
    pub(crate) fn keep_guard(
        &self,
        session: &str,
        frame: &str,
        context: i64,
        generation: u64,
    ) -> bool {
        let mut state = self.0.lock();
        if state.generation != generation {
            return false;
        }
        let entry = state
            .sessions
            .entry(session.to_owned())
            .or_default()
            .entry(frame.to_owned())
            .or_default();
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
        let mut state = self.0.lock();
        state.generation = state.generation.wrapping_add(1);
        if let Some(frames) = state.sessions.get_mut(session) {
            frames.remove(frame);
        }
    }

    /// Drops the world kept for `frame` on `session` after
    /// `Page.frameDetached`.
    pub(crate) fn frame_detached(&self, session: &str, frame: &str) {
        let mut state = self.0.lock();
        state.generation = state.generation.wrapping_add(1);
        if let Some(frames) = state.sessions.get_mut(session) {
            frames.remove(frame);
        }
    }

    /// Drops all worlds kept on `session` after `Target.detachedFromTarget`.
    pub(crate) fn session_detached(&self, session: &str) {
        let mut state = self.0.lock();
        state.generation = state.generation.wrapping_add(1);
        state.sessions.remove(session);
    }
}
