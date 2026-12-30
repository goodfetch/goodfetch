//! Periodic expiry sweep for unused Saved identities (ADRs 0059 and 0098;
//! ticket #1047).
//!
//! Runs a pass on engine startup and then periodically on the engine's
//! [`Clock`] (daily at the 30-day catalog default, scaling down when
//! `saved_identity.max_unused_age` is shorter than one day), deleting every
//! unpinned Saved identity unused for at least `saved_identity.max_unused_age`
//! and recording a `saved_identity_deleted` (`reason: "expired"`) entry in the
//! Audit log. When `saved_identity.max_unused_age` is `null` (or machine
//! settings cannot be read and no Operator policy lock/cap applies), the sweep
//! leaves every identity intact; when an Operator policy lock or cap applies
//! while user configuration fails to resolve, the sweep enforces that Operator
//! bound.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::page::identity::SAVED_IDENTITY_DELETED;
use jiff::Timestamp;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::{SavedIdentityStore, StoreError};
use crate::audit::{AuditLog, Origin};
use crate::clock::Clock;
use crate::settings::Settings;
use crate::tasks::TaskOwner;

/// Records `saved_identity_deleted` (`reason: "expired"`, `actor: "engine"`)
/// in `audit` for every identity in `expired`. Shared by the background expiry
/// sweep and on-demand store reads so Audit formatting never diverges.
///
/// # Cancel safety
///
/// Not cancel-safe: dropping the future mid-loop leaves already-awaited
/// identities recorded in `audit` while skipping remaining entries (and any
/// in-flight `AuditLog::record` write may still commit on its writer).
pub async fn record_expired_deletions(audit: &AuditLog, expired: &[String], now: Timestamp) {
    if expired.is_empty() {
        return;
    }
    let origin = Origin {
        actor: Actor::Engine,
        surface: None,
        layer: None,
        run_id: None,
    };
    for name in expired {
        if let Err(error) = audit
            .record(
                &origin,
                &SAVED_IDENTITY_DELETED,
                json!({ "name": name, "reason": "expired" }),
                now,
            )
            .await
        {
            tracing::warn!(
                saved_identity = %name,
                %error,
                "could not record `saved_identity_deleted` (expired) in the Audit log"
            );
        }
    }
}

impl SavedIdentityStore {
    /// Sweeps any unpinned Saved identities unused for at least
    /// `max_unused_age` at `now`, records `saved_identity_deleted`
    /// (`reason: "expired"`) in `audit` for each deleted identity, and returns
    /// the deleted names.
    ///
    /// Does not create `saved-identities.sqlite` when none exists yet, and
    /// leaves every identity intact when `max_unused_age` is `None`.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on SQLite, lock, or format failure.
    async fn sweep_expired(
        &self,
        audit: &AuditLog,
        now: Timestamp,
        max_unused_age: Option<Duration>,
    ) -> Result<Vec<String>, StoreError> {
        let expired = self
            .prune_expired(SystemTime::from(now), max_unused_age)
            .await?;
        record_expired_deletions(audit, &expired, now).await;
        Ok(expired)
    }

    /// Starts the periodic expiry sweep as a task of `owner` until `owner`
    /// stops: a pass at engine start, then periodically on `clock` (derived
    /// from the effective `saved_identity.max_unused_age`, and waking
    /// immediately whenever the engine's settings snapshot refreshes).
    ///
    /// Shutdown cancellation stops waiting between passes rather than aborting
    /// an in-flight [`Self::sweep_expired`], so deleted identities never lose
    /// their Response cache clearing or Audit log entries on shutdown.
    pub(crate) fn start_expiry_sweep(
        &self,
        audit: Arc<AuditLog>,
        settings: Settings,
        clock: Clock,
        owner: &TaskOwner,
    ) {
        let store = self.clone();
        let token = owner.token().clone();
        owner.spawn(async move {
            store
                .sweep_periodically(audit, settings, clock, token)
                .await;
        });
    }

    /// Runs [`Self::sweep_expired`] on startup, then after each derived sweep
    /// interval on `clock` (or immediately when the settings snapshot updates),
    /// exiting cleanly between passes once `token` is cancelled.
    async fn sweep_periodically(
        &self,
        audit: Arc<AuditLog>,
        settings: Settings,
        clock: Clock,
        token: CancellationToken,
    ) {
        let mut updates = settings.subscribe_snapshot();
        loop {
            if token.is_cancelled() {
                return;
            }
            let snapshot = updates.current(&settings).await;
            let max_unused_age = snapshot.saved_identity_max_unused_age();
            if let Err(error) = snapshot.resolved() {
                if let Some(bound) = max_unused_age {
                    tracing::warn!(
                        %error,
                        bound_ms = bound.as_millis(),
                        "machine settings could not be resolved; enforcing Operator policy `saved_identity.max_unused_age` bound for expiry sweep"
                    );
                } else {
                    tracing::warn!(
                        %error,
                        "`saved_identity.max_unused_age` cannot be read, so no Saved identity is swept"
                    );
                }
            }
            let every = crate::waits::saved_identity_sweep_every(max_unused_age);
            if token.is_cancelled() {
                return;
            }
            if let Err(error) = self
                .sweep_expired(&audit, clock.timestamp(), max_unused_age)
                .await
            {
                tracing::warn!(
                    %error,
                    next_pass_ms = every.as_millis(),
                    "the Saved identity store could not be swept for expiry; it will retry at the next eligible pass"
                );
            }
            tokio::select! {
                biased;
                () = token.cancelled() => return,
                changed = updates.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = clock.sleep(every) => {}
            }
        }
    }
}
