//! Session state persistence, departed-origin `localStorage` capture, Saved
//! identity export, cookie reads/mutations, and sealed `page_sessions` row
//! encoding/decoding (ADRs 0048, 0092, 0102; #4784, #4785, #5212).

mod cookies;
mod identity;
pub(super) mod record;

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CALLER, CallContext, CallError};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::session::{
    SessionPersistenceStage, SessionRecoveryReport, SessionStateSummary,
};

use super::recovery_report::{
    PersistContext, SessionRecoveryLedger, persistence_failed_error, provenance_entry,
    upsert_recovery_report,
};
use super::{OpenPage, SESSION_STATE, SOURCE, SavedState, Session, Sessions, session_id};
use crate::browser_run::BrowserRun;
use crate::cdp::carried::Carried;
use crate::trace;

pub(super) use self::record::{
    RecordedReimport, RecordedSettings, ReopenedSource, SessionRow, delete_default_session,
    encode_session_source_blob, opened_source, opened_state, recorded_sessions, recorded_settings,
};
pub(crate) use self::record::{insert_remote_session, mark_session_closed, max_session_position};

impl Sessions {
    pub(super) async fn capture_and_persist_session(
        &self,
        open: &Session,
        persist: PersistContext,
    ) -> Result<(), CallError> {
        if !should_persist_session(open) {
            return Ok(());
        }
        let Ok(carried) = Box::pin(capture_session_carried(open)).await else {
            let (last_durable, latest_observation) = state_summaries(open).await;
            return Err(self
                .record_persistence_failure(
                    open,
                    persist,
                    SessionPersistenceStage::Capture,
                    last_durable,
                    latest_observation,
                    None,
                )
                .await);
        };
        Box::pin(self.persist_carried(open, carried, persist)).await
    }

    pub(super) async fn persist_carried(
        &self,
        open: &Session,
        carried: Carried,
        persist: PersistContext,
    ) -> Result<(), CallError> {
        if !should_persist_session(open) {
            return Ok(());
        }
        if open
            .persistence
            .accepted_consent
            .lock()
            .await
            .has_unconfirmed_scope()
        {
            let (last_durable, latest_observation) = state_summaries(open).await;
            return Err(self
                .record_persistence_failure(
                    open,
                    persist,
                    SessionPersistenceStage::ConsentScope,
                    last_durable,
                    latest_observation,
                    open.persistence
                        .recorded_source_base
                        .saved_identity_name
                        .clone(),
                )
                .await);
        }
        let mut to_persist = carried;
        drop_unapproved_consent_domains(open, &mut to_persist).await;
        let mut saved = open.persistence.saved_state.lock().await;
        if !open.life.serves() {
            return Ok(());
        }
        match write_session_state(open, to_persist, &mut saved).await {
            Ok(()) => Ok(()),
            Err(stage) => {
                let last_durable = saved.last_durable.summary();
                let latest_observation = saved.latest_observation.summary();
                drop(saved);
                Err(self
                    .record_persistence_failure(
                        open,
                        persist,
                        stage,
                        last_durable,
                        latest_observation,
                        None,
                    )
                    .await)
            }
        }
    }

    /// Records an unconfirmed recovery on `open` and `self.recovery_ledger`,
    /// emits a non-sensitive `session_persistence_failed` entry in
    /// `trace/provenance.jsonl`, persists updated metadata to
    /// `page_sessions.source` when storage is healthy, and returns the typed
    /// non-retryable `SESSION_PERSISTENCE_FAILED` error (#4785).
    pub(super) async fn record_persistence_failure(
        &self,
        open: &Session,
        persist: PersistContext,
        stage: SessionPersistenceStage,
        last_durable: SessionStateSummary,
        latest_observation: SessionStateSummary,
        saved_identity_retained: Option<String>,
    ) -> CallError {
        let sid = session_id(open.run.identity.id(), open.position);
        let (effective_input_dispatched, effective_retained) = {
            let previous = open.persistence.unconfirmed_recovery.lock();
            let dispatched = persist.input_dispatched
                || previous.as_ref().is_some_and(|prev| prev.input_dispatched);
            let retained = saved_identity_retained.or_else(|| {
                previous
                    .as_ref()
                    .and_then(|p| p.saved_identity_retained.clone())
            });
            (dispatched, retained)
        };
        let report = SessionRecoveryReport {
            session_id: sid.clone(),
            recovery_confirmed: false,
            stage,
            operation: persist.operation.to_owned(),
            input_dispatched: effective_input_dispatched,
            last_durable,
            latest_observation,
            saved_identity_retained: effective_retained.clone(),
        };
        *open.persistence.unconfirmed_recovery.lock() = Some(report.clone());
        self.recovery_ledger
            .record(open.run.identity.id(), report.clone());
        trace::provenance_with(&open.run.trace, || provenance_entry(&report)).await;
        let persisted_report = report;
        if let Err(error) = open
            .run
            .state
            .write(move |connection| upsert_recovery_report(connection, &persisted_report))
            .await
        {
            tracing::warn!(
                run_id = %open.run.identity.id(),
                session_id = %sid.0,
                %error,
                "unconfirmed Session recovery report could not be persisted to run state"
            );
        }
        let _ = update_recorded_source_open(open).await;
        persistence_failed_error(
            &sid,
            persist.operation,
            stage,
            effective_input_dispatched,
            effective_retained,
        )
    }

    /// Re-seals and updates `page_sessions.source` for `session_id` after
    /// dynamic metadata (such as `was_lent`, one-time `accepted_consent`
    /// scope, or unconfirmed recovery) changed (#4784, #4785).
    pub(crate) fn update_recorded_source<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Some(open) = self.index.session(session_id) else {
                return;
            };
            let _ = update_recorded_source_open(&open).await;
        })
    }

    /// Re-seals and updates `page_sessions.source` for `session_id`, failing
    /// closed with non-retryable `session_persistence_failed` if sealing or
    /// SQLite persistence fails (#4784, #4785).
    pub(crate) fn persist_recorded_source<'a>(
        &'a self,
        session_id: &'a SessionId,
        persist: PersistContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(open) = self.index.session(session_id) else {
                return Ok(());
            };
            let Err(stage) = update_recorded_source_open(&open).await else {
                return Ok(());
            };
            let (last_durable, latest_observation) = state_summaries(&open).await;
            Err(self
                .record_persistence_failure(
                    &open,
                    persist,
                    stage,
                    last_durable,
                    latest_observation,
                    None,
                )
                .await)
        })
    }

    /// Captures the Session's cookies and `localStorage` (including any
    /// departed cross-origin `localStorage`) after a navigation or action,
    /// propagates capture, consent-scope, encryption, and storage failures as
    /// non-retryable `session_persistence_failed` without repeating the site
    /// action, and keeps `last_durable` distinct from `latest_observation`.
    pub(crate) fn persist_page_state<'a>(
        &'a self,
        page: &'a OpenPage,
        persist: PersistContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(open) = self.index.session(&page.session) else {
                return Ok(());
            };
            if !should_persist_session(&open) || page.life.navigating() {
                return Ok(());
            }
            let mut saved = open.persistence.saved_state.lock().await;
            if !open.life.serves() {
                return Ok(());
            }
            let carried = match capture_page_with_departed(&open, page, &mut saved).await {
                Ok(captured) => captured,
                Err(stage) => {
                    let last_durable = saved.last_durable.summary();
                    let latest_observation = saved.latest_observation.summary();
                    drop(saved);
                    return Err(self
                        .record_persistence_failure(
                            &open,
                            persist,
                            stage,
                            last_durable,
                            latest_observation,
                            None,
                        )
                        .await);
                }
            };
            if open
                .persistence
                .accepted_consent
                .lock()
                .await
                .has_unconfirmed_scope()
            {
                let last_durable = saved.last_durable.summary();
                let latest_observation = saved.latest_observation.summary();
                drop(saved);
                return Err(self
                    .record_persistence_failure(
                        &open,
                        persist,
                        SessionPersistenceStage::ConsentScope,
                        last_durable,
                        latest_observation,
                        open.persistence
                            .recorded_source_base
                            .saved_identity_name
                            .clone(),
                    )
                    .await);
            }
            let mut to_persist = carried;
            drop_unapproved_consent_domains(&open, &mut to_persist).await;
            match write_session_state(&open, to_persist, &mut saved).await {
                Ok(()) => Ok(()),
                Err(stage) => {
                    let last_durable = saved.last_durable.summary();
                    let latest_observation = saved.latest_observation.summary();
                    drop(saved);
                    Err(self
                        .record_persistence_failure(
                            &open,
                            persist,
                            stage,
                            last_durable,
                            latest_observation,
                            None,
                        )
                        .await)
                }
            }
        })
    }
}

/// Re-seals `page_sessions.source` from a background task (such as the Consent
/// prompt runner or interception pipeline) and records an unconfirmed recovery
/// failure if sealing or SQLite storage fails (#4784, #4785).
pub(super) async fn persist_recorded_source_background(
    open: &Session,
    recovery_ledger: &SessionRecoveryLedger,
    operation: &'static str,
) {
    let Err(stage) = update_recorded_source_open(open).await else {
        return;
    };
    let (last_durable, latest_observation) = state_summaries(open).await;
    let sid = session_id(open.run.identity.id(), open.position);
    let (effective_input_dispatched, effective_retained) = {
        let previous = open.persistence.unconfirmed_recovery.lock();
        let dispatched = previous.as_ref().is_some_and(|prev| prev.input_dispatched);
        let retained = previous
            .as_ref()
            .and_then(|p| p.saved_identity_retained.clone());
        (dispatched, retained)
    };
    let report = SessionRecoveryReport {
        session_id: sid,
        recovery_confirmed: false,
        stage,
        operation: operation.to_owned(),
        input_dispatched: effective_input_dispatched,
        last_durable,
        latest_observation,
        saved_identity_retained: effective_retained,
    };
    *open.persistence.unconfirmed_recovery.lock() = Some(report.clone());
    recovery_ledger.record(open.run.identity.id(), report.clone());
    trace::provenance_with(&open.run.trace, || provenance_entry(&report)).await;
    let persisted_report = report;
    let session_id = persisted_report.session_id.clone();
    if let Err(error) = open
        .run
        .state
        .write(move |connection| upsert_recovery_report(connection, &persisted_report))
        .await
    {
        tracing::warn!(
            run_id = %open.run.identity.id(),
            session_id = %session_id.0,
            %error,
            "background Session recovery report could not be persisted to run state"
        );
    }
}

/// Whether `open` is an owned, serving Session whose cookies and storage are
/// persisted to `page_sessions.state`.
pub(super) fn should_persist_session(open: &Session) -> bool {
    !(open.life.pooled()
        || open.held_frames.is_some()
        || !open.life.serves()
        || open.is_profile_directory
        || open.borrowed_source.is_some())
}

/// Whether `run` operates under effective `run_state.batch.sync: off`
/// (`run_state.durability: off`), computed once per Session (#4785).
pub(super) fn is_sync_off(run: &BrowserRun) -> bool {
    run.identity
        .settings()
        .map(RunSettings::resolved)
        .and_then(|r| r.effective(&goodfetch_protocol::run::RUN_STATE_BATCH_SYNC))
        .is_some_and(|e| e.value.as_str() == Some(goodfetch_protocol::run::durability::SYNC_OFF))
}

/// Non-sensitive `(last_durable, latest_observation)` summaries for `open`.
pub(super) async fn state_summaries(open: &Session) -> (SessionStateSummary, SessionStateSummary) {
    let saved = open.persistence.saved_state.lock().await;
    (
        saved.last_durable.summary(),
        saved.latest_observation.summary(),
    )
}

/// Checks read-only whether a usable Saved identity named `name` already
/// exists in the store so failed explicit saves report `saved_identity_retained`
/// truthfully without touching `last_used_at` or mutating the store (#4785).
async fn retained_saved_identity(
    context: &CallContext,
    name: &str,
    now: std::time::SystemTime,
    max_unused_age: Option<Duration>,
) -> Option<String> {
    match context
        .engine()
        .saved_identities()
        .load_sealed(name.to_owned(), now, max_unused_age, false)
        .await
    {
        Ok((Some(_), _)) => Some(name.to_owned()),
        _ => None,
    }
}

pub(super) async fn update_recorded_source_open(
    open: &Session,
) -> Result<(), SessionPersistenceStage> {
    if open.life.pooled() || !open.life.serves() {
        return Ok(());
    }
    let accepted = open.persistence.accepted_consent.lock().await.clone();
    let unconfirmed_recovery = open.persistence.unconfirmed_recovery.lock().clone();
    let source_domains = open.interception.source_domains().cloned();
    let encoded = encode_session_source_blob(
        &open.persistence.recorded_source_base,
        open.own_source.as_ref(),
        open.machine_binding.as_deref(),
        open.reimport_source.as_ref(),
        source_domains.as_deref(),
        open.is_profile_directory,
        open.lend.was_lent.get().is_some(),
        open.pages.holds_login(),
        &accepted,
        unconfirmed_recovery.as_ref(),
    );
    let sealed = open
        .run
        .keys
        .seal(&SOURCE, &open.position.to_string(), encoded.as_bytes())
        .await
        .map_err(|error| {
            tracing::debug!(%error, "could not re-seal Session source metadata");
            SessionPersistenceStage::Encryption
        })?;
    let position = open.position;
    let update = move |connection: &rusqlite::Connection| {
        connection
            .prepare_cached(
                "UPDATE page_sessions SET source = ?1 WHERE position = ?2 AND closed = 0",
            )?
            .execute(rusqlite::params![sealed, position])
            .map(drop)
    };
    let result = if open.persistence.defer_state_writes {
        open.run.state.write_deferred(update).await
    } else {
        open.run.state.write(update).await
    };
    result.map_err(|error| {
        tracing::debug!(%error, "could not update Session source metadata in run state");
        SessionPersistenceStage::Storage
    })
}

/// Seals and writes `to_persist` into `page_sessions.state` when it differs
/// from `saved.last_durable`, updating `saved.last_durable` only once SQLite
/// confirms the write. Uses `write_deferred` when `open.defer_state_writes` is
/// set (`run_state.batch.sync: off`) so no per-click sync/seal runs at `off`
/// (#4784, #4785).
async fn write_session_state(
    open: &Session,
    to_persist: Carried,
    saved: &mut SavedState,
) -> Result<(), SessionPersistenceStage> {
    if to_persist == saved.last_durable {
        return Ok(());
    }
    let sealed = if to_persist.is_empty() {
        None
    } else {
        let bytes = to_persist.to_bytes().map_err(|error| {
            tracing::debug!(%error, "could not encode Session state");
            SessionPersistenceStage::Encryption
        })?;
        let sealed = open
            .run
            .keys
            .seal(&SESSION_STATE, &open.position.to_string(), &bytes)
            .await
            .map_err(|error| {
                tracing::debug!(%error, "could not seal Session state");
                SessionPersistenceStage::Encryption
            })?;
        Some(sealed)
    };
    let position = open.position;
    let update = move |connection: &rusqlite::Connection| {
        connection
            .prepare_cached(
                "UPDATE page_sessions SET state = ?1 WHERE position = ?2 AND closed = 0",
            )?
            .execute(rusqlite::params![sealed, position])
            .map(drop)
    };
    let written = if open.persistence.defer_state_writes {
        open.run.state.write_deferred(update).await
    } else {
        open.run.state.write(update).await
    };
    match written {
        Ok(()) => {
            saved.last_durable = to_persist;
            Ok(())
        }
        Err(error) => {
            tracing::debug!(%error, "could not write Session state");
            Err(SessionPersistenceStage::Storage)
        }
    }
}

/// Drops only cookies and `localStorage` entries set by consent-wall
/// acceptances on domains outside the saving Run's `consent.domains`, keeping
/// login cookies and other session state intact (ADR 0048; #2380).
async fn drop_unapproved_consent_domains(open: &Session, carried: &mut Carried) {
    let accepted = open.persistence.accepted_consent.lock().await.clone();
    if accepted.is_empty() {
        return;
    }
    let approval = open
        .run
        .identity
        .settings()
        .map(goodfetch_engine::settings::RunSettings::resolved)
        .and_then(|r| r.effective(&goodfetch_protocol::settings::CONSENT_DOMAINS))
        .and_then(|e| crate::consent_walls::Approval::of(&e.value, e.layer));
    for (domain, items) in accepted.iter() {
        let probe = format!("https://{domain}/");
        if approval.as_ref().and_then(|a| a.covers(&probe)).is_none() {
            carried.drop_consent_items(items);
        }
    }
}

/// Drops cached entries under a Saved identity's partition fetched under a
/// consent acceptance or Wall allowance outside the saving Run's approvals
/// (ADRs 0048 and 0052; #736 / #803).
async fn drop_unapproved_saved_identity_cache(open: &Session, name: &str) {
    let Some(resolved) = open
        .run
        .identity
        .settings()
        .map(goodfetch_engine::settings::RunSettings::resolved)
    else {
        return;
    };
    let consent = goodfetch_engine::response_cache::DomainList::of(
        resolved.value(&goodfetch_protocol::settings::CONSENT_DOMAINS),
    );
    let wall = goodfetch_engine::response_cache::WallAllowance::of(resolved);
    if let Err(error) = open
        .run
        .engine
        .response_cache()
        .drop_unapproved_for_saved_identity(CALLER, name, &consent, &wall)
        .await
    {
        tracing::warn!(%error, name = %name, "could not drop unapproved Saved identity cache entries");
    }
}

/// Captures `page`'s cookies and current-origin `localStorage`, then records
/// any departed origin into `saved.pending_departed` and updates
/// `page.last_origin` only after the capture succeeds (#4784, #4785).
async fn capture_page_and_track_departed(
    page: &OpenPage,
    saved: &mut SavedState,
) -> Result<(Carried, Option<String>), SessionPersistenceStage> {
    let (carried, current_origin) = page
        .driver
        .capture_page_state_with_origin(&mut saved.storage)
        .await
        .map_err(|error| {
            tracing::debug!(%error, "could not capture Session cookies and storage");
            SessionPersistenceStage::Capture
        })?;
    let previous_origin = {
        let mut slot = page.last_origin.lock();
        let prev = slot.clone();
        (*slot).clone_from(&current_origin);
        prev
    };
    if let Some(departed) = previous_origin
        && current_origin.as_deref() != Some(departed.as_str())
    {
        saved.pending_departed.insert(departed);
    }
    Ok((carried, current_origin))
}

/// Drains every origin in `saved.pending_departed` by reading its live
/// `localStorage` in the Session's browser context, removing an origin only on
/// `Ok(Some(_))` and failing closed on `Ok(None)` or `Err` (#4784, #4785).
async fn drain_pending_departed(
    open: &Session,
    saved: &mut SavedState,
    mut carried: Carried,
) -> Result<Carried, SessionPersistenceStage> {
    if saved.pending_departed.is_empty() {
        return Ok(carried);
    }
    let pending: Vec<String> = saved.pending_departed.iter().cloned().collect();
    let mut storage_updated = false;
    for departed in pending {
        match open.seat.capture_origin_local_storage(&departed).await {
            Ok(Some(items)) => {
                if items.is_empty() {
                    saved.storage.remove(&departed);
                } else {
                    saved.storage.insert(departed.clone(), items);
                }
                saved.pending_departed.remove(&departed);
                storage_updated = true;
            }
            Ok(None) => {
                tracing::debug!(
                    origin = %departed,
                    "departed origin localStorage unavailable because browser context is not seated"
                );
                return Err(SessionPersistenceStage::Capture);
            }
            Err(error) => {
                tracing::debug!(
                    %error,
                    origin = %departed,
                    "could not capture departed origin localStorage"
                );
                return Err(SessionPersistenceStage::Capture);
            }
        }
    }
    if storage_updated {
        carried = crate::cdp::carried::Carried::from_captured_storage(
            carried,
            saved
                .storage
                .iter()
                .map(|(origin, items)| (origin.clone(), items.clone()))
                .collect(),
        );
    }
    Ok(carried)
}

/// Captures `page`'s cookies and current-origin `localStorage`, refreshes any
/// departed origins' `localStorage` across cross-origin navigations, and
/// updates `saved.latest_observation` without modifying `saved.last_durable`.
async fn capture_page_with_departed(
    open: &Session,
    page: &OpenPage,
    saved: &mut SavedState,
) -> Result<Carried, SessionPersistenceStage> {
    let (carried, current_origin) = capture_page_and_track_departed(page, saved).await?;
    if let Some(origin) = &current_origin {
        saved.pending_departed.remove(origin);
    }
    let mut carried = drain_pending_departed(open, saved, carried).await?;
    carried.inherit_extra_storage_from(&saved.latest_observation);
    saved.latest_observation = carried.clone();
    Ok(carried)
}

pub(super) async fn capture_session_carried(
    open: &Session,
) -> Result<Carried, SessionPersistenceStage> {
    let mut saved = open.persistence.saved_state.lock().await;
    let pages = open.pages.all();
    let mut captured = if pages.is_empty() {
        match open.seat.capture_carried_if_seated().await {
            Ok(Some(live)) => {
                saved.storage = live.storage_map();
                live
            }
            Ok(None) => saved.latest_observation.clone(),
            Err(error) => {
                tracing::debug!(%error, "could not capture Session cookies and storage");
                return Err(SessionPersistenceStage::Capture);
            }
        }
    } else {
        let mut latest = saved.latest_observation.clone();
        let mut live_origins = BTreeSet::new();
        for (_, page) in &pages {
            let (state, current_origin) = capture_page_and_track_departed(page, &mut saved).await?;
            if let Some(origin) = current_origin {
                live_origins.insert(origin);
            }
            latest = state;
        }
        for origin in &live_origins {
            saved.pending_departed.remove(origin);
        }
        latest
    };
    captured = drain_pending_departed(open, &mut saved, captured).await?;
    captured.inherit_extra_storage_from(&saved.latest_observation);
    saved.latest_observation = captured.clone();
    Ok(captured)
}
