//! Stateless outside-a-run Secret, key-encryption key, and Plugin helpers
//! (ADRs 0026, 0035 and 0045): shared by on-demand operations (`signing_key.*`,
//! `sink.probe`, `sink.deliver`, `identity.import`, `identity.export`, and
//! Saved identity wrapping) outside any live Run.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::{
    KEY_REFERENCE_IN_KEYCHAIN, RUN_STATE_KEY_REFERENCE, SecretFailure,
};
use goodfetch_protocol::settings::SettingsLayer;
use secrecy::SecretString;

use super::run_secrets;
use crate::engine_context::EngineContext;
use crate::plugin_kinds::SdkHandlers;
use crate::plugin_kinds::run_plugins::RunPlugins;
use crate::product::Identity;
use crate::secrets::{Purpose, RunSecrets, SecretError, Secrets, is_engine_key};
use crate::tasks::TaskOwner;

/// Inputs for building a scoped [`RunPlugins`] outside a live Run.
pub(super) struct OutsideRunPluginsArgs<'a> {
    pub(super) engine: &'a EngineContext,
    pub(super) product: Product,
    pub(super) engine_identity: Identity,
    pub(super) behind_gateway: bool,
    pub(super) owner: &'a Arc<TaskOwner>,
    pub(super) run_id: RunId,
    pub(super) sdk_handlers: Option<SdkHandlers>,
}

/// The Secret-provider driver, and what a call outside any Run resolves
/// through: the engine's providers, each bounded by `timeout.secret`'s
/// default, its values masked.
pub(super) fn outside_a_run(secrets: &Secrets) -> (&Secrets, RunSecrets) {
    (secrets, run_secrets(secrets, None))
}

/// A scoped [`RunPlugins`] for an on-demand operation outside a live Run
/// (such as `sink.probe` or `sink.deliver` against a past Run), using
/// `owner` so stopping `owner` stops any Plugin process it started.
#[must_use]
pub(super) fn outside_a_run_plugins(args: OutsideRunPluginsArgs<'_>) -> Arc<RunPlugins> {
    Arc::new(
        RunPlugins::new(
            args.engine.home(),
            args.engine.places().cloned(),
            args.product,
            args.run_id,
            (Arc::clone(args.owner), args.engine.clock()),
        )
        .with_engine_identity(args.engine_identity, args.behind_gateway)
        .with_audit(args.engine.audit().clone())
        .with_shim(args.engine.plugin_shim().clone())
        .with_sdk_handlers(args.sdk_handlers)
        .with_sandbox_probe(args.engine.sandbox_probe().clone()),
    )
}

/// What a call outside any Run (such as `identity.import` or
/// `identity.export`) resolves Secret references through.
pub(super) fn outside_a_run_secrets(secrets: &Secrets) -> RunSecrets {
    run_secrets(secrets, None)
}

/// Configured `saved_identity.max_unused_age` duration from the machine's
/// resolved settings (default 30 days; `None` when cleared to `null`).
pub(super) async fn saved_identity_max_unused_age(engine: &EngineContext) -> Option<Duration> {
    engine
        .settings()
        .snapshot()
        .await
        .saved_identity_max_unused_age()
}

/// Resolves the key-encryption key for writing to the Saved identity store
/// (ADR 0035): reads `run_state.key_reference` from the machine's settings
/// (falling back to the host default `keychain:` or `secretfile:`) and
/// creates the engine's own default item if missing.
pub(super) async fn saved_identity_save_kek(
    engine: &EngineContext,
    secrets: &Secrets,
    run_id: Option<&RunId>,
) -> Result<(SecretReference, SecretString), SecretError> {
    let (reference, layer) = saved_identity_key_reference(engine).await;
    let resolving = outside_a_run_secrets(secrets);
    let purpose = Purpose {
        placeholder: RUN_STATE_KEY_REFERENCE.name,
        domain: None,
        domains: &[],
        layer: Some(layer),
        run_id,
    };
    let kek = match resolving.resolve(&reference, &purpose).await {
        Err(SecretError::Unavailable {
            failure: SecretFailure::Missing | SecretFailure::NotConfigured,
            ..
        }) if is_engine_key(&reference) => {
            secrets.make_key(&reference).await?;
            resolving.resolve(&reference, &purpose).await?
        }
        other => other?,
    };
    Ok((reference, kek))
}

/// Resolves the key-encryption key for decrypting a Saved identity that
/// was wrapped under `wrapped_by` (never creates a new key).
pub(super) async fn saved_identity_open_kek(
    engine: &EngineContext,
    secrets: &Secrets,
    wrapped_by: &str,
    run_id: Option<&RunId>,
) -> Result<SecretString, SecretError> {
    let (reference, layer) = match SecretReference::parse(wrapped_by) {
        Ok(reference) => (reference, SettingsLayer::Default),
        Err(_) => saved_identity_key_reference(engine).await,
    };
    let resolving = outside_a_run_secrets(secrets);
    let purpose = Purpose {
        placeholder: RUN_STATE_KEY_REFERENCE.name,
        domain: None,
        domains: &[],
        layer: Some(layer),
        run_id,
    };
    resolving.resolve(&reference, &purpose).await
}

async fn saved_identity_key_reference(engine: &EngineContext) -> (SecretReference, SettingsLayer) {
    let snapshot = engine.settings().snapshot().await;
    if let Ok(resolved) = snapshot.resolved()
        && let Some(effective) = resolved.effective(&RUN_STATE_KEY_REFERENCE)
        && effective.layer != SettingsLayer::Default
        && let Some(reference) = resolved.get::<Option<SecretReference>>(&RUN_STATE_KEY_REFERENCE)
    {
        return (reference, effective.layer);
    }
    let default = engine
        .settings()
        .host_defaults()
        .await
        .of(&RUN_STATE_KEY_REFERENCE);
    let reference = default
        .as_str()
        .and_then(|text| SecretReference::parse(text).ok())
        .unwrap_or_else(|| {
            SecretReference::parse(KEY_REFERENCE_IN_KEYCHAIN)
                .expect("invariant: the keychain's default is a Secret reference")
        });
    (reference, SettingsLayer::Default)
}
