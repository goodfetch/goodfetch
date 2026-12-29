//! The engine's unified synchronous membership table of live Runs, their open
//! Sessions and pages, crashed/ended pages that retain their terminal error
//! until their Run stops, panicked Sessions, and borrowed-browser claims
//! (ADR 0146; spec #5114), alongside each Session's [`HeldPages`] table.
//!
//! One synchronous `StateOwner`-guarded lock protects all engine-wide
//! membership state so transitions such as open-to-crashed and Run teardown
//! are atomic in a single critical section and propagate interrupted locks
//! per ADR 0148. Neither this lock nor any Session's [`HeldPages`] lock is
//! ever taken under the other, nor held across an `.await`. Live view
//! [`WatchedTabs`] notifications and handle drops (`Arc<Session>`, `OpenPage`,
//! `RunSessions`, governor `Permit`, `InBrowser`) always run strictly outside
//! all locks.
//!
//! Size: one concern — the single synchronous membership lock (`Index` /
//! `Entries`) and per-Session `HeldPages` table that enforce atomic
//! Run/Session/Page lifecycle, pool retirement, and lock-free teardown
//! ordering under ADR 0146 and ADR 0148.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::{RUN_NOT_FOUND, RunDetails, RunId};
use tokio::sync::OnceCell;

use super::{
    BorrowedTarget, OpenPage, PageLife, RunSessions, Session, borrowed_browser_key, session_closed,
    session_id,
};
use crate::cdp::live_view::WatchedTabs;
use crate::errors::page_closed;
use crate::human_input;
use crate::pool::Pool;

/// The engine's unified membership table of live Runs, open Sessions, open
/// pages, crashed/ended pages, panicked Sessions, and borrowed-browser claims.
/// Clones share it.
#[derive(Clone, Default)]
pub(super) struct Index {
    entries: Arc<crate::sync::Mutex<Entries>>,
    /// Each open Session's tabs, as the Live view watches them, changed
    /// strictly outside the membership lock.
    watched: WatchedTabs,
}

/// Outcome of [`Index::open_relayed_session`].
pub(super) enum RelayedOpen {
    /// An existing non-stopped relayed Session already maps this browser context.
    Existing(SessionId, Arc<Session>),
    /// A fresh relayed Session was registered under this browser context.
    Opened(SessionId, Arc<Session>),
}

/// Outcome of [`Index::retire_pool_session`].
pub(super) enum RetirePoolPlan {
    /// `run_id` is not reached in this engine's membership table.
    RunNotReached,
    /// `run_id` is reached; `pooled` is marked retired, any pre-reopen
    /// `pooled_states` entry was removed (`had_pending_state`), and `cell` is
    /// `Some` when an open started or completed for `pooled`.
    Reached {
        cell: Option<Arc<OnceCell<u32>>>,
        had_pending_state: bool,
    },
}

/// Outcome of [`Index::run_ended`].
pub(super) struct RunEnded {
    pub(super) runs: Option<RunSessions>,
    pub(super) had_uploads: bool,
    pub(super) ended: Vec<(SessionId, Arc<Session>)>,
}

/// What the unified engine-wide membership table holds.
#[derive(Default)]
pub(super) struct Entries {
    pub(super) runs: BTreeMap<RunId, RunSessions>,
    sessions: BTreeMap<SessionId, Arc<Session>>,
    /// Each open page, by its Session, which holds the [`OpenPage`] itself.
    pages: BTreeMap<PageId, Arc<Session>>,
    /// The crashed pages a close released, and those the Resource governor
    /// ended past their memory cap, a panic closed, or whose reader fell
    /// behind, by their Run, whose later calls raise their terminal error
    /// again until their Run stops. They outlive their Session, so they are
    /// their Run's, never their Session's (ADR 0146).
    crashed: BTreeMap<PageId, (RunId, PageLife)>,
    /// What a call on a Session a panic of one of its owner's tasks closed
    /// raises, by its ID with its Run's, until its Run ends (ADR 0148).
    panicked: BTreeMap<SessionId, (RunId, CallError)>,
    /// Borrowed browsers currently held by live Runs, keyed by canonical target
    /// identity (`running_browser` data dir or normalized `cdp_url`), with
    /// `(owning_run_id, open_session_count)` so a second Run is refused with
    /// `browser_borrowed` (ADR 0056; ticket #742).
    pub(super) borrowed_browsers: BTreeMap<String, (RunId, usize)>,
    /// Per-Run registries of staged upload files in `<run_folder>/uploads/`
    /// (ADRs 0056 and 0085), shared across every `run.upload_file`,
    /// `locator.set_input_files`, and `file_chooser.set_files` call of a Run.
    uploads: BTreeMap<RunId, crate::uploads::RunUploads>,
    /// Pool Session IDs retired before their Run was reached in this engine,
    /// drained into `RunSessions::pooled_retired` (and pruned from
    /// `RunSessions::pooled_states`) if `reach_run` completes later (#1615).
    pre_reach_retired: BTreeMap<RunId, BTreeSet<SessionId>>,
}

impl Entries {
    /// The live Run's Sessions table; `run_not_found` once it stopped since.
    fn reached(&mut self, identity: &RunIdentity) -> Result<&mut RunSessions, CallError> {
        self.runs.get_mut(identity.id()).ok_or_else(|| {
            CallError::new(
                &RUN_NOT_FOUND,
                format!("The Run `{}` stopped while the call ran.", identity.id()),
                &RunDetails {
                    run_id: identity.id().clone(),
                    path: None,
                },
            )
        })
    }

    fn claim_borrowed_browser(
        &mut self,
        run_id: &RunId,
        target: &BorrowedTarget,
    ) -> Result<Option<String>, CallError> {
        let Some(key) = borrowed_browser_key(target) else {
            return Ok(None);
        };
        self.claim_borrowed_key(run_id, key, target.source_kind)
            .map(Some)
    }

    fn claim_borrowed_key(
        &mut self,
        run_id: &RunId,
        key: String,
        source_kind: &str,
    ) -> Result<String, CallError> {
        if let Some((owner, count)) = self.borrowed_browsers.get_mut(&key) {
            if owner != run_id {
                return Err(CallError::new(
                    &goodfetch_protocol::page::session::BROWSER_BORROWED,
                    format!(
                        "Browser `{key}` is already borrowed by Run `{owner}`; finish that Run or import cookies via `installed_browser` or `state_file`."
                    ),
                    &goodfetch_protocol::page::session::BrowserBorrowedDetails {
                        target: key,
                        source: source_kind.to_owned(),
                        fix: "finish the Run borrowing this browser, or import cookies via `installed_browser` or `state_file`"
                            .to_owned(),
                    },
                ));
            }
            *count += 1;
            return Ok(key);
        }
        self.borrowed_browsers
            .insert(key.clone(), (run_id.clone(), 1));
        Ok(key)
    }

    fn release_borrowed_browser(&mut self, run_id: &RunId, key: &str) {
        let remove = if let Some((owner, count)) = self.borrowed_browsers.get_mut(key) {
            if owner == run_id {
                *count = count.saturating_sub(1);
                *count == 0
            } else {
                false
            }
        } else {
            false
        };
        if remove {
            self.borrowed_browsers.remove(key);
        }
    }

    /// Removes `session` (when pointer-equal to `open`) and all page entries
    /// pointing to `open`, returning removed `Arc<Session>` handles so the
    /// caller drops them strictly outside the lock.
    fn remove_session_entries(
        &mut self,
        session: &SessionId,
        open: &Session,
    ) -> (Option<Arc<Session>>, Vec<Arc<Session>>) {
        let page_keys: Vec<PageId> = self
            .pages
            .iter()
            .filter(|(_, held)| std::ptr::eq(Arc::as_ptr(held), open))
            .map(|(page_id, _)| page_id.clone())
            .collect();
        let mut removed_holders = Vec::with_capacity(page_keys.len());
        for key in page_keys {
            if let Some(held) = self.pages.remove(&key) {
                removed_holders.push(held);
            }
        }
        let removed_session = if self
            .sessions
            .get(session)
            .is_some_and(|named| std::ptr::eq(Arc::as_ptr(named), open))
        {
            self.sessions.remove(session)
        } else {
            None
        };
        (removed_session, removed_holders)
    }
}

impl Index {
    /// An empty membership table whose lock notifies `owner` on panic
    /// (ADR 0148).
    pub(super) fn owned(owner: goodfetch_engine::sync::StateOwner) -> Self {
        Self {
            entries: Arc::new(crate::sync::Mutex::owned(Entries::default(), owner)),
            watched: WatchedTabs::default(),
        }
    }

    /// The entries, for one short synchronous operation.
    pub(super) fn entries(&self) -> crate::sync::MutexGuard<'_, Entries> {
        self.entries.lock()
    }

    /// Its open Sessions' tabs, as the Live view watches them.
    pub(super) fn watched(&self) -> WatchedTabs {
        self.watched.clone()
    }

    // ── Run & Session table queries ─────────────────────────────────────────

    /// Whether `run_id` has already been reached in this membership table.
    pub(super) fn has_run(&self, run_id: &RunId) -> bool {
        self.entries().runs.contains_key(run_id)
    }

    /// Whether `position` of `run_id` is recorded as a closed Session.
    pub(super) fn is_session_closed(&self, run_id: &RunId, position: u32) -> bool {
        self.entries()
            .runs
            .get(run_id)
            .is_some_and(|runs| runs.closed.contains(&position))
    }

    /// Whether the default Session cell for `identity` says `position` closed.
    pub(super) fn check_session_closed(
        &self,
        identity: &RunIdentity,
        position: u32,
    ) -> Result<bool, CallError> {
        Ok(self.entries().reached(identity)?.closed.contains(&position))
    }

    /// The default-Session initialization cell of `identity`'s Run.
    pub(super) fn default_session_cell(
        &self,
        identity: &RunIdentity,
    ) -> Result<Arc<OnceCell<u32>>, CallError> {
        Ok(Arc::clone(&self.entries().reached(identity)?.default))
    }

    /// Whether the pooled Session `pooled` in `run_id` has initialized its
    /// browser context.
    pub(super) fn is_pool_session_open(&self, run_id: &RunId, pooled: &SessionId) -> bool {
        self.entries()
            .runs
            .get(run_id)
            .and_then(|run| run.pooled.get(pooled))
            .is_some_and(|cell| cell.initialized())
    }

    /// The initialization cell for the pooled Session `pooled` in `identity`,
    /// refusing with `closed` if `pooled` was already retired (#1615).
    pub(super) fn pool_session_cell(
        &self,
        identity: &RunIdentity,
        pooled: &SessionId,
    ) -> Result<Arc<OnceCell<u32>>, CallError> {
        let mut entries = self.entries();
        let runs = entries.reached(identity)?;
        if runs.pooled_retired.contains(pooled) {
            return Err(session_closed(pooled));
        }
        Ok(Arc::clone(runs.pooled.entry(pooled.clone()).or_default()))
    }

    /// Marks `pooled` retired in `run_id`, removes any waiting pre-reopen
    /// `pooled_states` entry, and returns any existing initialization cell so
    /// [`Sessions::retire`] can serialize with an in-flight `get_or_try_init`
    /// (#1615).
    pub(super) fn retire_pool_session(&self, run_id: &RunId, pooled: &SessionId) -> RetirePoolPlan {
        let mut entries = self.entries();
        let Some(runs) = entries.runs.get_mut(run_id) else {
            entries
                .pre_reach_retired
                .entry(run_id.clone())
                .or_default()
                .insert(pooled.clone());
            return RetirePoolPlan::RunNotReached;
        };
        runs.pooled_retired.insert(pooled.clone());
        let had_pending_state = runs.pooled_states.remove(pooled).is_some();
        let cell = runs.pooled.get(pooled).cloned();
        RetirePoolPlan::Reached {
            cell,
            had_pending_state,
        }
    }

    /// Clears a retirement mark if `SessionLife` refused `Retire` (e.g. on a
    /// Borrowed or Profile-directory exempt pool Session).
    pub(super) fn unretire_pool_session(&self, run_id: &RunId, pooled: &SessionId) {
        if let Some(runs) = self.entries().runs.get_mut(run_id) {
            runs.pooled_retired.remove(pooled);
        }
    }

    /// Returns whether `pooled` in `run_id` has been marked retired.
    pub(super) fn is_pool_retired(&self, run_id: &RunId, pooled: &SessionId) -> bool {
        self.entries()
            .runs
            .get(run_id)
            .is_some_and(|runs| runs.pooled_retired.contains(pooled))
    }

    /// The position registered for `pooled` in `run_id` once its `Session` was
    /// inserted into the membership table (fallback if an in-flight open was
    /// cancelled after registration before populating `OnceCell`).
    pub(super) fn pool_session_registered_position(
        &self,
        run_id: &RunId,
        pooled: &SessionId,
    ) -> Option<u32> {
        self.entries()
            .runs
            .get(run_id)
            .and_then(|runs| runs.pooled_positions.get(pooled).copied())
    }

    /// Returns the sealed state loaded from `pool_session_state` waiting to
    /// restore `pooled` in `run_id` on crawl resume, if any (ADR 0056; #1615).
    pub(super) fn peek_pool_session_state(
        &self,
        run_id: &RunId,
        pooled: &SessionId,
    ) -> Option<goodfetch_engine::run_key::Sealed> {
        self.entries()
            .runs
            .get(run_id)
            .and_then(|runs| runs.pooled_states.get(pooled).cloned())
    }

    /// Removes the sealed state waiting to restore `pooled` in `run_id` once
    /// its browser context has opened.
    pub(super) fn take_pool_session_state(&self, run_id: &RunId, pooled: &SessionId) {
        if let Some(runs) = self.entries().runs.get_mut(run_id) {
            runs.pooled_states.remove(pooled);
        }
    }

    /// Allocates the next Session position of `identity`'s Run and returns it
    /// with the Run's pool and human-input cell.
    pub(super) fn take_position(
        &self,
        identity: &RunIdentity,
    ) -> Result<(u32, Pool, Arc<OnceCell<human_input::Plan>>), CallError> {
        let mut entries = self.entries();
        let runs = entries.reached(identity)?;
        runs.last += 1;
        Ok((runs.last, runs.pool.clone(), Arc::clone(&runs.human_input)))
    }

    /// Looks up an existing open relayed Session for `browser_context_id` in
    /// `run_id` in one membership lock.
    pub(super) fn borrowed_context_session(
        &self,
        run_id: &RunId,
        browser_context_id: &str,
    ) -> Option<(SessionId, Arc<Session>)> {
        let entries = self.entries();
        let position = entries
            .runs
            .get(run_id)
            .and_then(|runs| runs.borrowed_contexts.get(browser_context_id).copied())?;
        let id = session_id(run_id, position);
        let open = entries.sessions.get(&id).cloned()?;
        Some((id, open))
    }

    /// Claims `key` for `run_id` in the engine-wide borrowed-browser table.
    pub(super) fn claim_borrowed_key(
        &self,
        run_id: &RunId,
        key: String,
        source_kind: &str,
    ) -> Result<String, CallError> {
        self.entries().claim_borrowed_key(run_id, key, source_kind)
    }

    /// Releases `key` held by `run_id` from the engine-wide borrowed-browser
    /// table.
    pub(super) fn release_borrowed_browser(&self, run_id: &RunId, key: &str) {
        self.entries().release_borrowed_browser(run_id, key);
    }

    /// Returns the existing [`RunUploads`](crate::uploads::RunUploads) registry
    /// for `run_id`, if already initialized.
    pub(super) fn run_uploads(&self, run_id: &RunId) -> Option<crate::uploads::RunUploads> {
        self.entries().uploads.get(run_id).cloned()
    }

    /// Returns the existing [`RunUploads`](crate::uploads::RunUploads) registry
    /// for `run_id` or inserts `fresh`, returning `(uploads, created)`. Any
    /// unused `fresh` handle is dropped strictly outside the membership lock.
    pub(super) fn get_or_insert_run_uploads(
        &self,
        run_id: RunId,
        fresh: crate::uploads::RunUploads,
    ) -> (crate::uploads::RunUploads, bool) {
        let result = {
            let mut entries = self.entries();
            if let Some(existing) = entries.uploads.get(&run_id) {
                (existing.clone(), false, Some(fresh))
            } else {
                entries.uploads.insert(run_id, fresh.clone());
                (fresh, true, None)
            }
        };
        drop(result.2);
        (result.0, result.1)
    }

    /// Removes `run_id`'s upload registry when the Run was never reached by
    /// `Sessions::reach` (or its `leave_with` already ran), dropping the
    /// removed handle strictly outside the membership lock. Returns `false`
    /// while `run_id` is still in `entries.runs` so `leave_with` owns removal
    /// after stopping the Run's browser pool.
    pub(super) fn remove_run_uploads_if_unreached(&self, run_id: &RunId) -> bool {
        let removed = {
            let mut entries = self.entries();
            if entries.runs.contains_key(run_id) {
                None
            } else {
                entries.uploads.remove(run_id)
            }
        };
        let had_uploads = removed.is_some();
        drop(removed);
        had_uploads
    }

    // ── Session registration & lifecycle ────────────────────────────────────

    /// The open Session `session`.
    pub(super) fn session(&self, session: &SessionId) -> Option<Arc<Session>> {
        self.entries().sessions.get(session).cloned()
    }

    /// Atomically verifies `identity`'s Run is still live (and, for a pooled
    /// Session, that `pool_id` has not been retired), claims `borrowed` if
    /// present, builds the [`Session`] via `build`, and indexes it under
    /// `session`. Notifies [`WatchedTabs`] strictly outside the lock.
    pub(super) fn open_session<T>(
        &self,
        identity: &RunIdentity,
        session: &SessionId,
        pool_id: Option<&SessionId>,
        borrowed: Option<&BorrowedTarget>,
        build: impl FnOnce(&RunSessions, Option<String>) -> (Arc<Session>, T),
    ) -> Result<(Arc<Session>, T), CallError> {
        let result = {
            let mut entries = self.entries();
            {
                let runs = entries.reached(identity)?;
                if let Some(pooled) = pool_id
                    && runs.pooled_retired.contains(pooled)
                {
                    return Err(session_closed(pooled));
                }
            }
            let borrowed_browser_key = match borrowed {
                Some(target) => entries.claim_borrowed_browser(identity.id(), target)?,
                None => None,
            };
            let runs = entries.reached(identity)?;
            let (open, extra) = build(runs, borrowed_browser_key);
            if let Some(pooled) = pool_id {
                runs.pooled_positions.insert(pooled.clone(), open.position);
            }
            entries.sessions.insert(session.clone(), Arc::clone(&open));
            (open, extra)
        };
        self.watched.session_opened(session);
        Ok(result)
    }

    /// Atomically reuses an existing non-stopped relayed Session for
    /// `browser_context_id` or registers a fresh one built by `build`.
    /// Notifies [`WatchedTabs`] strictly outside the lock.
    pub(super) fn open_relayed_session(
        &self,
        identity: &RunIdentity,
        browser_context_id: String,
        build: impl FnOnce(u32, &SessionId, &RunSessions) -> Arc<Session>,
    ) -> Result<RelayedOpen, CallError> {
        let outcome = {
            let mut entries = self.entries();
            let existing = entries
                .reached(identity)?
                .borrowed_contexts
                .get(&browser_context_id)
                .copied();
            if let Some(pos) = existing {
                let id = session_id(identity.id(), pos);
                if let Some(open) = entries.sessions.get(&id)
                    && !open.seat.is_borrowed_stopped()
                {
                    return Ok(RelayedOpen::Existing(id, Arc::clone(open)));
                }
            }
            let runs = entries.reached(identity)?;
            runs.last += 1;
            let position = runs.last;
            let session = session_id(identity.id(), position);
            let open = build(position, &session, runs);
            runs.borrowed_contexts.insert(browser_context_id, position);
            entries.sessions.insert(session.clone(), Arc::clone(&open));
            RelayedOpen::Opened(session, open)
        };
        if let RelayedOpen::Opened(session, _) = &outcome {
            self.watched.session_opened(session);
        }
        Ok(outcome)
    }

    /// Atomically inserts a newly reached Run and all of its reopened
    /// Sessions (claiming statically identifiable borrowed browsers on each),
    /// returning `None` if another caller reached `run_id` first (dropping the
    /// unused `runs` and `reopened` strictly outside the lock). Notifies
    /// [`WatchedTabs`] strictly outside the lock.
    pub(super) fn reach_run(
        &self,
        run_id: &RunId,
        mut runs: RunSessions,
        reopened: Vec<Session>,
    ) -> Option<Vec<(SessionId, Arc<Session>, bool)>> {
        let registered = {
            let mut entries = self.entries();
            if entries.runs.contains_key(run_id) {
                drop(entries);
                // Dropped outside the lock so no Pool or Session drops under it.
                drop(reopened);
                drop(runs);
                return None;
            }
            if let Some(retired) = entries.pre_reach_retired.remove(run_id) {
                for id in retired {
                    runs.pooled_states.remove(&id);
                    runs.pooled_retired.insert(id);
                }
            }
            let mut registered = Vec::with_capacity(reopened.len());
            for mut open in reopened {
                let mut claimed_for_external_driver = false;
                if open.reopen_failed.get().is_none()
                    && let Some(target) = open.recorded_source_base.borrowed.as_ref()
                {
                    match entries.claim_borrowed_browser(run_id, target) {
                        Ok(Some(key)) => {
                            open.borrowed_browser_key = crate::sync::Mutex::new(Some(key));
                            if target.cdp_url.exclusive {
                                let _ = open.borrowed_browser_verified.set(());
                            } else {
                                claimed_for_external_driver = true;
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let _ = open.reopen_failed.set(error);
                        }
                    }
                }
                let session = session_id(run_id, open.position);
                let open = Arc::new(open);
                entries.sessions.insert(session.clone(), Arc::clone(&open));
                registered.push((session, open, claimed_for_external_driver));
            }
            entries.runs.insert(run_id.clone(), runs);
            registered
        };
        for (session, _, _) in &registered {
            self.watched.session_opened(session);
        }
        Some(registered)
    }

    /// A panic of one of the Session `session`'s owner's tasks closes it:
    /// a call that no longer finds it raises `error`, until its Run ends.
    pub(super) fn panicked(&self, session: &SessionId, open: &Session, error: CallError) {
        self.entries()
            .panicked
            .insert(session.clone(), (open.run.identity.id().clone(), error));
    }

    /// The `engine_panicked` of the panic that closed the Session
    /// `session`, if one did and its Run has not ended.
    pub(super) fn panic_of(&self, session: &SessionId) -> Option<CallError> {
        self.entries()
            .panicked
            .get(session)
            .map(|(_, error)| error.clone())
    }

    /// The Sessions of the Run `run`.
    pub(super) fn sessions_of(&self, run: &RunId) -> Vec<(SessionId, Arc<Session>)> {
        self.entries()
            .sessions
            .iter()
            .filter(|(_, open)| open.run.identity.id() == run)
            .map(|(session, open)| (session.clone(), Arc::clone(open)))
            .collect()
    }

    /// The Session `open`, named `session`, ends: records it closed in its
    /// Run when `record_closed`, releases `borrowed_key` if held, and removes
    /// it and its pages from the membership table. Notifies [`WatchedTabs`]
    /// and drops removed `Arc<Session>` handles strictly outside the lock.
    pub(super) fn session_ended(
        &self,
        session: &SessionId,
        open: &Session,
        borrowed_key: Option<String>,
        record_closed: bool,
    ) {
        let (removed_session, removed_holders) = {
            let mut entries = self.entries();
            if record_closed && let Some(runs) = entries.runs.get_mut(open.run.identity.id()) {
                runs.closed.insert(open.position);
            }
            if let Some(key) = borrowed_key {
                entries.release_borrowed_browser(open.run.identity.id(), &key);
            }
            entries.remove_session_entries(session, open)
        };
        if removed_session.is_some() {
            self.watched.session_closed(session);
        }
        // Dropped strictly outside the lock.
        drop(removed_holders);
        drop(removed_session);
    }

    /// Every Session, page, crashed record, panicked record, borrowed
    /// browser claim, and upload registry of `run` ends with it atomically in
    /// one critical section. Notifies [`WatchedTabs`] and drops non-returned
    /// handles strictly outside the lock.
    pub(super) fn run_ended(&self, run: &RunId) -> RunEnded {
        let (runs, removed_uploads, ended, removed_holders, removed_crashed, removed_panicked) = {
            let mut entries = self.entries();
            let runs = entries.runs.remove(run);
            entries.pre_reach_retired.remove(run);
            let removed_uploads = entries.uploads.remove(run);
            entries.borrowed_browsers.retain(|_, (r, _)| r != run);

            let crashed_keys: Vec<PageId> = entries
                .crashed
                .iter()
                .filter(|(_, (r, _))| r == run)
                .map(|(k, _)| k.clone())
                .collect();
            let mut removed_crashed = Vec::with_capacity(crashed_keys.len());
            for key in crashed_keys {
                if let Some(entry) = entries.crashed.remove(&key) {
                    removed_crashed.push(entry);
                }
            }

            let page_keys: Vec<PageId> = entries
                .pages
                .iter()
                .filter(|(_, held)| held.run.identity.id() == run)
                .map(|(k, _)| k.clone())
                .collect();
            let mut removed_holders = Vec::with_capacity(page_keys.len());
            for key in page_keys {
                if let Some(held) = entries.pages.remove(&key) {
                    removed_holders.push(held);
                }
            }

            let panicked_keys: Vec<SessionId> = entries
                .panicked
                .iter()
                .filter(|(_, (of, _))| of == run)
                .map(|(k, _)| k.clone())
                .collect();
            let mut removed_panicked = Vec::with_capacity(panicked_keys.len());
            for key in panicked_keys {
                if let Some(entry) = entries.panicked.remove(&key) {
                    removed_panicked.push(entry);
                }
            }

            let session_keys: Vec<SessionId> = entries
                .sessions
                .iter()
                .filter(|(_, open)| open.run.identity.id() == run)
                .map(|(session, _)| session.clone())
                .collect();
            let ended = session_keys
                .into_iter()
                .filter_map(|session| {
                    let open = entries.sessions.remove(&session)?;
                    Some((session, open))
                })
                .collect::<Vec<_>>();

            (
                runs,
                removed_uploads,
                ended,
                removed_holders,
                removed_crashed,
                removed_panicked,
            )
        };
        for (session, _) in &ended {
            self.watched.session_closed(session);
        }
        let had_uploads = removed_uploads.is_some();
        // Dropped strictly outside the lock.
        drop(removed_uploads);
        drop(removed_holders);
        drop(removed_crashed);
        drop(removed_panicked);
        RunEnded {
            runs,
            had_uploads,
            ended,
        }
    }

    // ── Page membership & atomic open -> crashed/ended transitions ──────────

    /// Names the page `page`, which `open`, named `session`, holds, while
    /// the table names `open`: whether it did. Never nests `HeldPages` under
    /// the membership lock, and notifies [`WatchedTabs`] outside all locks.
    pub(super) fn kept(&self, page: &PageId, (session, open): (&SessionId, &Arc<Session>)) -> bool {
        let named = {
            let mut entries = self.entries();
            let named = entries
                .sessions
                .get(session)
                .is_some_and(|named| Arc::ptr_eq(named, open));
            if named {
                entries.pages.insert(page.clone(), Arc::clone(open));
            }
            named
        };
        if named && let Some(held) = open.pages.get(page) {
            self.watched.page_opened(
                session,
                page,
                Arc::new(held.driver.clone()),
                held.latest_frame.clone(),
            );
        }
        named
    }

    /// The Session that holds the open page `page`.
    fn holder(&self, page: &PageId) -> Option<Arc<Session>> {
        self.entries().pages.get(page).cloned()
    }

    /// The open page `page`, resolved from the Session that holds it without
    /// nesting locks.
    pub(super) fn page(&self, page: &PageId) -> Option<OpenPage> {
        let holder = self.holder(page)?;
        let found = holder.pages.get(page);
        drop(holder);
        found
    }

    /// The open page `page`, or its terminal crashed/ended error (or `closed`)
    /// if no longer open, never nesting locks and never exposing a window
    /// between open-page removal and crashed-record insertion.
    pub(super) fn page_or_ended(&self, page: &PageId) -> Result<OpenPage, CallError> {
        let lookup = {
            let entries = self.entries();
            if let Some(holder) = entries.pages.get(page) {
                Ok(Arc::clone(holder))
            } else {
                Err(entries
                    .crashed
                    .get(page)
                    .map_or_else(|| page_closed(page), |(_, life)| life.crashed()))
            }
        };
        match lookup {
            Ok(holder) => {
                let found = holder.pages.get(page);
                drop(holder);
                match found {
                    Some(open) => Ok(open),
                    None => Err(self.crashed_or_closed(page)),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// What a call on the no-longer-open page `page` raises: its recorded
    /// crashed/ended error while its Run is live, else `closed`.
    pub(super) fn crashed_or_closed(&self, page: &PageId) -> CallError {
        self.entries()
            .crashed
            .get(page)
            .map_or_else(|| page_closed(page), |(_, life)| life.crashed())
    }

    /// The Run ID of the open or crashed page `page`, in one membership lock.
    pub(super) fn page_run(&self, page: &PageId) -> Option<RunId> {
        let entries = self.entries();
        if let Some(holder) = entries.pages.get(page) {
            return Some(holder.run.identity.id().clone());
        }
        entries.crashed.get(page).map(|(run_id, _)| run_id.clone())
    }

    /// The open pages of the Run `run`, by ID.
    pub(super) fn pages_of(&self, run: &RunId) -> Vec<(PageId, OpenPage)> {
        self.sessions_of(run)
            .into_iter()
            .flat_map(|(_, open)| open.pages.all())
            .collect()
    }

    /// Removes `page` from open-page membership and its Session's `HeldPages`
    /// without nesting locks, notifies [`WatchedTabs`] outside all locks, and
    /// returns the removed [`OpenPage`] so the caller runs teardown and drops
    /// handles outside all locks.
    pub(super) fn remove_page(&self, page: &PageId) -> Option<OpenPage> {
        let holder = self.entries().pages.remove(page)?;
        let removed = holder.pages.remove(page);
        if let Some(held) = &removed {
            self.watched.page_closed(&held.session, page);
        }
        drop(holder);
        removed
    }

    /// Atomically removes `page` from open-page membership and, when
    /// `record_ended` is `Some((run_id, life))` and `run_id` is still live,
    /// inserts `(run_id, life)` into `crashed` inside the same critical
    /// section. Removes the page from its Session's `HeldPages`, notifies
    /// [`WatchedTabs`], and returns the removed [`OpenPage`] strictly outside
    /// all locks.
    pub(super) fn end_page(
        &self,
        page: &PageId,
        record_ended: Option<(&RunId, &PageLife)>,
    ) -> Option<OpenPage> {
        let holder = {
            let mut entries = self.entries();
            if let Some((run_id, life)) = record_ended
                && entries.runs.contains_key(run_id)
            {
                entries
                    .crashed
                    .insert(page.clone(), (run_id.clone(), life.clone()));
            }
            entries.pages.remove(page)
        };
        let holder = holder?;
        let removed = holder.pages.remove(page);
        if let Some(held) = &removed {
            self.watched.page_closed(&held.session, page);
        }
        drop(holder);
        removed
    }

    /// Atomically transitions an open crashed page `page` of `run_id` into
    /// `crashed` while removing it from open-page membership in one critical
    /// section. Removes the page from its Session's `HeldPages`, notifies
    /// [`WatchedTabs`], and returns the removed [`OpenPage`] strictly outside
    /// all locks when it was open.
    pub(super) fn release_crashed_page(
        &self,
        run_id: &RunId,
        page: &PageId,
        life: &PageLife,
    ) -> Option<OpenPage> {
        let holder = {
            let mut entries = self.entries();
            let holder = entries.pages.remove(page)?;
            entries
                .crashed
                .insert(page.clone(), (run_id.clone(), life.clone()));
            holder
        };
        let removed = holder.pages.remove(page);
        if let Some(held) = &removed {
            self.watched.page_closed(&held.session, page);
        }
        drop(holder);
        removed
    }
}

/// The pages a Session holds, by ID, until it ends.
pub(super) struct HeldPages {
    held: crate::sync::Mutex<Held>,
    /// Whether this Session holds a login for ADR 0006's built-in detector
    /// (ticket #2447), shared by every page of the Session.
    login: Arc<crate::recovery::LoginState>,
}

#[derive(Default)]
struct Held {
    pages: BTreeMap<PageId, OpenPage>,
    /// Set once the Session ended: it takes in no page after.
    ended: bool,
}

impl HeldPages {
    /// An empty table of a Session's pages whose lock notifies `owner` on
    /// panic (ADR 0148).
    pub(super) fn owned(owner: goodfetch_engine::sync::StateOwner) -> Self {
        Self {
            held: crate::sync::Mutex::owned(Held::default(), owner),
            login: Arc::default(),
        }
    }

    /// Marks that the Session holds a login, for ADR 0006's built-in
    /// detector.
    pub(super) fn mark_login_held(&self) {
        self.login.mark_held();
    }

    /// Whether the Session currently holds a login (#4784).
    pub(super) fn holds_login(&self) -> bool {
        self.login.holds_login()
    }

    /// The Session's shared login state for one page's built-in detector,
    /// marked held first when `held`.
    pub(super) fn login_for_page(&self, held: bool) -> Arc<crate::recovery::LoginState> {
        if held {
            self.login.mark_held();
        }
        Arc::clone(&self.login)
    }

    /// The pages, for one operation.
    fn held(&self) -> crate::sync::MutexGuard<'_, Held> {
        self.held.lock()
    }

    /// Whether the Session has not ended yet.
    pub(super) fn open(&self) -> bool {
        !self.held().ended
    }

    /// Holds the page `page`, `opened`, unless the Session ended: whether
    /// it did.
    #[must_use]
    pub(super) fn hold(&self, page: PageId, opened: OpenPage) -> bool {
        let mut held = self.held();
        if held.ended {
            drop(held);
            // Dropped outside the lock, as a page that goes is.
            drop(opened);
            return false;
        }
        held.pages.insert(page, opened);
        true
    }

    /// The page `page`.
    pub(super) fn get(&self, page: &PageId) -> Option<OpenPage> {
        self.held().pages.get(page).cloned()
    }

    /// Every page, by ID.
    pub(super) fn all(&self) -> Vec<(PageId, OpenPage)> {
        self.held()
            .pages
            .iter()
            .map(|(page_id, page)| (page_id.clone(), page.clone()))
            .collect()
    }

    /// Every page's ID.
    pub(super) fn ids(&self) -> Vec<PageId> {
        self.held().pages.keys().cloned().collect()
    }

    /// The first page `found` finds, by ID.
    pub(super) fn find(&self, found: impl Fn(&OpenPage) -> bool) -> Option<(PageId, OpenPage)> {
        self.held()
            .pages
            .iter()
            .find(|(_, page)| found(page))
            .map(|(page_id, page)| (page_id.clone(), page.clone()))
    }

    /// The page `page` goes.
    pub(super) fn remove(&self, page: &PageId) -> Option<OpenPage> {
        self.held().pages.remove(page)
    }

    /// The Session ends: it takes in no page after, and every page it held
    /// goes, returned to the caller so Page-parts teardown and handle drops
    /// (`Permit`, `InBrowser`) run strictly outside every lock.
    pub(super) fn end(&self) -> Vec<(PageId, OpenPage)> {
        let pages = {
            let mut held = self.held();
            held.ended = true;
            std::mem::take(&mut held.pages)
        };
        pages.into_iter().collect()
    }
}
