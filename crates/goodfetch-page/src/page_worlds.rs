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
use std::future::Future;
use std::sync::Arc;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::sync::Mutex;

/// Opaque per-frame generation token returned by
/// [`PageWorlds::main_page_function`] and held internally by
/// [`PageWorlds::get_or_create_guard`] so an in-flight
/// `Page.createIsolatedWorld` or walker install never caches a context ID or
/// handle after that frame navigated or detached (or its session detached),
/// while unrelated frames and sessions remain unaffected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WorldGeneration(u64);

/// The worlds the engine keeps in one Page's documents; its clones share
/// them.
#[derive(Clone, Debug)]
pub(crate) struct PageWorlds {
    main_session: Arc<str>,
    state: Arc<Mutex<State>>,
}

/// An active out-of-process iframe target attached under a Page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OopifEntry {
    /// The child iframe's flat CDP session ID.
    pub(crate) session: String,
    /// The parent target's flat CDP session ID (page or enclosing OOPIF).
    pub(crate) parent: String,
    /// The child iframe's target ID.
    pub(crate) target: String,
}

#[derive(Debug)]
struct RegisteredOopif {
    entry: OopifEntry,
    gone: CancellationToken,
}

#[derive(Debug, Default)]
struct State {
    /// Monotonic counter supplying distinct generation tokens per frame entry.
    next_generation: u64,
    /// Kept worlds keyed by `session_id -> frame_id`.
    sessions: BTreeMap<String, BTreeMap<String, FrameWorld>>,
    /// Active out-of-process iframe targets keyed by their `session_id`.
    oopifs: BTreeMap<String, RegisteredOopif>,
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

/// State of a single-flight `Page.createIsolatedWorld` request for a frame's
/// guard world.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GuardWaitState {
    Pending,
    Ready(i64),
    Retry,
}

type GuardWaitTx = watch::Sender<GuardWaitState>;

/// Handle held by a peer task waiting for an in-flight guard world creation on
/// the same `(session, frame)` document.
struct GuardWaiter(watch::Receiver<GuardWaitState>);

impl GuardWaiter {
    /// Awaits the in-flight creator: returns `Some(context)` on success, or
    /// `None` if the creator failed/dropped or the frame navigated and the
    /// caller should retry.
    async fn wait(mut self) -> Option<i64> {
        let state = *self
            .0
            .wait_for(|state| !matches!(state, GuardWaitState::Pending))
            .await
            .ok()?;
        match state {
            GuardWaitState::Ready(context) => Some(context),
            GuardWaitState::Pending | GuardWaitState::Retry => None,
        }
    }
}

/// State-layer outcome of [`State::acquire_guard`], decoupled from [`PageWorlds`]'s
/// `Arc` wrapper so `GuardCreator` construction stays outside the lock.
enum GuardAcquireStep {
    Ready(i64),
    Wait(GuardWaiter),
    Create {
        generation: WorldGeneration,
        tx: GuardWaitTx,
    },
}

/// Outcome of asking [`PageWorlds`] for a frame's guard isolated world:
/// already cached, currently being created by a peer task (wait on the
/// waiter), or unclaimed (this caller creates it once and calls
/// [`GuardCreator::finish`]).
enum GuardAcquire {
    /// A guard world context is already cached for this `(session, frame)`.
    Ready(i64),
    /// Another task is creating the guard world for this `(session, frame)`.
    Wait(GuardWaiter),
    /// No guard world is cached or in flight; this caller owns creation.
    Create(GuardCreator),
}

/// Single-flight token for creating a `(session, frame)` guard world.
/// Dropping without calling [`Self::finish`] (e.g. on CDP error or task
/// cancellation) clears the in-flight slot and wakes any waiting callers so
/// none ever stalls.
struct GuardCreator {
    worlds: PageWorlds,
    session: String,
    frame: String,
    generation: WorldGeneration,
    tx: Option<GuardWaitTx>,
}

impl GuardCreator {
    /// Caches `context` in [`PageWorlds`] (unless the frame navigated or
    /// detached since acquisition) and wakes all waiting callers.
    ///
    /// Returns `true` if a guard world had already been created in this
    /// frame's current document before this call (`C2.world_creations`).
    fn finish(mut self, context: i64) -> bool {
        let tx = self.tx.take();
        let (already_created, kept) = self.worlds.state.lock().finish_guard(
            &self.session,
            &self.frame,
            self.generation,
            context,
        );
        if let Some(tx) = tx {
            let next = if kept {
                GuardWaitState::Ready(context)
            } else {
                GuardWaitState::Retry
            };
            let _ = tx.send(next);
        }
        already_created
    }
}

impl Drop for GuardCreator {
    fn drop(&mut self) {
        let Some(tx) = self.tx.take() else {
            return;
        };
        if let Some(mut state) = self.worlds.state.lock_on_drop() {
            state.cancel_guard(&self.session, &self.frame, self.generation);
        }
        let _ = tx.send(GuardWaitState::Retry);
    }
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
    /// Single-flight creation channel shared while one task is awaiting
    /// `Page.createIsolatedWorld` for this `(session, frame)` document.
    in_flight: Option<(GuardWaitTx, watch::Receiver<GuardWaitState>)>,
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
    fn entry_existing_mut(&mut self, session: &str, frame: &str) -> Option<&mut FrameWorld> {
        self.sessions
            .get_mut(session)
            .and_then(|frames| frames.get_mut(frame))
    }

    fn entry_mut(&mut self, session: &str, frame: &str) -> &mut FrameWorld {
        if let Some(frames) = self.sessions.get(session)
            && frames.contains_key(frame)
        {
            return self
                .entry_existing_mut(session, frame)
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

    fn acquire_guard(&mut self, session: &str, frame: &str) -> GuardAcquireStep {
        let entry = self.entry_mut(session, frame);
        if let Some(context) = entry.guard.context {
            return GuardAcquireStep::Ready(context);
        }
        if let Some((_, rx)) = &entry.guard.in_flight {
            return GuardAcquireStep::Wait(GuardWaiter(rx.clone()));
        }
        let generation = entry.generation;
        let (tx, rx) = watch::channel(GuardWaitState::Pending);
        entry.guard.in_flight = Some((tx.clone(), rx));
        GuardAcquireStep::Create { generation, tx }
    }

    fn finish_guard(
        &mut self,
        session: &str,
        frame: &str,
        generation: WorldGeneration,
        context: i64,
    ) -> (bool, bool) {
        let Some(entry) = self.entry_existing_mut(session, frame) else {
            return (false, false);
        };
        if entry.generation != generation {
            return (false, false);
        }
        entry.guard.in_flight = None;
        let already = entry.guard.created_in_document;
        if entry.guard.context != Some(context) {
            entry.guard.context = Some(context);
            entry.guard.bundle = None;
        }
        entry.guard.created_in_document = true;
        (already, true)
    }

    fn cancel_guard(&mut self, session: &str, frame: &str, generation: WorldGeneration) {
        if let Some(entry) = self.entry_existing_mut(session, frame)
            && entry.generation == generation
        {
            entry.guard.in_flight = None;
        }
    }

    fn guard_bundle(
        &mut self,
        session: &str,
        frame: &str,
    ) -> (Option<i64>, Option<Arc<str>>, WorldGeneration) {
        let entry = self.entry_mut(session, frame);
        (
            entry.guard.context,
            entry.guard.bundle.clone(),
            entry.generation,
        )
    }

    fn keep_guard_bundle(
        &mut self,
        session: &str,
        frame: &str,
        context: i64,
        bundle: Arc<str>,
        generation: WorldGeneration,
    ) -> bool {
        let Some(entry) = self.entry_existing_mut(session, frame) else {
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

    fn guard_bundle_for_context(
        &mut self,
        session: &str,
        frame: &str,
        context: i64,
    ) -> (Option<Arc<str>>, WorldGeneration) {
        let entry = self.entry_mut(session, frame);
        let bundle = (entry.guard.context == Some(context))
            .then(|| entry.guard.bundle.clone())
            .flatten();
        (bundle, entry.generation)
    }

    fn keep_guard_bundle_for_context(
        &mut self,
        session: &str,
        frame: &str,
        context: i64,
        bundle: Arc<str>,
        generation: WorldGeneration,
    ) -> bool {
        let Some(entry) = self.entry_existing_mut(session, frame) else {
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

    fn forget_guard(&mut self, session: &str, frame: &str, context: i64) {
        if let Some(entry) = self.entry_existing_mut(session, frame)
            && entry.guard.context == Some(context)
        {
            entry.guard.context = None;
            entry.guard.bundle = None;
        }
    }

    fn page_function(
        &mut self,
        session: &str,
        frame: &str,
    ) -> (Option<i64>, Option<Arc<str>>, WorldGeneration) {
        let entry = self.entry_mut(session, frame);
        (
            entry.page_function.context,
            entry.page_function.walker.clone(),
            entry.generation,
        )
    }

    fn keep_page_function_world(
        &mut self,
        session: &str,
        frame: &str,
        context: i64,
        generation: WorldGeneration,
    ) -> bool {
        let Some(entry) = self.entry_existing_mut(session, frame) else {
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

    fn keep_page_function_walker(
        &mut self,
        session: &str,
        frame: &str,
        context: i64,
        walker: Arc<str>,
        generation: WorldGeneration,
    ) -> bool {
        let Some(entry) = self.entry_existing_mut(session, frame) else {
            return false;
        };
        if entry.generation != generation || entry.page_function.context != Some(context) {
            return false;
        }
        entry.page_function.walker = Some(walker);
        true
    }

    fn forget_page_function(&mut self, session: &str, frame: &str, context: i64) {
        if let Some(entry) = self.entry_existing_mut(session, frame)
            && entry.page_function.context == Some(context)
        {
            entry.page_function.context = None;
            entry.page_function.walker = None;
        }
    }

    fn register_oopif(
        &mut self,
        session: String,
        parent: String,
        target: String,
        gone: CancellationToken,
    ) {
        if gone.is_cancelled() {
            return;
        }
        self.oopifs.insert(
            session.clone(),
            RegisteredOopif {
                entry: OopifEntry {
                    session,
                    parent,
                    target,
                },
                gone,
            },
        );
    }

    fn oopifs(&mut self) -> (Vec<OopifEntry>, Vec<GuardWaitTx>) {
        let cancelled: Vec<String> = self
            .oopifs
            .iter()
            .filter(|(_, oopif)| oopif.gone.is_cancelled())
            .map(|(session, _)| session.clone())
            .collect();
        let mut waiters = Vec::new();
        for session in cancelled {
            waiters.extend(self.detach_session(&session));
        }
        let entries = self
            .oopifs
            .values()
            .map(|oopif| oopif.entry.clone())
            .collect();
        (entries, waiters)
    }

    fn detach_session(&mut self, session: &str) -> Vec<GuardWaitTx> {
        let mut worklist = vec![session.to_owned()];
        let mut waiters = Vec::new();
        while let Some(current) = worklist.pop() {
            self.oopifs.remove(&current);
            if let Some(frames) = self.sessions.remove(&current) {
                for mut entry in frames.into_values() {
                    if let Some((tx, _)) = entry.guard.in_flight.take() {
                        waiters.push(tx);
                    }
                }
            }
            let children: Vec<String> = self
                .oopifs
                .iter()
                .filter(|(_, oopif)| oopif.entry.parent == current)
                .map(|(child_session, _)| child_session.clone())
                .collect();
            for child_session in children {
                self.oopifs.remove(&child_session);
                worklist.push(child_session);
            }
        }
        waiters
    }

    fn drop_frame(&mut self, session: &str, frame: &str) -> Option<GuardWaitTx> {
        let mut removed = None;
        if let Some(frames) = self.sessions.get_mut(session) {
            removed = frames.remove(frame);
            if frames.is_empty() {
                self.sessions.remove(session);
            }
        }
        removed.and_then(|mut entry| entry.guard.in_flight.take().map(|(tx, _)| tx))
    }
}

impl PageWorlds {
    /// Creates a registry bound to the page's own target `main_session`.
    pub(crate) fn for_page(main_session: impl Into<Arc<str>>) -> Self {
        Self {
            main_session: main_session.into(),
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// Returns a view of this same shared registry whose default session is
    /// `session` (for an out-of-process child frame's [`PageDriver`]).
    pub(crate) fn for_session(&self, session: impl Into<Arc<str>>) -> Self {
        Self {
            main_session: session.into(),
            state: Arc::clone(&self.state),
        }
    }

    /// Returns the guard world context for `frame` on the page's main session,
    /// creating it once via `create` with single-flight deduplication.
    pub(crate) async fn get_or_create_main_guard<F, Fut, E>(
        &self,
        frame: &str,
        create: F,
    ) -> Result<(i64, bool), E>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<i64, E>>,
    {
        self.get_or_create_guard(&self.main_session, frame, create)
            .await
    }

    /// The guard's isolated world context and installed helper bundle handle
    /// in `frame` on the page's main session, paired with its generation.
    pub(crate) fn main_guard_bundle(
        &self,
        frame: &str,
    ) -> (Option<i64>, Option<Arc<str>>, WorldGeneration) {
        self.guard_bundle(&self.main_session, frame)
    }

    /// Keeps `bundle` for `context` in `frame` on the page's main session.
    pub(crate) fn keep_main_guard_bundle(
        &self,
        frame: &str,
        context: i64,
        bundle: Arc<str>,
        generation: WorldGeneration,
    ) -> bool {
        self.keep_guard_bundle(&self.main_session, frame, context, bundle, generation)
    }

    /// Forgets the guard's world `context` and its bundle handle in `frame` on
    /// the page's main session.
    pub(crate) fn forget_main_guard(&self, frame: &str, context: i64) {
        self.forget_guard(&self.main_session, frame, context);
    }

    /// The page-functions isolated world context and installed walker handle
    /// in `frame` on the page's main session, when kept, paired with that
    /// frame's current generation token.
    pub(crate) fn main_page_function(
        &self,
        frame: &str,
    ) -> (Option<i64>, Option<Arc<str>>, WorldGeneration) {
        self.state.lock().page_function(&self.main_session, frame)
    }

    /// Keeps `context` as the page-functions isolated world in `frame` on the
    /// page's main session, unless that frame navigated or detached (or its
    /// session detached) since `generation` was read.
    ///
    /// Returns `true` if a page-functions world had already been created for
    /// this frame's current document before this call (counted on
    /// `C2.world_creations`).
    pub(crate) fn keep_main_page_function_world(
        &self,
        frame: &str,
        context: i64,
        generation: WorldGeneration,
    ) -> bool {
        self.state
            .lock()
            .keep_page_function_world(&self.main_session, frame, context, generation)
    }

    /// Keeps `walker`, the remote-object handle of the installed walker
    /// bundle, for `context` in `frame` on the page's main session, unless
    /// that frame navigated/detached or `context` was replaced since
    /// `generation`.
    pub(crate) fn keep_main_page_function_walker(
        &self,
        frame: &str,
        context: i64,
        walker: Arc<str>,
        generation: WorldGeneration,
    ) -> bool {
        self.state.lock().keep_page_function_walker(
            &self.main_session,
            frame,
            context,
            walker,
            generation,
        )
    }

    /// Forgets the page-functions world `context` and its walker handle in
    /// `frame` on the page's main session (e.g. after Chromium dropped it),
    /// unless another call has kept a newer context since.
    pub(crate) fn forget_main_page_function(&self, frame: &str, context: i64) {
        self.forget_page_function(&self.main_session, frame, context);
    }

    /// The page-functions isolated world context and installed walker handle
    /// in `frame` on `session`, when kept, paired with that frame's current
    /// generation token.
    pub(crate) fn page_function(
        &self,
        session: &str,
        frame: &str,
    ) -> (Option<i64>, Option<Arc<str>>, WorldGeneration) {
        self.state.lock().page_function(session, frame)
    }

    /// Keeps `context` as the page-functions isolated world in `frame` on
    /// `session`, unless that frame navigated or detached (or its session
    /// detached) since `generation` was read.
    pub(crate) fn keep_page_function_world(
        &self,
        session: &str,
        frame: &str,
        context: i64,
        generation: WorldGeneration,
    ) -> bool {
        self.state
            .lock()
            .keep_page_function_world(session, frame, context, generation)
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
        self.state
            .lock()
            .keep_page_function_walker(session, frame, context, walker, generation)
    }

    /// Forgets the page-functions world `context` and its walker handle in
    /// `frame` on `session` (e.g. after Chromium dropped it), unless another
    /// call has kept a newer context since.
    pub(crate) fn forget_page_function(&self, session: &str, frame: &str, context: i64) {
        self.state
            .lock()
            .forget_page_function(session, frame, context);
    }

    /// Returns the guard world context for `frame` on `session`, creating it
    /// once via `create` with single-flight deduplication across concurrent
    /// callers (ADR 0140's C4, case C4-2).
    ///
    /// Returns `(context, already_created)`, where `already_created` is `true`
    /// only when this call created the world and a guard world had already been
    /// created for this frame's current document (`C2.world_creations`).
    pub(crate) async fn get_or_create_guard<F, Fut, E>(
        &self,
        session: &str,
        frame: &str,
        mut create: F,
    ) -> Result<(i64, bool), E>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<i64, E>>,
    {
        loop {
            match self.acquire_guard(session, frame) {
                GuardAcquire::Ready(context) => return Ok((context, false)),
                GuardAcquire::Wait(waiter) => {
                    if let Some(context) = waiter.wait().await {
                        return Ok((context, false));
                    }
                }
                GuardAcquire::Create(creator) => {
                    let context = create().await?;
                    let already_created = creator.finish(context);
                    return Ok((context, already_created));
                }
            }
        }
    }

    /// Acquires the guard world for `frame` on `session` with single-flight
    /// deduplication: returns [`GuardAcquire::Ready`] if cached,
    /// [`GuardAcquire::Wait`] if a peer task is already creating it, or
    /// [`GuardAcquire::Create`] for the one caller that should send
    /// `Page.createIsolatedWorld` (ADR 0140's C4, case C4-2).
    fn acquire_guard(&self, session: &str, frame: &str) -> GuardAcquire {
        let step = self.state.lock().acquire_guard(session, frame);
        match step {
            GuardAcquireStep::Ready(context) => GuardAcquire::Ready(context),
            GuardAcquireStep::Wait(waiter) => GuardAcquire::Wait(waiter),
            GuardAcquireStep::Create { generation, tx } => GuardAcquire::Create(GuardCreator {
                worlds: self.clone(),
                session: session.to_owned(),
                frame: frame.to_owned(),
                generation,
                tx: Some(tx),
            }),
        }
    }

    /// The guard's isolated world context and installed helper bundle handle
    /// in `frame` on `session`, when kept, paired with that frame's current
    /// generation token.
    pub(crate) fn guard_bundle(
        &self,
        session: &str,
        frame: &str,
    ) -> (Option<i64>, Option<Arc<str>>, WorldGeneration) {
        self.state.lock().guard_bundle(session, frame)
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
        self.state
            .lock()
            .keep_guard_bundle(session, frame, context, bundle, generation)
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
        self.state
            .lock()
            .guard_bundle_for_context(session, frame, context)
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
        self.state
            .lock()
            .keep_guard_bundle_for_context(session, frame, context, bundle, generation)
    }

    /// Forgets the guard's world `context` and its bundle handle in `frame` on
    /// `session` (e.g. after Chromium dropped it), unless another call has
    /// kept a newer context since.
    pub(crate) fn forget_guard(&self, session: &str, frame: &str, context: i64) {
        self.state.lock().forget_guard(session, frame, context);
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

    /// Records an attached out-of-process iframe target on this page unless
    /// `gone` is already cancelled.
    pub(crate) fn register_oopif(
        &self,
        session: String,
        parent: String,
        target: String,
        gone: CancellationToken,
    ) {
        self.state
            .lock()
            .register_oopif(session, parent, target, gone);
    }

    /// Snapshot of currently live out-of-process iframe targets on this page,
    /// pruning and cascading any entry whose `gone` token has been cancelled.
    pub(crate) fn oopifs(&self) -> Vec<OopifEntry> {
        let (entries, waiters) = self.state.lock().oopifs();
        for tx in waiters {
            let _ = tx.send(GuardWaitState::Retry);
        }
        entries
    }

    /// Drops all worlds kept on `session` after `Target.detachedFromTarget`.
    pub(crate) fn session_detached(&self, session: &str) {
        let waiters = self.state.lock().detach_session(session);
        for tx in waiters {
            let _ = tx.send(GuardWaitState::Retry);
        }
    }

    fn drop_frame(&self, session: &str, frame: &str) {
        let waiter = self.state.lock().drop_frame(session, frame);
        if let Some(tx) = waiter {
            let _ = tx.send(GuardWaitState::Retry);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::{Notify, oneshot};

    use super::{OopifEntry, PageWorlds};

    async fn cached_guard(worlds: &PageWorlds, session: &str, frame: &str) -> Option<i64> {
        worlds
            .get_or_create_guard(session, frame, || async { Err(()) })
            .await
            .ok()
            .map(|(context, _)| context)
    }

    /// Concurrent callers acquiring the guard world for the same `(session,
    /// frame)` coalesce so only one creates it.
    #[test]
    fn get_or_create_guard_coalesces_concurrent_creators() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let worlds = PageWorlds::for_page("page");
            let started = Arc::new(Notify::new());
            let (release_tx, release_rx) = oneshot::channel::<i64>();
            let mut release_rx = Some(release_rx);
            let started_c = Arc::clone(&started);
            let first = {
                let worlds = worlds.clone();
                async move {
                    worlds
                        .get_or_create_guard("page", "main", || {
                            let started = Arc::clone(&started_c);
                            let rx = release_rx.take().expect("creator called once");
                            async move {
                                started.notify_one();
                                Ok::<_, ()>(rx.await.expect("released"))
                            }
                        })
                        .await
                }
            };
            let second_invoked = Arc::new(crate::sync::Mutex::new(false));
            let second_invoked_c = Arc::clone(&second_invoked);
            let second = {
                let worlds = worlds.clone();
                async move {
                    started.notified().await;
                    worlds
                        .get_or_create_guard("page", "main", || {
                            let invoked = Arc::clone(&second_invoked_c);
                            async move {
                                *invoked.lock() = true;
                                Ok::<i64, ()>(999)
                            }
                        })
                        .await
                }
            };
            let driver = async move {
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                let _ = release_tx.send(77);
            };
            let (r1, r2, ()) = tokio::join!(first, second, driver);
            assert_eq!(r1, Ok((77, false)));
            assert_eq!(r2, Ok((77, false)));
            assert!(
                !*second_invoked.lock(),
                "coalesced peer must not invoke create"
            );
            assert_eq!(cached_guard(&worlds, "page", "main").await, Some(77));
        });
    }

    /// A failing creator wakes waiting peers to retry, and a navigation while
    /// a creator is in flight wakes waiters and rejects the stale creator.
    #[test]
    fn get_or_create_guard_wakes_waiters_on_failure_or_navigation() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let worlds = PageWorlds::for_page("page");

            let fail_started = Arc::new(Notify::new());
            let (fail_tx, fail_rx) = oneshot::channel::<()>();
            let mut fail_rx = Some(fail_rx);
            let fail_started_c = Arc::clone(&fail_started);
            let failing = {
                let worlds = worlds.clone();
                async move {
                    worlds
                        .get_or_create_guard("page", "main", || {
                            let started = Arc::clone(&fail_started_c);
                            let rx = fail_rx.take().expect("failing creator called once");
                            async move {
                                started.notify_one();
                                let _ = rx.await;
                                Err::<i64, _>("cdp_failed")
                            }
                        })
                        .await
                }
            };
            let retrying = {
                let worlds = worlds.clone();
                async move {
                    fail_started.notified().await;
                    worlds
                        .get_or_create_guard("page", "main", || async { Ok::<_, ()>(78) })
                        .await
                }
            };
            let fail_driver = async move {
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                let _ = fail_tx.send(());
            };
            let (rf, rr, ()) = tokio::join!(failing, retrying, fail_driver);
            assert_eq!(rf, Err("cdp_failed"));
            assert_eq!(rr, Ok((78, false)));
            assert_eq!(cached_guard(&worlds, "page", "main").await, Some(78));

            // Navigation while a creator is in flight wakes a waiter immediately
            // and rejects the stale creator's completion.
            worlds.frame_navigated("page", "main");
            let stale_started = Arc::new(Notify::new());
            let (stale_tx, stale_rx) = oneshot::channel::<i64>();
            let mut stale_rx = Some(stale_rx);
            let stale_started_c = Arc::clone(&stale_started);
            let stale = {
                let worlds = worlds.clone();
                async move {
                    worlds
                        .get_or_create_guard("page", "main", || {
                            let started = Arc::clone(&stale_started_c);
                            let rx = stale_rx.take().expect("stale creator called once");
                            async move {
                                started.notify_one();
                                Ok::<_, ()>(rx.await.expect("stale released"))
                            }
                        })
                        .await
                }
            };
            let peer = {
                let worlds = worlds.clone();
                async move {
                    stale_started.notified().await;
                    worlds
                        .get_or_create_guard("page", "main", || async { Ok::<_, ()>(99) })
                        .await
                }
            };
            let nav_driver = {
                let worlds = worlds.clone();
                async move {
                    tokio::task::yield_now().await;
                    tokio::task::yield_now().await;
                    worlds.frame_navigated("page", "main");
                    tokio::task::yield_now().await;
                    tokio::task::yield_now().await;
                    let _ = stale_tx.send(88);
                }
            };
            let (rs, rp, ()) = tokio::join!(stale, peer, nav_driver);
            assert_eq!(rs, Ok((88, false)));
            assert_eq!(rp, Ok((99, false)));
            assert_eq!(cached_guard(&worlds, "page", "main").await, Some(99));
        });
    }

    /// Unrelated subframe navigations/detaches and other-session detaches
    /// must not discard an in-flight world creation on another frame.
    #[test]
    fn unrelated_frame_or_session_events_do_not_drop_in_flight_keep_guard() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let worlds = PageWorlds::for_page("page");
            assert_eq!(cached_guard(&worlds, "page", "main").await, None);

            let (tx, rx) = oneshot::channel::<i64>();
            let mut rx = Some(rx);
            let create = worlds.get_or_create_guard("page", "main", || {
                let rx = rx.take().expect("creator called once");
                async move { Ok::<_, ()>(rx.await.expect("released")) }
            });
            let (created, ()) = tokio::join!(create, async {
                tokio::task::yield_now().await;
                // Unrelated subframe navigates and detaches, and an unrelated OOPIF
                // session detaches, all while `main`'s world creation is in flight.
                worlds.frame_navigated("page", "ad-frame");
                worlds.frame_detached("page", "ad-frame");
                worlds.session_detached("oopif-1");
                let _ = tx.send(11);
            });
            // `main`'s in-flight creation still caches cleanly as its first world.
            assert_eq!(created, Ok((11, false)));
            assert_eq!(cached_guard(&worlds, "page", "main").await, Some(11));

            // Forgetting and recreating in the same document reports `already_created = true`.
            worlds.forget_guard("page", "main", 11);
            let recreated = worlds
                .get_or_create_guard("page", "main", || async { Ok::<_, ()>(12) })
                .await;
            assert_eq!(recreated, Ok((12, true)));
            assert_eq!(cached_guard(&worlds, "page", "main").await, Some(12));
        });
    }

    /// Navigation or detach of the same frame, or detach of its session,
    /// rejects a stale in-flight guard creation even after a newer read starts.
    #[test]
    fn same_frame_or_session_invalidation_rejects_stale_in_flight_keep_guard() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let worlds = PageWorlds::for_page("page");

            // Same-frame navigation while in flight, with a newer creation completing first.
            let (old_tx, old_rx) = oneshot::channel::<i64>();
            let mut old_rx = Some(old_rx);
            let stale_nav = worlds.get_or_create_guard("page", "main", || {
                let rx = old_rx.take().expect("old creator called once");
                async move { Ok::<_, ()>(rx.await.expect("released")) }
            });
            let (old_res, ()) = tokio::join!(stale_nav, async {
                tokio::task::yield_now().await;
                worlds.frame_navigated("page", "main");
                let newer = worlds
                    .get_or_create_guard("page", "main", || async { Ok::<_, ()>(2) })
                    .await;
                assert_eq!(newer, Ok((2, false)));
                let _ = old_tx.send(1);
            });
            assert_eq!(old_res, Ok((1, false)));
            assert_eq!(cached_guard(&worlds, "page", "main").await, Some(2));

            // Same-frame detach while in flight.
            let (sub_tx, sub_rx) = oneshot::channel::<i64>();
            let mut sub_rx = Some(sub_rx);
            let stale_detach = worlds.get_or_create_guard("page", "sub", || {
                let rx = sub_rx.take().expect("sub creator called once");
                async move { Ok::<_, ()>(rx.await.expect("released")) }
            });
            let (sub_res, ()) = tokio::join!(stale_detach, async {
                tokio::task::yield_now().await;
                worlds.frame_detached("page", "sub");
                let _ = sub_tx.send(3);
            });
            assert_eq!(sub_res, Ok((3, false)));
            assert_eq!(cached_guard(&worlds, "page", "sub").await, None);

            // Same-session detach while in flight.
            let (oopif_tx, oopif_rx) = oneshot::channel::<i64>();
            let mut oopif_rx = Some(oopif_rx);
            let stale_session = worlds.get_or_create_guard("oopif-2", "child", || {
                let rx = oopif_rx.take().expect("oopif creator called once");
                async move { Ok::<_, ()>(rx.await.expect("released")) }
            });
            let (oopif_res, ()) = tokio::join!(stale_session, async {
                tokio::task::yield_now().await;
                worlds.session_detached("oopif-2");
                let _ = oopif_tx.send(4);
            });
            assert_eq!(oopif_res, Ok((4, false)));
            assert_eq!(cached_guard(&worlds, "oopif-2", "child").await, None);
        });
    }

    /// The page-functions world and its walker handle live independently of
    /// the guard world, share the frame's generation, and drop together on
    /// navigation (including reused-page navigations) and detach.
    #[test]
    fn page_function_world_and_walker_stay_independent_and_drop_on_navigation() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let worlds = PageWorlds::for_page("page");

            // Guard world creation does not mark page-functions world created.
            assert_eq!(
                worlds
                    .get_or_create_guard("page", "main", || async { Ok::<_, ()>(10) })
                    .await,
                Ok((10, false))
            );

            let (pf_ctx, pf_walker, pf_gen) = worlds.main_page_function("main");
            assert_eq!(pf_ctx, None);
            assert!(pf_walker.is_none());

            assert!(!worlds.keep_main_page_function_world("main", 20, pf_gen));
            assert!(worlds.keep_main_page_function_walker(
                "main",
                20,
                Arc::from("walker-20"),
                pf_gen
            ));

            let (kept_ctx, kept_walker, _) = worlds.main_page_function("main");
            assert_eq!(kept_ctx, Some(20));
            assert_eq!(kept_walker.as_deref(), Some("walker-20"));
            // Guard world stays intact.
            assert_eq!(cached_guard(&worlds, "page", "main").await, Some(10));

            // Forgetting the page-functions context clears its walker too, without touching guard.
            worlds.forget_main_page_function("main", 20);
            assert_eq!(worlds.main_page_function("main").0, None);
            assert!(worlds.main_page_function("main").1.is_none());
            assert_eq!(cached_guard(&worlds, "page", "main").await, Some(10));

            // Recreating within the same document reports `already_created = true`.
            let (_, _, same_gen) = worlds.main_page_function("main");
            assert!(worlds.keep_main_page_function_world("main", 21, same_gen));
            // Stale walker for old context 20 is rejected.
            assert!(!worlds.keep_main_page_function_walker(
                "main",
                20,
                Arc::from("walker-20"),
                same_gen
            ));
            assert!(worlds.keep_main_page_function_walker(
                "main",
                21,
                Arc::from("walker-21"),
                same_gen
            ));

            // Navigation (e.g. a reused page loading its next document) drops both worlds
            // and resets `created_in_document` so the next document starts clean.
            worlds.frame_navigated("page", "main");
            assert_eq!(cached_guard(&worlds, "page", "main").await, None);
            let (next_ctx, next_walker, next_gen) = worlds.main_page_function("main");
            assert_eq!(next_ctx, None);
            assert!(next_walker.is_none());
            assert_ne!(next_gen, same_gen);
            // Stale in-flight keeps from old generation are rejected.
            assert!(!worlds.keep_main_page_function_world("main", 22, same_gen));
            assert!(!worlds.keep_main_page_function_walker(
                "main",
                21,
                Arc::from("walker-21"),
                same_gen
            ));
            // First creation on the new document reports `already_created = false`.
            assert!(!worlds.keep_main_page_function_world("main", 30, next_gen));
        });
    }

    /// `PageWorlds::for_page` and `PageWorlds::for_session` share the same
    /// backing state while routing main-session helpers to their respective
    /// bound sessions.
    #[test]
    fn for_page_and_for_session_share_registry_with_distinct_main_sessions() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let page = PageWorlds::for_page("page-1");
            let child = page.for_session("oopif-1");

            // Guard worlds on the same frame name stay isolated by bound session.
            assert_eq!(
                page.get_or_create_main_guard("main", || async { Ok::<_, ()>(10) })
                    .await,
                Ok((10, false))
            );
            assert_eq!(
                child
                    .get_or_create_main_guard("main", || async { Ok::<_, ()>(20) })
                    .await,
                Ok((20, false))
            );

            let (page_ctx, page_bundle, page_gen) = page.main_guard_bundle("main");
            assert_eq!(page_ctx, Some(10));
            assert!(page_bundle.is_none());
            assert!(!page.keep_main_guard_bundle("main", 10, Arc::from("page-bundle"), page_gen));

            let (child_ctx, child_bundle, child_gen) = child.main_guard_bundle("main");
            assert_eq!(child_ctx, Some(20));
            assert!(child_bundle.is_none());
            assert!(!child.keep_main_guard_bundle(
                "main",
                20,
                Arc::from("child-bundle"),
                child_gen
            ));

            // Both views observe the shared registry under explicit session keys.
            assert_eq!(
                page.guard_bundle("oopif-1", "main").1.as_deref(),
                Some("child-bundle")
            );
            assert_eq!(
                child.guard_bundle("page-1", "main").1.as_deref(),
                Some("page-bundle")
            );

            // Main-session page-function helpers also stay scoped per view.
            let (_, _, page_pf_gen) = page.main_page_function("main");
            let (_, _, child_pf_gen) = child.main_page_function("main");
            assert!(!page.keep_main_page_function_world("main", 100, page_pf_gen));
            assert!(page.keep_main_page_function_walker(
                "main",
                100,
                Arc::from("page-walker"),
                page_pf_gen
            ));
            assert!(!child.keep_main_page_function_world("main", 200, child_pf_gen));
            assert!(child.keep_main_page_function_walker(
                "main",
                200,
                Arc::from("child-walker"),
                child_pf_gen
            ));

            page.forget_main_guard("main", 10);
            assert_eq!(page.main_guard_bundle("main").0, None);
            assert_eq!(child.main_guard_bundle("main").0, Some(20));

            child.forget_main_page_function("main", 200);
            assert_eq!(child.main_page_function("main").0, None);
            assert_eq!(page.main_page_function("main").0, Some(100));

            // Detaching the child session through the parent view drops the child's worlds.
            page.session_detached("oopif-1");
            assert_eq!(child.main_guard_bundle("main").0, None);
            assert_eq!(page.main_page_function("main").0, Some(100));
        });
    }

    /// Guard bundle and explicit-context helpers enforce generation/context
    /// matching and track `bundle_installed_in_document` across document life.
    #[test]
    fn guard_bundle_and_explicit_context_invariants() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let worlds = PageWorlds::for_page("page-1");
            assert_eq!(
                worlds
                    .get_or_create_main_guard("main", || async { Ok::<_, ()>(10) })
                    .await,
                Ok((10, false))
            );
            let (ctx, bundle, gen1) = worlds.main_guard_bundle("main");
            assert_eq!(ctx, Some(10));
            assert!(bundle.is_none());

            // Mismatched context is rejected without storing a bundle.
            assert!(!worlds.keep_main_guard_bundle("main", 99, Arc::from("wrong"), gen1));
            assert!(worlds.main_guard_bundle("main").1.is_none());

            // Matching context stores bundle; second install reports already_installed.
            assert!(!worlds.keep_main_guard_bundle("main", 10, Arc::from("b1"), gen1));
            assert_eq!(worlds.main_guard_bundle("main").1.as_deref(), Some("b1"));
            assert!(worlds.keep_main_guard_bundle("main", 10, Arc::from("b2"), gen1));
            assert_eq!(worlds.main_guard_bundle("main").1.as_deref(), Some("b2"));

            // Explicit-context lookup returns bundle only for the matching context.
            assert_eq!(
                worlds
                    .guard_bundle_for_context("page-1", "main", 10)
                    .0
                    .as_deref(),
                Some("b2")
            );
            assert!(
                worlds
                    .guard_bundle_for_context("page-1", "main", 11)
                    .0
                    .is_none()
            );

            // Explicit-context keep registers a fresh context on a clean frame.
            let (existing, child_gen) = worlds.guard_bundle_for_context("oopif-1", "sub", 55);
            assert!(existing.is_none());
            assert!(!worlds.keep_guard_bundle_for_context(
                "oopif-1",
                "sub",
                55,
                Arc::from("sub-bundle"),
                child_gen
            ));
            assert_eq!(
                worlds
                    .guard_bundle_for_context("oopif-1", "sub", 55)
                    .0
                    .as_deref(),
                Some("sub-bundle")
            );
            assert_eq!(cached_guard(&worlds, "oopif-1", "sub").await, Some(55));

            // Stale generation after navigation is rejected, and new document starts clean.
            worlds.frame_navigated("oopif-1", "sub");
            assert!(!worlds.keep_guard_bundle_for_context(
                "oopif-1",
                "sub",
                55,
                Arc::from("stale"),
                child_gen
            ));
            let (after_nav, next_gen) = worlds.guard_bundle_for_context("oopif-1", "sub", 55);
            assert!(after_nav.is_none());
            assert_ne!(next_gen, child_gen);
            assert!(!worlds.keep_guard_bundle_for_context(
                "oopif-1",
                "sub",
                56,
                Arc::from("fresh"),
                next_gen
            ));
        });
    }

    /// Dropping one frame preserves sibling frames in the same session,
    /// dropping all frames resets them cleanly, and detaching an OOPIF session
    /// removes its OOPIF entry and worlds while leaving other OOPIFs intact.
    #[test]
    fn frame_detach_preserves_siblings_and_session_detach_drops_oopifs() {
        let worlds = PageWorlds::for_page("page-1");
        worlds.register_oopif(
            "oopif-1".to_owned(),
            "page-1".to_owned(),
            "target-1".to_owned(),
            tokio_util::sync::CancellationToken::new(),
        );
        worlds.register_oopif(
            "oopif-2".to_owned(),
            "page-1".to_owned(),
            "target-2".to_owned(),
            tokio_util::sync::CancellationToken::new(),
        );
        assert_eq!(
            worlds.oopifs(),
            vec![
                OopifEntry {
                    session: "oopif-1".to_owned(),
                    parent: "page-1".to_owned(),
                    target: "target-1".to_owned(),
                },
                OopifEntry {
                    session: "oopif-2".to_owned(),
                    parent: "page-1".to_owned(),
                    target: "target-2".to_owned(),
                },
            ]
        );

        let (_, _, gen_a) = worlds.main_page_function("frame-a");
        let (_, _, gen_b) = worlds.main_page_function("frame-b");
        assert!(!worlds.keep_main_page_function_world("frame-a", 1, gen_a));
        assert!(!worlds.keep_main_page_function_world("frame-b", 2, gen_b));

        // Dropping one frame clears it while preserving its sibling in the same session.
        worlds.frame_detached("page-1", "frame-a");
        let (ctx_a, _, next_gen_a) = worlds.main_page_function("frame-a");
        assert_eq!(ctx_a, None);
        assert_ne!(next_gen_a, gen_a);
        assert_eq!(worlds.main_page_function("frame-b").0, Some(2));

        // Dropping the remaining frame clears it and resets its document state.
        worlds.frame_detached("page-1", "frame-b");
        let (ctx_b, _, next_gen_b) = worlds.main_page_function("frame-b");
        assert_eq!(ctx_b, None);
        assert_ne!(next_gen_b, gen_b);
        assert!(!worlds.keep_main_page_function_world("frame-b", 3, next_gen_b));

        // Detaching an OOPIF session removes its OOPIF entry and worlds while
        // leaving other OOPIFs untouched.
        let (_, _, oopif_gen) = worlds.guard_bundle("oopif-1", "child");
        assert!(!worlds.keep_guard_bundle_for_context(
            "oopif-1",
            "child",
            7,
            Arc::from("oopif-bundle"),
            oopif_gen
        ));
        assert_eq!(worlds.guard_bundle("oopif-1", "child").0, Some(7));

        worlds.session_detached("oopif-1");
        let (oopif_ctx, oopif_bundle, next_oopif_gen) = worlds.guard_bundle("oopif-1", "child");
        assert_eq!(oopif_ctx, None);
        assert!(oopif_bundle.is_none());
        assert_ne!(next_oopif_gen, oopif_gen);
        assert_eq!(
            worlds.oopifs(),
            vec![OopifEntry {
                session: "oopif-2".to_owned(),
                parent: "page-1".to_owned(),
                target: "target-2".to_owned(),
            }]
        );
    }

    /// Detaching a parent OOPIF cascades removal of nested child and
    /// grandchild OOPIFs plus their cached worlds and in-flight guard waiters,
    /// `register_oopif` ignores already-cancelled tokens, and `oopifs()`
    /// prunes + cascades entries whose `gone` token cancelled (ADR 0033; #4400).
    #[test]
    fn parent_oopif_detach_cascades_descendants_and_prunes_cancelled_tokens() {
        use tokio_util::sync::CancellationToken;

        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let worlds = PageWorlds::for_page("page-1");
            let parent_tok = CancellationToken::new();
            let child_tok = parent_tok.child_token();
            let grandchild_tok = child_tok.child_token();
            let sibling_tok = CancellationToken::new();

            worlds.register_oopif(
                "oopif-parent".to_owned(),
                "page-1".to_owned(),
                "t-parent".to_owned(),
                parent_tok.clone(),
            );
            worlds.register_oopif(
                "oopif-child".to_owned(),
                "oopif-parent".to_owned(),
                "t-child".to_owned(),
                child_tok,
            );
            worlds.register_oopif(
                "oopif-grandchild".to_owned(),
                "oopif-child".to_owned(),
                "t-grandchild".to_owned(),
                grandchild_tok,
            );
            worlds.register_oopif(
                "oopif-sibling".to_owned(),
                "page-1".to_owned(),
                "t-sibling".to_owned(),
                sibling_tok,
            );

            // Already-cancelled `gone` token is rejected at registration time.
            let already_cancelled = CancellationToken::new();
            already_cancelled.cancel();
            worlds.register_oopif(
                "oopif-dead".to_owned(),
                "page-1".to_owned(),
                "t-dead".to_owned(),
                already_cancelled,
            );
            assert!(
                worlds.oopifs().iter().all(|e| e.session != "oopif-dead"),
                "cancelled token must not register in PageWorlds::oopifs"
            );

            // Populate cached worlds on child & grandchild, plus an in-flight waiter on grandchild.
            let (_, _, child_gen) = worlds.guard_bundle("oopif-child", "f-child");
            assert!(!worlds.keep_guard_bundle_for_context(
                "oopif-child",
                "f-child",
                11,
                Arc::from("child-b"),
                child_gen,
            ));
            let (started_tx, started_rx) = tokio::sync::watch::channel(false);
            let (release_tx, release_rx) = oneshot::channel::<i64>();
            let mut release_rx = Some(release_rx);
            let creator = {
                let worlds = worlds.clone();
                async move {
                    let _ = worlds
                        .get_or_create_guard("oopif-grandchild", "f-grand", || {
                            let rx = release_rx.take().expect("once");
                            let _ = started_tx.send(true);
                            async move { rx.await.map_err(|_| ()) }
                        })
                        .await;
                }
            };
            let waiter = {
                let worlds = worlds.clone();
                let mut started_rx = started_rx.clone();
                async move {
                    let _ = started_rx.wait_for(|started| *started).await;
                    worlds
                        .get_or_create_guard("oopif-grandchild", "f-grand", || async {
                            Ok::<i64, ()>(42)
                        })
                        .await
                }
            };
            let driver = {
                let worlds = worlds.clone();
                let mut started_rx = started_rx;
                async move {
                    let _ = started_rx.wait_for(|started| *started).await;
                    tokio::task::yield_now().await;
                    tokio::task::yield_now().await;
                    // Detaching `oopif-parent` must cascade removal of child & grandchild OOPIFs,
                    // drop their cached worlds, wake the grandchild's waiter, and leave sibling intact.
                    worlds.session_detached("oopif-parent");
                    let _ = release_tx.send(99);
                }
            };
            let ((), waiter_res, ()) = tokio::join!(creator, waiter, driver);
            assert_eq!(
                worlds.oopifs(),
                vec![OopifEntry {
                    session: "oopif-sibling".to_owned(),
                    parent: "page-1".to_owned(),
                    target: "t-sibling".to_owned(),
                }]
            );
            assert_eq!(worlds.guard_bundle("oopif-child", "f-child").0, None);
            assert_eq!(
                waiter_res,
                Ok((42, false)),
                "cascaded detach must wake grandchild GuardWaiter"
            );

            // `oopifs()` must also lazily prune + cascade any entry whose `gone` token
            // was cancelled without an explicit `session_detached` call.
            let lazy_parent_tok = CancellationToken::new();
            let lazy_child_tok = CancellationToken::new();
            worlds.register_oopif(
                "oopif-lazy-parent".to_owned(),
                "page-1".to_owned(),
                "t-lazy-parent".to_owned(),
                lazy_parent_tok.clone(),
            );
            worlds.register_oopif(
                "oopif-lazy-child".to_owned(),
                "oopif-lazy-parent".to_owned(),
                "t-lazy-child".to_owned(),
                lazy_child_tok,
            );
            let (_, _, lazy_gen) = worlds.guard_bundle("oopif-lazy-child", "f-lazy");
            assert!(!worlds.keep_guard_bundle_for_context(
                "oopif-lazy-child",
                "f-lazy",
                22,
                Arc::from("lazy-b"),
                lazy_gen,
            ));

            lazy_parent_tok.cancel();
            assert_eq!(
                worlds.oopifs(),
                vec![OopifEntry {
                    session: "oopif-sibling".to_owned(),
                    parent: "page-1".to_owned(),
                    target: "t-sibling".to_owned(),
                }]
            );
            assert_eq!(worlds.guard_bundle("oopif-lazy-child", "f-lazy").0, None);
        });
    }
}
