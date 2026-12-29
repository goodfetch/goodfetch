//! Saved identity export (`session.save_identity`) and source domain lookup
//! (ADRs 0035, 0048, 0089, 0092, 0142; #736, #737, #4785, #5212).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::run_state::RunStateError;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::session::SessionPersistenceStage;
use serde_json::json;

use super::{
    capture_session_carried, drop_unapproved_consent_domains, drop_unapproved_saved_identity_cache,
    retained_saved_identity, state_summaries,
};
use crate::approvals::{
    ApprovalAction, ApprovalWait, SourceDomains, caller_actor_label,
    record_saved_identity_domains_widened, widened_identity_domains,
};
use crate::cdp::carried::Carried;
use crate::proxy::SessionProxy;
use crate::sessions::recovery_report::PersistContext;
use crate::sessions::{Session, Sessions};

struct SavedIdentityInventory {
    domains: BTreeSet<String>,
    domain_expiries: Vec<goodfetch_protocol::page::identity::DomainCookieExpiry>,
    cookie_count: u64,
    origin_count: u64,
}

impl Sessions {
    /// Checks that `open` is savable (neither a Profile directory in place nor
    /// a Borrowed browser) and waits for a person's approval when called by a
    /// model or Recipe run (ADRs 0056 and 0092; ticket #745).
    async fn check_savable_and_approve(
        &self,
        open: &Session,
        session_id: &SessionId,
        name: &str,
        context: &CallContext,
    ) -> Result<(Option<String>, Vec<String>), CallError> {
        if open.is_profile_directory {
            return Err(CallError::new(
                &goodfetch_protocol::page::session::SESSION_NOT_SAVABLE,
                "A Session opened on a Profile directory in place cannot be saved directly as a Saved identity; export or import via `state_file` instead (ADR 0092).",
                &goodfetch_protocol::page::session::SessionNotSavableDetails {
                    source: "profile_directory".to_owned(),
                    alternative: "state_file".to_owned(),
                },
            ));
        }
        if let Some(source) = open.borrowed_source {
            let alternative = if source == "running_browser" {
                "installed_browser"
            } else {
                "state_file"
            };
            return Err(CallError::new(
                &goodfetch_protocol::page::session::SESSION_NOT_SAVABLE,
                format!(
                    "A Session on a Borrowed browser (`{source}`) cannot be saved directly as a Saved identity; import via `{alternative}` instead (ADRs 0056, 0092)."
                ),
                &goodfetch_protocol::page::session::SessionNotSavableDetails {
                    source: source.to_owned(),
                    alternative: alternative.to_owned(),
                },
            ));
        }
        if let Some(quarantine) = open.lend.lend_quarantine.lock().as_ref() {
            return Err(CallError::new(
                &goodfetch_protocol::page::session::SESSION_NOT_SAVABLE,
                format!(
                    "A Session whose shared settings could not be confirmed restored after lending cannot be saved as a Saved identity ({}); restore it via `cdp_endpoint.close` or close the Session instead (#4786).",
                    quarantine.reason
                ),
                &goodfetch_protocol::page::session::SessionNotSavableDetails {
                    source: "lent_restoration_uncertain".to_owned(),
                    alternative: "close_session".to_owned(),
                },
            ));
        }
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        let existing_domains =
            crate::saved_identity::existing_identity_domains(name, context).await;
        let is_recipe_run = open.run.identity.is_recipe_run();
        if context.acts_for_model() || is_recipe_run {
            let mut carried_preview = match capture_session_carried(open).await {
                Ok(carried) => carried,
                Err(_) => open
                    .persistence
                    .saved_state
                    .lock()
                    .await
                    .latest_observation
                    .clone(),
            };
            drop_unapproved_consent_domains(open, &mut carried_preview).await;
            let domains: Vec<String> = carried_preview.domains().into_iter().collect();
            let added_domains = widened_identity_domains(&existing_domains, &domains);
            let person = self
                .approvals
                .wait_for_approval(ApprovalWait {
                    action: ApprovalAction::SaveIdentity {
                        session_id: session_id.clone(),
                        name: name.to_owned(),
                        domains,
                        added_domains,
                    },
                    actor: caller_actor_label(context, is_recipe_run),
                    run: Some(&open.run),
                    engine: context.engine(),
                    cancellation: context.child_cancellation(),
                })
                .await?;
            return Ok((Some(person), existing_domains));
        }
        Ok((None, existing_domains))
    }

    async fn fail_save_identity(
        &self,
        open: &Session,
        name: &str,
        stage: SessionPersistenceStage,
        now: std::time::SystemTime,
        max_unused_age: Option<Duration>,
        context: &CallContext,
    ) -> CallError {
        let persist = PersistContext::without_input(
            goodfetch_protocol::page::session::SESSION_SAVE_IDENTITY.name,
        );
        let (last_durable, latest_observation) = state_summaries(open).await;
        let retained = retained_saved_identity(context, name, now, max_unused_age).await;
        self.record_persistence_failure(
            open,
            persist,
            stage,
            last_durable,
            latest_observation,
            retained,
        )
        .await
    }

    /// Saves a Session's login as a named Saved identity (`session.save_identity`,
    /// ADRs 0035, 0048, 0089, 0092 and 0142; tickets #736, #737, #4785): refuses
    /// a Profile directory used in place or a Borrowed browser with
    /// `session_not_savable`, withholds unsafe saves when consent scope is
    /// unconfirmed, maps capture/encryption/storage failures to non-retryable
    /// `session_persistence_failed` while retaining any prior usable Saved
    /// identity intact, and emits zero raw credentials in errors, traces, or
    /// recovery reports.
    pub(crate) async fn save_identity(
        &self,
        session_id: &SessionId,
        name: &str,
        context: &CallContext,
    ) -> Result<goodfetch_protocol::page::session::IdentitySaved, CallError> {
        let name = crate::saved_identity::validate_name(name)?;
        let open = self.session(session_id, context).await?;
        open.lend.lend_teardown.wait().await;
        open.life.call().await?;
        let (approved_by, existing_domains) = self
            .check_savable_and_approve(&open, session_id, &name, context)
            .await?;
        let now = std::time::SystemTime::from(context.engine().clock().timestamp());
        let max_unused_age = context.runs().saved_identity_max_unused_age().await;
        let Ok(mut carried) = capture_session_carried(&open).await else {
            return Err(self
                .fail_save_identity(
                    &open,
                    &name,
                    SessionPersistenceStage::Capture,
                    now,
                    max_unused_age,
                    context,
                )
                .await);
        };
        if open
            .persistence
            .accepted_consent
            .lock()
            .await
            .has_unconfirmed_scope()
        {
            return Err(self
                .fail_save_identity(
                    &open,
                    &name,
                    SessionPersistenceStage::ConsentScope,
                    now,
                    max_unused_age,
                    context,
                )
                .await);
        }
        drop_unapproved_consent_domains(&open, &mut carried).await;
        let info = self
            .persist_saved_identity_record(&open, &name, &carried, now, max_unused_age, context)
            .await?;
        drop_unapproved_saved_identity_cache(&open, &name).await;
        goodfetch_engine::group::retain_saved_identity_writeback(context.engine(), name.clone())
            .await;

        crate::saved_identity::audit(
            context,
            Some(open.run.identity.id().clone()),
            &goodfetch_protocol::page::identity::SAVED_IDENTITY_SAVED,
            json!({
                "name": name,
                "access_mode": info.access_mode,
                "cookie_count": info.cookie_count,
                "origin_count": info.origin_count,
                "was_lent": info.was_lent,
                "machine_bound": info.machine_bound,
                "proxy_bound": info.proxy_bound,
            }),
        )
        .await?;
        let widened = widened_identity_domains(&existing_domains, &info.domains);
        if !widened.is_empty() {
            let person = approved_by.unwrap_or_else(|| context.person());
            record_saved_identity_domains_widened(
                context.engine(),
                Some(open.run.identity.id().clone()),
                &person,
                &name,
                &existing_domains,
                &info.domains,
                &widened,
            )
            .await;
        }

        Ok(goodfetch_protocol::page::session::IdentitySaved { name })
    }

    async fn persist_saved_identity_record(
        &self,
        open: &Session,
        name: &str,
        carried: &Carried,
        now: std::time::SystemTime,
        max_unused_age: Option<Duration>,
        context: &CallContext,
    ) -> Result<goodfetch_protocol::page::identity::SavedIdentityInfo, CallError> {
        let (cookie_count, origin_count) = carried.counts();
        let domains = carried.domains();
        let domain_expiries = carried.domain_expiries();
        let Ok(payload_bytes) = carried.to_bytes() else {
            return Err(self
                .fail_save_identity(
                    open,
                    name,
                    SessionPersistenceStage::Encryption,
                    now,
                    max_unused_age,
                    context,
                )
                .await);
        };
        let Ok((key_ref, kek)) = context
            .runs()
            .saved_identity_save_kek(Some(open.run.identity.id()))
            .await
        else {
            return Err(self
                .fail_save_identity(
                    open,
                    name,
                    SessionPersistenceStage::Encryption,
                    now,
                    max_unused_age,
                    context,
                )
                .await);
        };
        let new_identity = self
            .build_new_saved_identity(
                open,
                name.to_owned(),
                SavedIdentityInventory {
                    domains,
                    domain_expiries,
                    cookie_count,
                    origin_count,
                },
                payload_bytes,
            )
            .await;
        match context
            .engine()
            .saved_identities()
            .save(new_identity, key_ref.to_string(), kek, now, max_unused_age)
            .await
        {
            Ok(info) => Ok(info),
            Err(
                error @ goodfetch_engine::saved_identities::StoreError::State(
                    RunStateError::Format { .. },
                ),
            ) => Err(crate::saved_identity::store_error(&error)),
            Err(error) => {
                let stage = match error {
                    goodfetch_engine::saved_identities::StoreError::Crypto(_) => {
                        SessionPersistenceStage::Encryption
                    }
                    goodfetch_engine::saved_identities::StoreError::State(_)
                    | goodfetch_engine::saved_identities::StoreError::Lock { .. }
                    | goodfetch_engine::saved_identities::StoreError::Corrupt { .. }
                    | goodfetch_engine::saved_identities::StoreError::ResponseCache { .. } => {
                        SessionPersistenceStage::Storage
                    }
                };
                Err(self
                    .fail_save_identity(open, name, stage, now, max_unused_age, context)
                    .await)
            }
        }
    }

    async fn build_new_saved_identity(
        &self,
        open: &Session,
        name: String,
        inventory: SavedIdentityInventory,
        payload_bytes: Vec<u8>,
    ) -> goodfetch_engine::saved_identities::NewSavedIdentity {
        let SavedIdentityInventory {
            domains,
            domain_expiries,
            cookie_count,
            origin_count,
        } = inventory;
        let user_agent = match open.effective_user_agent.clone() {
            Some(ua) => Some(ua),
            None => self
                .document_request(&open.run.identity)
                .await
                .ok()
                .flatten()
                .and_then(|request| request.user_agent().map(str::to_owned)),
        };
        goodfetch_engine::saved_identities::NewSavedIdentity {
            name,
            access_mode: open.access_mode.as_str().to_owned(),
            identity_seed: open.identity_seed.0,
            browser_family: open.browser_family.as_str().to_owned(),
            user_agent,
            locale: open.effective_locale.clone(),
            timezone_id: open.effective_timezone.clone(),
            proxy_binding: open.proxy.as_deref().map(SessionProxy::binding),
            narrowing: open.identity_narrowing.clone(),
            machine_binding: open.machine_binding.clone(),
            preserve_existing_machine_binding: true,
            was_lent: open.ever_lent(),
            source_kind: None,
            domains,
            domain_expiries,
            cookie_count,
            origin_count,
            payload_plaintext: secrecy::zeroize::Zeroizing::new(payload_bytes),
        }
    }

    /// Returns the Session's source domain bounds, if any, failing with
    /// `closed` when the Session is no longer open (ADR 0092; #746).
    pub(crate) async fn source_domains_of(
        &self,
        session_id: &SessionId,
        context: &CallContext,
    ) -> Result<Option<Arc<SourceDomains>>, CallError> {
        let open = self.session(session_id, context).await?;
        open.life.call().await?;
        Ok(open.interception.source_domains().cloned())
    }
}
