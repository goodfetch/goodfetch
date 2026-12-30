//! Session warm-up browsing (`session.warm_up.urls`, ADR 0035; spec #598 /
//! #599, ticket #1047).
//!
//! When `session.warm_up.urls` is non-empty for an opening Session (set at
//! Session, Run, Connection, or lower configuration layers), the engine opens
//! one temporary page in that Session, navigates each URL in declared order
//! through the Session's full interception, proxy, egress, and fingerprint
//! pipeline, persists accumulated cookies and `localStorage` into Session
//! state, discards any unjudged pending Response cache entry (ADR 0046),
//! meters each live network navigation against the Run's `requests` Usage
//! Limits, and closes the temporary page (returning any borrowed [`HeldPlace`]
//! permit) before returning the opened Session to the caller. When
//! `session.warm_up.urls` is empty (the default), nothing runs and zero extra
//! browser or CDP work happens.

use std::sync::Arc;

use goodfetch_engine::egress;
use goodfetch_engine::settings::{RunSettings, Values};
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::page::{SessionId, WaitUntil};
use goodfetch_protocol::settings::SESSION_WARM_UP_URLS;
use serde_json::{Map, Value};

use super::lifecycle::PageEvent;
use super::{
    PageOpening, PageRole, PersistContext, RunSessions, SessionLife, Sessions,
    delete_default_session, mark_session_closed,
};
use crate::browser_run::BrowserRun;
use crate::errors::{page_closed, session_closed};
use crate::interception::NoCacheStoreGuard;
use crate::page_navigation::{self, Destination};
use crate::page_value::HeldPlace;

/// How warm-up abort and Run teardown clean up `page_sessions` and
/// `runs.closed` for an unreturned Session whose warm-up did not finish
/// (ADR 0035; #1047).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WarmUpAbortCleanup {
    /// Pooled crawl Session: never written to `page_sessions`, so neither
    /// `runs.closed` nor SQLite is touched.
    Pooled,
    /// `Opener::Default` Session at `position`: delete its aborted
    /// `is_default = 1` row from `page_sessions` and clear `position` from
    /// `runs.closed` so a later `run.resume` or `run.new_page` does not
    /// inherit a closed default Session.
    DeleteDefault(u32),
    /// Non-default Run-level Session (`session.new`) at `position`: record
    /// `position` in `runs.closed` and mark its `page_sessions` row closed
    /// (`closed = 1, state = NULL`) so `run.resume` never resurrects the
    /// aborted unreturned Session.
    MarkClosed(u32),
}

impl WarmUpAbortCleanup {
    /// Updates `runs.closed` for an aborted warm-up Session when its Run is
    /// still tracked in memory.
    pub(super) fn apply_in_memory(self, runs: &mut RunSessions) {
        match self {
            Self::Pooled => {}
            Self::MarkClosed(position) => {
                runs.closed.insert(position);
            }
            Self::DeleteDefault(position) => {
                runs.closed.remove(&position);
            }
        }
    }

    /// Persists the aborted warm-up Session's cleanup in `page_sessions`
    /// (idempotent across `abort_warm_up_session` and Run-stop `leave_with`).
    pub(super) async fn persist_in_run_state(self, run: &BrowserRun) {
        match self {
            Self::Pooled => {}
            Self::MarkClosed(position) => {
                if let Err(error) = run
                    .state
                    .write(move |connection| mark_session_closed(connection, position))
                    .await
                {
                    tracing::debug!(
                        %error,
                        position,
                        "could not mark aborted warm-up Session closed"
                    );
                }
            }
            Self::DeleteDefault(position) => {
                if let Err(error) = run
                    .state
                    .write(move |connection| delete_default_session(connection, position))
                    .await
                {
                    tracing::debug!(
                        %error,
                        position,
                        "could not delete default Session row after warm-up abort"
                    );
                }
            }
        }
    }
}

fn urls_from_value(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Effective `session.warm_up.urls` for a Session of `run` with Session-own
/// settings `own` (Session scope overrides Run scope, including an explicit
/// empty list `[]`).
pub(super) fn warm_up_urls(run: &BrowserRun, own: &Values) -> Vec<String> {
    if let Some(value) = own.get(SESSION_WARM_UP_URLS.name) {
        return urls_from_value(value);
    }
    run.identity
        .settings()
        .map(RunSettings::resolved)
        .map(|resolved| urls_from_value(resolved.value(&SESSION_WARM_UP_URLS)))
        .unwrap_or_default()
}

/// Cancel-safety guard ensuring that if an opening Session's warm-up future is
/// dropped mid-flight (for example on client disconnect or Foxhound tier-race
/// cancellation), the half-warmed Session, its warm-up tab, browser context,
/// proxy/relay, and governor permit are still torn down on the Run's tracked
/// `TaskOwner` rather than leaking until Run end, while keeping
/// [`NoCacheStoreGuard`] armed until teardown finishes disposing the browser
/// context and workers (ADR 0046; #1047).
struct WarmUpGuard {
    sessions: Sessions,
    session: SessionId,
    run: Arc<BrowserRun>,
    cleanup: WarmUpAbortCleanup,
    life: Option<SessionLife>,
    no_cache_store: Option<NoCacheStoreGuard>,
    armed: bool,
}

impl WarmUpGuard {
    fn new(
        sessions: Sessions,
        session: SessionId,
        run: Arc<BrowserRun>,
        cleanup: WarmUpAbortCleanup,
    ) -> Self {
        let open = sessions.index.session(&session);
        let life = open.as_ref().map(|open| open.life.clone());
        let no_cache_store = open
            .as_ref()
            .map(|open| open.interception.suppress_cache_stores());
        if let Some(open) = open
            && !matches!(cleanup, WarmUpAbortCleanup::Pooled)
        {
            *open.warm_up_abort.lock() = Some(cleanup);
        }
        Self {
            sessions,
            session,
            run,
            cleanup,
            life,
            no_cache_store,
            armed: true,
        }
    }

    /// Disarms the guard once warm-up completes cleanly, clearing the
    /// Session's pending abort marker and dropping its [`NoCacheStoreGuard`].
    /// Returns `false` (staying armed) if the Session already left `index`,
    /// no longer serves calls (for example due to `BrowserCrash` during the
    /// final `close_page`), the Run is already stopping, or (for non-pooled
    /// Sessions) its pending warm-up abort marker was already consumed
    /// concurrently (for example by `leave_with` or `session_ended`).
    fn try_disarm(&mut self) -> bool {
        let Some(open) = self.sessions.index.session(&self.session) else {
            return false;
        };
        if !open.life.serves() || self.run.identity.owner().is_cancelled() {
            return false;
        }
        if !matches!(self.cleanup, WarmUpAbortCleanup::Pooled) {
            let mut warm_up_abort = open.warm_up_abort.lock();
            if !open.life.serves() || self.run.identity.owner().is_cancelled() {
                return false;
            }
            if warm_up_abort.take().is_none() {
                return false;
            }
        }
        self.armed = false;
        drop(self.no_cache_store.take());
        true
    }

    /// Spawns the single tracked abort task on the Run's `TaskOwner` and
    /// disarms the guard so teardown runs exactly once to completion while
    /// keeping `no_cache_store` armed until teardown finishes, even if the
    /// caller drops `run_warm_up` while waiting for abort to finish.
    fn spawn_abort(&mut self, done: Option<tokio::sync::oneshot::Sender<()>>) {
        self.armed = false;
        let sessions = self.sessions.clone();
        let session = self.session.clone();
        let run = Arc::clone(&self.run);
        let cleanup = self.cleanup;
        let no_cache_store = self.no_cache_store.take();
        self.run.identity.spawn(async move {
            sessions
                .abort_warm_up_session(&session, &run, cleanup)
                .await;
            drop(no_cache_store);
            if let Some(done_tx) = done {
                let _ = done_tx.send(());
            }
        });
    }

    fn abort(mut self) -> tokio::sync::oneshot::Receiver<()> {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        self.spawn_abort(Some(done_tx));
        done_rx
    }
}

impl Drop for WarmUpGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.spawn_abort(None);
    }
}

impl Sessions {
    /// Browses `session.warm_up.urls` in order on `session` when non-empty,
    /// closing the temporary warm-up page before returning. If any warm-up
    /// navigation fails or is cancelled, tears down `session` cleanly so no
    /// half-warmed Session leaks to the caller.
    pub(super) async fn run_warm_up(
        &self,
        session: &SessionId,
        run: &Arc<BrowserRun>,
        own: &Values,
        held: &HeldPlace,
        cleanup: WarmUpAbortCleanup,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let urls = warm_up_urls(run, own);
        if urls.is_empty() {
            return Ok(());
        }
        // Warm-up browsing seeds history, cookies, and storage without running
        // Block classification, Page check, Consent, or Wall judgment, so keep
        // main-frame documents, subresources (such as `/favicon.ico`), and
        // service/shared worker requests out of the Response cache across the
        // entire warm-up pass and any abort teardown (ADR 0046, spec #599).
        let mut guard = WarmUpGuard::new(self.clone(), session.clone(), Arc::clone(run), cleanup);
        if let Err(error) = Box::pin(self.browse_warm_up_urls(session, &urls, held, context)).await
        {
            let _ = guard.abort().await;
            return Err(error);
        }
        if !guard.try_disarm() {
            let life = guard.life.clone();
            let _ = guard.abort().await;
            let fallback = session_closed(session);
            let error = match life {
                Some(life) => life.settled(fallback).await,
                None => fallback,
            };
            return Err(error);
        }
        Ok(())
    }

    async fn browse_warm_up_urls(
        &self,
        session: &SessionId,
        urls: &[String],
        held: &HeldPlace,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let opened = Box::pin(self.open_page(
            session,
            &Map::new(),
            held,
            PageRole::WarmUp,
            PageOpening::Program,
            context,
        ))
        .await?;
        let page = self
            .index
            .page(&opened.page_id)
            .ok_or_else(|| page_closed(&opened.page_id))?;
        let admission = Arc::clone(&page.admission);
        let navigator = context.navigator(&page.run.identity);
        let result: Result<(), CallError> = async {
            for url in urls {
                let destination =
                    egress::navigation(url, navigator).map_err(|refused| refused.error())?;
                let deadline = page.driver.navigation_deadline(None)?;
                let reservation = match destination {
                    egress::Destination::Network => {
                        Some(super::reserve_request(&page.run, context).await?)
                    }
                    egress::Destination::Blank
                    | egress::Destination::Local
                    | egress::Destination::JavaScript => None,
                };
                let driver = page.driver.clone();
                page.owner.clear_navigation_cache_hit();
                let navigated = page
                    .life
                    .call(
                        PageEvent::Goto,
                        page_navigation::navigate(
                            &page.owner,
                            driver,
                            Destination::Url(url),
                            WaitUntil::Load,
                            deadline,
                        ),
                    )
                    .await;
                let cache_hit = page.owner.take_navigation_cache_hit();
                super::settle_request(&page.run, reservation, cache_hit).await;
                // Warm-up browsing seeds history, cookies, and storage without
                // running Block classification, Page check, Consent, or Wall
                // judgment, so never commit unjudged warm-up documents into
                // the Response cache (ADR 0046, spec #599).
                page.owner.discard_cached_navigation();
                if let Some(failure) = page.owner.take_left_failure() {
                    return Err(failure);
                }
                navigated?;
                self.persist_page_state(&page, PersistContext::without_input("session.warm_up"))
                    .await?;
            }
            Ok(())
        }
        .await;
        // Always close the temporary warm-up page before returning so the
        // Session's page list is empty, then return any borrowed `HeldPlace`
        // permit synchronously so a pooled Session's first page takes it
        // immediately without re-queuing on the governor.
        drop(page);
        let closed = self.close_page(&opened.page_id, false).await;
        if result.is_ok() && closed.is_ok() {
            admission.return_to_held();
        }
        result?;
        closed?;
        Ok(())
    }
}
