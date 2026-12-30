//! Saved identity operations and reuse checks (ADRs 0015, 0035, 0056, 0089,
//! 0092 and 0098; ticket #736): the one place that validates identity names,
//! converts store and crypto errors, enforces Access mode / proxy / machine
//! binding consistency on reuse, audits save/reuse/delete/export/expiry events,
//! and serves `identity.list`, `identity.import`, `identity.delete`,
//! `identity.export`, and `identity.export_storage_state`.
//!
//! Size: keeps all Saved identity store validation, error mapping, reuse
//! consistency checks, and `identity.*` handlers together in one boundary module.

use std::fmt;
use std::time::SystemTime;

use data_encoding::HEXLOWER;
use goodfetch_engine::audit::Origin;
use goodfetch_engine::run::session_source_policy;
use goodfetch_engine::run_key::KeyError;
use goodfetch_engine::run_state::RunStateError;
use goodfetch_engine::saved_identities::{
    LoadedSavedIdentity, NewSavedIdentity, SAVED_IDENTITY_STORE, SavedIdentityNarrowing, StoreError,
};
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::session_bundle::{EXPORT_WORK_FACTOR, IMPORT_LIMITS, PublicKey};
use goodfetch_engine::session_transfer::{Recipient, TransferError, export, import};
use goodfetch_engine::settings::{SettingsError, check_session_source_policy};
use goodfetch_engine::settings_error::settings_error;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_identity_profile::IdentitySeed;
use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::catalog::SharedTypeValue;
use goodfetch_protocol::checkpoint::{
    FORMAT_VERSION_UNSUPPORTED, FormatVersionUnsupportedDetails, SESSION_BOUND_TO_MACHINE,
    SessionBoundToMachineDetails,
};
use goodfetch_protocol::formats::Compatibility;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::identity::{
    IdentityDeleteParams, IdentityDeleted, IdentityExportParams, IdentityExportStorageStateParams,
    IdentityExported, IdentityImportParams, IdentityList, IdentityStorageStateExported,
    SAVED_IDENTITY_DELETED, SAVED_IDENTITY_EXPORTED, SAVED_IDENTITY_NOT_FOUND,
    SAVED_IDENTITY_REUSED, SAVED_IDENTITY_SAVED, SavedIdentityInfo, SavedIdentityNotFoundDetails,
};
use goodfetch_protocol::page::proxy::{PROXY_COUNTRY, PROXY_KIND, PROXY_SERVER};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::{
    RUN_KEY_MISMATCH, RUN_STATE_KEY_REFERENCE, RunKeyMismatchDetails, SESSION_EXPORT_OPEN_FAILED,
    SessionExportFailure, SessionExportOpenFailedDetails,
};
use goodfetch_protocol::session_export::{ExportedIdentity, SavedProxyBinding};
use goodfetch_protocol::settings::session_source::{SessionSource, StateFileFormat};
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SESSION_SOURCE, SettingLimit,
    SettingsLayer,
};
use secrecy::zeroize::Zeroizing;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::access_mode::AccessMode;
use crate::approvals::{
    ApprovalAction, ApprovalWait, Approvals, caller_actor_label,
    record_saved_identity_domains_widened, source_approval_domains, widened_identity_domains,
};
use crate::cdp::carried::Carried;

/// Maximum length of a Saved identity name.
const MAX_NAME_LEN: usize = 128;

/// Loaded Saved identity ready to seed an opening Session.
pub(crate) struct LoadedForSession {
    pub(crate) name: String,
    pub(crate) access_mode: String,
    pub(crate) browser_family: String,
    pub(crate) user_agent: Option<String>,
    pub(crate) identity_seed: IdentitySeed,
    pub(crate) locale: Option<String>,
    pub(crate) timezone_id: Option<String>,
    pub(crate) proxy_binding: Option<SavedProxyBinding>,
    pub(crate) narrowing: Option<SavedIdentityNarrowing>,
    pub(crate) machine_binding: Option<String>,
    pub(crate) was_lent: bool,
    pub(crate) carried: Carried,
}

impl fmt::Debug for LoadedForSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LoadedForSession")
            .field("name", &self.name)
            .field("access_mode", &self.access_mode)
            .field("browser_family", &self.browser_family)
            .field("user_agent", &self.user_agent)
            .field("identity_seed", &"[redacted]")
            .field("locale", &self.locale)
            .field("timezone_id", &self.timezone_id)
            .field("proxy_bound", &self.proxy_binding.is_some())
            .field("narrowing", &self.narrowing)
            .field("machine_binding", &self.machine_binding)
            .field("was_lent", &self.was_lent)
            .finish_non_exhaustive()
    }
}

/// Validates a Saved identity name: non-empty, <= 128 chars, no control
/// characters or path separators.
pub(crate) fn validate_name(name: &str) -> Result<String, CallError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "Saved identity `name` must not be empty",
        ));
    }
    if trimmed.len() > MAX_NAME_LEN {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("Saved identity `name` exceeds {MAX_NAME_LEN} bytes"),
        ));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c == '/' || c == '\\')
    {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "Saved identity `name` must not contain control characters or path separators",
        ));
    }
    Ok(trimmed.to_owned())
}

/// Converts a [`StoreError`] to a [`CallError`], mapping `lowest_minor` /
/// format refusals to `format_version_unsupported`.
pub(crate) fn store_error(error: &StoreError) -> CallError {
    match error {
        StoreError::State(RunStateError::Format {
            format,
            found,
            compatibility,
            install,
            ..
        }) => {
            let fix = match (compatibility, install) {
                (Compatibility::NewerMinor, Some(version)) => {
                    format!("Install Goodfetch {version} or newer to use `{format}`.")
                }
                (Compatibility::OlderMajor, _) => {
                    "Run `upgrade-files` to copy the older major's files into this major."
                        .to_owned()
                }
                _ => format!("Upgrade Goodfetch to a version that reads `{format}` {found}."),
            };
            CallError::new(
                &FORMAT_VERSION_UNSUPPORTED,
                error.to_string(),
                &FormatVersionUnsupportedDetails {
                    format: (*format).to_owned(),
                    found: found.clone(),
                    supported: SAVED_IDENTITY_STORE.version.to_string(),
                    fix,
                },
            )
        }
        StoreError::State(_)
        | StoreError::Lock { .. }
        | StoreError::Crypto(_)
        | StoreError::Corrupt { .. }
        | StoreError::ResponseCache { .. } => {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        }
    }
}

/// Converts a [`KeyError`] from opening a Saved identity to `run_key_mismatch`
/// (inside a Run), `session_export_open_failed` (outside a Run), or `InternalError`.
fn open_key_error(wrapped_by: &str, run_id: Option<&RunId>, error: &KeyError) -> CallError {
    match error {
        KeyError::DoesNotOpen => {
            let message = format!(
                "The key-encryption key `{wrapped_by}` does not open the Saved identity: it was wrapped under another key or tampered with."
            );
            let fix = format!(
                "Set `{}` to the Secret reference that wrapped this store.",
                RUN_STATE_KEY_REFERENCE.name
            );
            if let Some(run_id) = run_id {
                CallError::new(
                    &RUN_KEY_MISMATCH,
                    message,
                    &RunKeyMismatchDetails {
                        run_id: run_id.clone(),
                        setting: RUN_STATE_KEY_REFERENCE.name.to_owned(),
                        reference: wrapped_by.to_owned(),
                        wrapped_by: wrapped_by.to_owned(),
                        fix,
                    },
                )
            } else {
                CallError::new(
                    &SESSION_EXPORT_OPEN_FAILED,
                    message,
                    &SessionExportOpenFailedDetails {
                        reference: wrapped_by.to_owned(),
                        failure: SessionExportFailure::WrongKey,
                        fix,
                    },
                )
            }
        }
        KeyError::NoRandomness(_) => {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        }
    }
}

fn not_found(name: &str) -> CallError {
    CallError::new(
        &SAVED_IDENTITY_NOT_FOUND,
        format!("No Saved identity named `{name}` exists in this Product major's store."),
        &SavedIdentityNotFoundDetails {
            name: name.to_owned(),
        },
    )
}

/// Records an Audit log entry for a Saved identity action.
pub(crate) async fn audit(
    context: &CallContext,
    run_id: Option<RunId>,
    kind: &'static SharedTypeValue,
    details: Value,
) -> Result<(), CallError> {
    let origin = Origin {
        actor: Actor::ClientSurface {
            surface: context.surface(),
        },
        surface: Some(context.surface()),
        layer: None,
        run_id,
    };
    let now = context.engine().clock().timestamp();
    context
        .engine()
        .audit()
        .record(&origin, kind, details, now)
        .await
        .map(drop)
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("could not record `{}` in the Audit log: {error}", kind.name),
            )
        })
}

/// Records `saved_identity_deleted` (`reason: "expired"`) for every identity
/// expired during a store read/list.
pub(crate) async fn audit_expired(context: &CallContext, expired: &[String]) {
    if expired.is_empty() {
        return;
    }
    let origin = Origin {
        actor: Actor::Engine,
        surface: None,
        layer: None,
        run_id: None,
    };
    let now = context.engine().clock().timestamp();
    for name in expired {
        if let Err(error) = context
            .engine()
            .audit()
            .record(
                &origin,
                &SAVED_IDENTITY_DELETED,
                json!({ "name": name, "reason": "expired" }),
                now,
            )
            .await
        {
            tracing::warn!(%error, name, "could not audit expired Saved identity");
        }
    }
}

/// Refuses reusing a Saved identity under a different Access mode (ADR 0035).
pub(crate) fn check_access_mode(
    saved: &LoadedForSession,
    requested: AccessMode,
) -> Result<(), CallError> {
    crate::identity_binding::check_access_mode(&saved.name, &saved.access_mode, requested)
}

/// Refuses reusing a Saved identity with an inconsistent proxy binding
/// (ADR 0035).
pub(crate) fn check_proxy_binding(
    saved: &LoadedForSession,
    actual: Option<&SavedProxyBinding>,
) -> Result<(), CallError> {
    crate::identity_binding::check_proxy_binding(&saved.name, saved.proxy_binding.as_ref(), actual)
}

/// Checks machine binding for a direct-egress Saved identity or export bundle
/// (ADR 0056).
pub(crate) async fn check_machine_binding(
    machine_binding: Option<&str>,
    has_proxy: bool,
    run_id: &RunId,
    context: &CallContext,
) -> Result<(), CallError> {
    if has_proxy {
        return Ok(());
    }
    let Some(bound) = machine_binding else {
        return Ok(());
    };
    let current =
        context.runs().machine().await.map_err(|error| {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        })?;
    if bound != current {
        return Err(CallError::new(
            &SESSION_BOUND_TO_MACHINE,
            format!(
                "This Saved identity is bound to machine `{bound}` and cannot be reused on `{current}` over direct egress (ADR 0056)."
            ),
            &SessionBoundToMachineDetails {
                run_id: run_id.clone(),
            },
        ));
    }
    Ok(())
}

/// Loads and decrypts `name` from the per-major Saved identity store for
/// Session reuse, touching `last_used_at` and pruning expired entries.
pub(crate) async fn load_for_session(
    name: &str,
    run_id: &RunId,
    context: &CallContext,
) -> Result<LoadedForSession, CallError> {
    let name = validate_name(name)?;
    let now = SystemTime::from(context.engine().clock().timestamp());
    let max_unused_age = context.runs().saved_identity_max_unused_age().await;
    let (sealed, expired) = context
        .engine()
        .saved_identities()
        .load_sealed(name.clone(), now, max_unused_age, true)
        .await
        .map_err(|error| store_error(&error))?;
    audit_expired(context, &expired).await;
    let sealed = sealed.ok_or_else(|| not_found(&name))?;
    let key_reference = sealed.key_reference.clone();
    let kek = context
        .runs()
        .saved_identity_open_kek(&key_reference, Some(run_id))
        .await
        .map_err(|error| secret_error(&error))?;
    let loaded = sealed
        .open(&kek)
        .map_err(|error| open_key_error(&key_reference, Some(run_id), &error))?;
    let carried = Carried::from_bytes(&loaded.payload_plaintext).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("Saved identity `{name}` payload could not be decoded: {error}"),
        )
    })?;
    Ok(LoadedForSession {
        name: loaded.info.name,
        access_mode: loaded.info.access_mode,
        browser_family: loaded.info.browser_family,
        user_agent: loaded.user_agent,
        identity_seed: IdentitySeed(loaded.identity_seed),
        locale: loaded.info.locale,
        timezone_id: loaded.info.timezone_id,
        proxy_binding: loaded.proxy_binding,
        narrowing: loaded.narrowing,
        machine_binding: loaded.machine_binding,
        was_lent: loaded.info.was_lent,
        carried,
    })
}

/// Records `saved_identity_reused` in the Audit log when a Session opens from
/// a Saved identity.
pub(crate) async fn audit_reused(
    saved: &LoadedForSession,
    run_id: &RunId,
    context: &CallContext,
) -> Result<(), CallError> {
    let (cookie_count, origin_count) = saved.carried.counts();
    audit(
        context,
        Some(run_id.clone()),
        &SAVED_IDENTITY_REUSED,
        json!({
            "name": saved.name,
            "access_mode": saved.access_mode,
            "was_lent": saved.was_lent,
            "cookie_count": cookie_count,
            "origin_count": origin_count,
        }),
    )
    .await
}

/// Handles `identity.list`.
pub(crate) async fn list(context: &CallContext) -> Result<IdentityList, CallError> {
    let now = SystemTime::from(context.engine().clock().timestamp());
    let max_unused_age = context.runs().saved_identity_max_unused_age().await;
    let (identities, expired) = context
        .engine()
        .saved_identities()
        .list(now, max_unused_age)
        .await
        .map_err(|error| store_error(&error))?;
    audit_expired(context, &expired).await;
    Ok(IdentityList { identities })
}

/// Reads the stored domains of an existing Saved identity without decrypting
/// its payload, so approval prompts show the affected domains and detect
/// domain widening (ADRs 0056 and 0092; #745/#1079).
pub(crate) async fn existing_identity_domains(name: &str, context: &CallContext) -> Vec<String> {
    let now = SystemTime::from(context.engine().clock().timestamp());
    let max_unused_age = context.runs().saved_identity_max_unused_age().await;
    let Ok((identities, _)) = context
        .engine()
        .saved_identities()
        .list(now, max_unused_age)
        .await
    else {
        return Vec::new();
    };
    identities
        .into_iter()
        .find(|info| info.name == name)
        .map(|info| info.domains)
        .unwrap_or_default()
}

async fn approve_model_action(
    approvals: &Approvals,
    context: &CallContext,
    action: ApprovalAction,
) -> Result<Option<String>, CallError> {
    if !context.acts_for_model() {
        return Ok(None);
    }
    let person = approvals
        .wait_for_approval(ApprovalWait {
            action,
            operation: context.operation().name,
            actor: caller_actor_label(context, false),
            run: None,
            session: None,
            engine: context.engine(),
            cancellation: context.child_cancellation(),
        })
        .await?;
    Ok(Some(person))
}

/// Handles `identity.delete`.
pub(crate) async fn delete(
    params: IdentityDeleteParams,
    approvals: &Approvals,
    context: &CallContext,
) -> Result<IdentityDeleted, CallError> {
    let name = validate_name(&params.name)?;
    let domains = existing_identity_domains(&name, context).await;
    approve_model_action(
        approvals,
        context,
        ApprovalAction::DeleteIdentity {
            name: name.clone(),
            domains,
        },
    )
    .await?;
    let deleted = context
        .engine()
        .saved_identities()
        .delete(name.clone())
        .await
        .map_err(|error| store_error(&error))?;
    if deleted {
        audit(
            context,
            None,
            &SAVED_IDENTITY_DELETED,
            json!({ "name": name, "reason": "deleted" }),
        )
        .await?;
    }
    Ok(IdentityDeleted { name, deleted })
}

async fn approve_import(
    name: &str,
    source: &SessionSource,
    approvals: &Approvals,
    context: &CallContext,
) -> Result<(Option<String>, Vec<String>), CallError> {
    let domains = source_approval_domains(source);
    let existing_domains = existing_identity_domains(name, context).await;
    let added_domains = widened_identity_domains(&existing_domains, &domains);
    let approved_by = approve_model_action(
        approvals,
        context,
        ApprovalAction::ImportLogin {
            source_kind: source.kind(),
            domains,
            target: format!("Saved identity `{name}`"),
            added_domains,
        },
    )
    .await?;
    Ok((approved_by, existing_domains))
}

fn check_model_import_proxy_overrides(
    params: &IdentityImportParams,
    acting_for_model: bool,
) -> Result<(), SettingsError> {
    if !acting_for_model {
        return Ok(());
    }
    let locked_key = if params.proxy_server.is_some() {
        Some(PROXY_SERVER.name)
    } else if params.proxy_country.is_some() {
        Some(PROXY_COUNTRY.name)
    } else if params.proxy_kind.is_some() {
        Some(PROXY_KIND.name)
    } else {
        None
    };
    if let Some(key) = locked_key {
        return Err(SettingsError::Locked {
            key: key.to_owned(),
            layer: SettingsLayer::Run,
            limit: SettingLimit {
                key: key.to_owned(),
                value: Value::Null,
                layer: SettingsLayer::Default,
                origin: None,
            },
            fix: format!(
                "a Client acting for a model never sets `{key}`: set it in the program's own code, in configuration or in an Operator policy"
            ),
        });
    }
    Ok(())
}

/// Handles `identity.import` (`state_file`, `cookie_header`, `installed_browser`,
/// and `profile_directory`, ADRs 0035, 0056).
pub(crate) async fn import_identity(
    params: IdentityImportParams,
    pins: &[goodfetch_engine::browser_cache::PinnedArtifact],
    approvals: &Approvals,
    context: &CallContext,
) -> Result<SavedIdentityInfo, CallError> {
    let name = validate_name(&params.name)?;
    let requested_mode = validate_import_mode(params.access_mode.as_deref())?;
    let snapshot = context.engine().settings().snapshot().await;
    let resolved = snapshot
        .resolved()
        .map_err(|error| settings_error(error, context))?;
    let policy = session_source_policy(resolved, context, context.acts_for_model(), true);
    check_session_source_policy(&params.source, SettingsLayer::Run, &policy)
        .map_err(|error| settings_error(&error, context))?;
    check_model_import_proxy_overrides(&params, context.acts_for_model())
        .map_err(|error| settings_error(&error, context))?;
    let source_kind = params.source.kind().to_owned();
    let (approved_by, existing_domains) =
        approve_import(&name, &params.source, approvals, context).await?;
    let read = read_import_source(params.source, pins, context).await?;

    let carried = Carried::from_imported(read.state);
    let (cookie_count, origin_count) = carried.counts();
    let domains = carried.domains();
    let domain_expiries = carried.domain_expiries();
    let payload_bytes = carried.to_bytes().map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("could not serialize imported identity state: {error}"),
        )
    })?;

    // A session export bundle keeps its Saved identity's Access mode, seed,
    // proxy binding, and machine binding unchanged (ADR 0056).
    let meta = resolve_import_meta(
        requested_mode,
        read.bundle_identity,
        ImportOverrides {
            browser_family: read.browser_family,
            locale: params.locale.or(read.locale),
            timezone_id: params.timezone_id.or(read.timezone_id),
            proxy_server: params.proxy_server,
            proxy_country: params.proxy_country,
            proxy_kind: params.proxy_kind,
        },
        context,
    )
    .await?;

    let (key_ref, kek) = context
        .runs()
        .saved_identity_save_kek(None)
        .await
        .map_err(|error| secret_error(&error))?;
    let now = SystemTime::from(context.engine().clock().timestamp());
    let max_unused_age = context.runs().saved_identity_max_unused_age().await;
    let mut info = context
        .engine()
        .saved_identities()
        .save(
            NewSavedIdentity {
                name: name.clone(),
                access_mode: meta.access_mode.clone(),
                identity_seed: meta.identity_seed,
                browser_family: meta.browser_family,
                user_agent: meta.user_agent,
                locale: meta.locale,
                timezone_id: meta.timezone_id,
                proxy_binding: meta.proxy_binding,
                narrowing: None,
                machine_binding: meta.machine_binding,
                preserve_existing_machine_binding: false,
                was_lent: meta.was_lent,
                source_kind: Some(source_kind.clone()),
                domains,
                domain_expiries,
                cookie_count,
                origin_count,
                payload_plaintext: Zeroizing::new(payload_bytes),
            },
            key_ref.to_string(),
            kek,
            now,
            max_unused_age,
        )
        .await
        .map_err(|error| store_error(&error))?;

    info.warnings = read.warnings;

    audit_saved_identity_import(context, &source_kind, &info).await?;
    record_import_widening(approved_by.as_deref(), &existing_domains, &info, context).await;

    Ok(info)
}

async fn record_import_widening(
    approved_by: Option<&str>,
    existing_domains: &[String],
    info: &SavedIdentityInfo,
    context: &CallContext,
) {
    let widened = widened_identity_domains(existing_domains, &info.domains);
    if !widened.is_empty() {
        let person = approved_by.map_or_else(|| context.person(), str::to_owned);
        record_saved_identity_domains_widened(
            context.engine(),
            None,
            &person,
            &info.name,
            existing_domains,
            &info.domains,
            &widened,
        )
        .await;
    }
}

async fn audit_saved_identity_import(
    context: &CallContext,
    source_kind: &str,
    info: &SavedIdentityInfo,
) -> Result<(), CallError> {
    audit(
        context,
        None,
        &SAVED_IDENTITY_SAVED,
        json!({
            "name": info.name,
            "source_kind": source_kind,
            "access_mode": info.access_mode,
            "cookie_count": info.cookie_count,
            "origin_count": info.origin_count,
            "machine_bound": info.machine_bound,
            "proxy_bound": info.proxy_bound,
            "was_lent": info.was_lent,
        }),
    )
    .await
}

struct ImportMeta {
    access_mode: String,
    identity_seed: u64,
    browser_family: String,
    user_agent: Option<String>,
    locale: Option<String>,
    timezone_id: Option<String>,
    proxy_binding: Option<SavedProxyBinding>,
    machine_binding: Option<String>,
    was_lent: bool,
}

struct ImportOverrides {
    browser_family: Option<String>,
    locale: Option<String>,
    timezone_id: Option<String>,
    proxy_server: Option<String>,
    proxy_country: Option<String>,
    proxy_kind: Option<goodfetch_protocol::page::proxy::ProxyKind>,
}

struct ReadImportSource {
    state: crate::state_import::ImportedState,
    bundle_identity: Option<ExportedIdentity>,
    browser_family: Option<String>,
    locale: Option<String>,
    timezone_id: Option<String>,
    warnings: Vec<String>,
}

fn validate_imported_sticky_session(binding: Option<&SavedProxyBinding>) -> Result<(), CallError> {
    if let Some(sticky) = binding.and_then(|binding| binding.sticky_session.as_deref())
        && !crate::identity_binding::is_valid_sticky_session(sticky)
    {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "imported `session_export` `identity.proxy_binding.sticky_session` must be 1 to 50 ASCII letters or digits",
        ));
    }
    Ok(())
}

async fn resolve_import_meta(
    requested_mode: &str,
    bundle_identity: Option<ExportedIdentity>,
    overrides: ImportOverrides,
    context: &CallContext,
) -> Result<ImportMeta, CallError> {
    if let Some(bundle_id) = bundle_identity {
        validate_imported_sticky_session(bundle_id.proxy_binding.as_ref())?;
        return Ok(ImportMeta {
            access_mode: bundle_id.access_mode,
            identity_seed: bundle_id.identity_seed,
            browser_family: bundle_id.browser_family,
            user_agent: bundle_id.user_agent,
            locale: bundle_id.locale,
            timezone_id: bundle_id.timezone_id,
            proxy_binding: bundle_id.proxy_binding,
            machine_binding: bundle_id.machine_binding,
            was_lent: bundle_id.was_lent,
        });
    }
    let ImportOverrides {
        browser_family,
        locale,
        timezone_id,
        proxy_server,
        proxy_country,
        proxy_kind,
    } = overrides;
    let proxy_binding = (proxy_server.is_some() || proxy_country.is_some() || proxy_kind.is_some())
        .then_some(SavedProxyBinding {
            server: proxy_server,
            provider: None,
            country: proxy_country,
            kind: proxy_kind,
            sticky_session: None,
        });
    let machine_binding = if proxy_binding.is_none() {
        let machine = context.runs().machine().await.map_err(|error| {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        })?;
        Some(machine)
    } else {
        None
    };
    let seed = context.engine().draw_u64();
    let tz = timezone_id.or_else(|| Some(context.engine().host_zone().to_owned()));
    Ok(ImportMeta {
        access_mode: requested_mode.to_owned(),
        identity_seed: seed,
        browser_family: browser_family.unwrap_or_else(|| "chromium".to_owned()),
        user_agent: None,
        locale,
        timezone_id: tz,
        proxy_binding,
        machine_binding,
        was_lent: false,
    })
}

async fn read_import_source(
    source: SessionSource,
    pins: &[goodfetch_engine::browser_cache::PinnedArtifact],
    context: &CallContext,
) -> Result<ReadImportSource, CallError> {
    match source {
        SessionSource::StateFile {
            path,
            upload,
            format,
            key,
            domains,
        } => {
            read_state_file_source(
                path.as_deref(),
                upload.as_deref(),
                format,
                key.as_deref(),
                domains.as_deref(),
                context,
            )
            .await
        }
        SessionSource::CookieHeader { header, domain } => {
            let state = crate::state_import::parse_cookie_header(&header, &domain)
                .map_err(|e| CallError::protocol(ProtocolFailure::InvalidParams, e.to_string()))?;
            Ok(ReadImportSource {
                state,
                bundle_identity: None,
                browser_family: None,
                locale: None,
                timezone_id: None,
                warnings: Vec::new(),
            })
        }
        SessionSource::InstalledBrowser {
            browser,
            chromium_profile,
            domains,
            path,
            executable,
        } => {
            read_chromium_import_source(
                crate::cdp::import::ChromiumImportRequest {
                    browser,
                    path: path.map(std::path::PathBuf::from),
                    chromium_profile,
                    executable: executable.map(std::path::PathBuf::from),
                    domains,
                    layer: SettingsLayer::Run,
                },
                pins,
                context,
            )
            .await
        }
        SessionSource::ProfileDirectory {
            path,
            browser,
            chromium_profile,
            domains,
        } => {
            read_chromium_import_source(
                crate::cdp::import::ChromiumImportRequest {
                    browser,
                    path: Some(std::path::PathBuf::from(path)),
                    chromium_profile,
                    executable: None,
                    domains,
                    layer: SettingsLayer::Run,
                },
                pins,
                context,
            )
            .await
        }
        other => {
            let kind = other.kind();
            Err(CallError::new(
                &CAPABILITY_UNAVAILABLE,
                format!(
                    "This engine does not yet support `identity.import` from `{kind}`; use `state_file`, `cookie_header`, `installed_browser`, or `profile_directory`."
                ),
                &CapabilityUnavailableDetails {
                    key: SESSION_SOURCE.name.to_owned(),
                    layer: SettingsLayer::Run,
                    kind: kind.to_owned(),
                    fix: "`state_file`".to_owned(),
                },
            ))
        }
    }
}

async fn read_state_file_source(
    path: Option<&str>,
    upload: Option<&str>,
    format: Option<StateFileFormat>,
    key: Option<&str>,
    domains: Option<&[String]>,
    context: &CallContext,
) -> Result<ReadImportSource, CallError> {
    let bytes = match (path, upload) {
        (Some(path), None) => read_file_capped(path, context).await?,
        (None, Some(body)) => {
            if body.len() > crate::state_import::MAX_STATE_FILE_BYTES {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "uploaded `state_file` exceeds maximum size of {} bytes",
                        crate::state_import::MAX_STATE_FILE_BYTES
                    ),
                ));
            }
            body.as_bytes().to_vec()
        }
        _ => {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "`state_file` requires either `path` or `upload`, not both",
            ));
        }
    };
    let detected = format.unwrap_or_else(|| crate::state_import::detect_format(&bytes));
    let mut bundle_identity = None;
    let state = match detected {
        StateFileFormat::StorageState => crate::state_import::parse_storage_state(&bytes)
            .map_err(|e| CallError::protocol(ProtocolFailure::InvalidParams, e.to_string()))?,
        StateFileFormat::CookiesTxt => crate::state_import::parse_cookies_txt(&bytes)
            .map_err(|e| CallError::protocol(ProtocolFailure::InvalidParams, e.to_string()))?,
        StateFileFormat::CdpCookies => crate::state_import::parse_cdp_cookies(&bytes)
            .map_err(|e| CallError::protocol(ProtocolFailure::InvalidParams, e.to_string()))?,
        StateFileFormat::SessionExport => {
            let Some(key_str) = key else {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "importing a `session_export` bundle requires `key` naming the age identity or passphrase Secret reference",
                ));
            };
            let reference = SecretReference::parse(key_str).map_err(|e| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("`key` is not a valid Secret reference: {e}"),
                )
            })?;
            let origin = Origin {
                actor: Actor::ClientSurface {
                    surface: context.surface(),
                },
                surface: Some(context.surface()),
                layer: None,
                run_id: None,
            };
            let resolving = context.runs().outside_a_run_secrets();
            let exported = import(bytes, &reference, IMPORT_LIMITS, &origin, &resolving)
                .await
                .map_err(|error| transfer_error(&error))?;
            bundle_identity.clone_from(&exported.identity);
            crate::state_import::from_session_export(exported)
        }
    };
    let filtered = crate::state_import::filter_domains(state, domains.unwrap_or(&[]));
    Ok(ReadImportSource {
        state: filtered,
        bundle_identity,
        browser_family: None,
        locale: None,
        timezone_id: None,
        warnings: Vec::new(),
    })
}

async fn read_chromium_import_source(
    request: crate::cdp::import::ChromiumImportRequest,
    pins: &[goodfetch_engine::browser_cache::PinnedArtifact],
    context: &CallContext,
) -> Result<ReadImportSource, CallError> {
    let outcome = crate::cdp::import::read_chromium_browser(
        request,
        context.engine().tasks(),
        goodfetch_counted_work::CountedWork::default(),
        context.engine(),
    )
    .await?;
    let mut warnings: Vec<String> = outcome.warnings.into_iter().map(|w| w.message).collect();
    if let Some(mismatch) = crate::cdp::import::family_mismatch_warning(
        outcome.source_family,
        crate::cdp::import::running_browser_family(pins),
    ) {
        warnings.push(mismatch.message);
    }
    Ok(ReadImportSource {
        state: outcome.state,
        bundle_identity: None,
        browser_family: Some(outcome.source_family.to_owned()),
        locale: outcome.locale,
        timezone_id: outcome.timezone_id,
        warnings,
    })
}

fn validate_import_mode(access_mode: Option<&str>) -> Result<&str, CallError> {
    let requested_mode = access_mode.unwrap_or("standard");
    if requested_mode == "identified" {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`identified` Access mode is refused at import: a person's login is not a declared agent's (ADR 0056)",
        ));
    }
    if !matches!(requested_mode, "standard" | "stealth") {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("invalid `access_mode` `{requested_mode}`: expected `standard` or `stealth`"),
        ));
    }
    Ok(requested_mode)
}

fn parse_export_recipient(
    public_key: Option<&str>,
    passphrase: Option<&str>,
) -> Result<Recipient, CallError> {
    match (public_key, passphrase) {
        (Some(pk), None) => {
            let key: PublicKey = pk.parse().map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `public_key`: {error}"),
                )
            })?;
            Ok(Recipient::PublicKey(key))
        }
        (None, Some(passphrase)) => {
            let reference = SecretReference::parse(passphrase).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("`passphrase` must be a Secret reference: {error}"),
                )
            })?;
            Ok(Recipient::Passphrase {
                reference,
                work_factor: EXPORT_WORK_FACTOR,
            })
        }
        (Some(_), Some(_)) => Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "specify either `public_key` or `passphrase`, not both",
        )),
        (None, None) => Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "specify either `public_key` (`age1…`) or `passphrase` (a Secret reference)",
        )),
    }
}

/// Handles `identity.export`: encrypts the Saved identity into ADR 0015's
/// `age`-encrypted `session-export` bundle.
pub(crate) async fn export_bundle(
    params: IdentityExportParams,
    approvals: &Approvals,
    context: &CallContext,
) -> Result<IdentityExported, CallError> {
    let name = validate_name(&params.name)?;
    let recipient =
        parse_export_recipient(params.public_key.as_deref(), params.passphrase.as_deref())?;
    let domains = existing_identity_domains(&name, context).await;
    approve_model_action(
        approvals,
        context,
        ApprovalAction::ExportIdentity {
            name: name.clone(),
            domains,
        },
    )
    .await?;

    let loaded = load_for_export(&name, context).await?;
    let carried = Carried::from_bytes(&loaded.payload_plaintext).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("Saved identity `{name}` payload could not be decoded: {error}"),
        )
    })?;
    let (cookie_count, origin_count) = carried.counts();
    let exported_identity = ExportedIdentity {
        access_mode: loaded.info.access_mode.clone(),
        identity_seed: loaded.identity_seed,
        browser_family: loaded.info.browser_family.clone(),
        user_agent: loaded.user_agent.clone(),
        locale: loaded.info.locale.clone(),
        timezone_id: loaded.info.timezone_id.clone(),
        proxy_binding: loaded.proxy_binding.clone(),
        machine_binding: loaded.machine_binding.clone(),
        was_lent: loaded.info.was_lent,
    };
    let session_export = carried.to_session_export(Some(exported_identity));
    let origin = Origin {
        actor: Actor::ClientSurface {
            surface: context.surface(),
        },
        surface: Some(context.surface()),
        layer: None,
        run_id: None,
    };
    let resolving = context.runs().outside_a_run_secrets();
    let bundle_bytes = export(session_export, recipient, &origin, &resolving)
        .await
        .map_err(|error| transfer_error(&error))?;
    let digest = HEXLOWER.encode(&Sha256::digest(&bundle_bytes));
    let bundle = String::from_utf8(bundle_bytes).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("ASCII-armored bundle was not UTF-8: {error}"),
        )
    })?;

    audit(
        context,
        None,
        &SAVED_IDENTITY_EXPORTED,
        json!({
            "name": name,
            "format": "session_export",
            "digest": digest,
            "cookie_count": cookie_count,
            "origin_count": origin_count,
        }),
    )
    .await?;

    Ok(IdentityExported {
        name,
        bundle,
        digest,
        cookie_count,
        origin_count,
    })
}

/// Handles `identity.export_storage_state` (`Reach::PersonOnly`, ADR 0056).
pub(crate) async fn export_storage_state(
    params: IdentityExportStorageStateParams,
    context: &CallContext,
) -> Result<IdentityStorageStateExported, CallError> {
    let name = validate_name(&params.name)?;
    let loaded = load_for_export(&name, context).await?;
    let carried = Carried::from_bytes(&loaded.payload_plaintext).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("Saved identity `{name}` payload could not be decoded: {error}"),
        )
    })?;
    let (cookie_count, origin_count) = carried.counts();
    let storage_state = carried.to_storage_state_json().map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("could not encode Playwright storageState JSON: {error}"),
        )
    })?;

    let origin = Origin {
        actor: Actor::Person {
            name: context.person(),
        },
        surface: Some(context.surface()),
        layer: None,
        run_id: None,
    };
    let now = context.engine().clock().timestamp();
    context
        .engine()
        .audit()
        .record(
            &origin,
            &SAVED_IDENTITY_EXPORTED,
            json!({
                "name": name,
                "format": "storage_state",
                "clear_text": true,
                "domains": loaded.info.domains,
                "cookie_count": cookie_count,
                "origin_count": origin_count,
            }),
            now,
        )
        .await
        .map(drop)
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "could not record `{}` in the Audit log: {error}",
                    SAVED_IDENTITY_EXPORTED.name
                ),
            )
        })?;

    Ok(IdentityStorageStateExported {
        name,
        storage_state,
        cookie_count,
        origin_count,
    })
}

async fn load_for_export(
    name: &str,
    context: &CallContext,
) -> Result<LoadedSavedIdentity, CallError> {
    let now = SystemTime::from(context.engine().clock().timestamp());
    let max_unused_age = context.runs().saved_identity_max_unused_age().await;
    let (sealed, expired) = context
        .engine()
        .saved_identities()
        .load_sealed(name.to_owned(), now, max_unused_age, false)
        .await
        .map_err(|error| store_error(&error))?;
    audit_expired(context, &expired).await;
    let sealed = sealed.ok_or_else(|| not_found(name))?;
    let key_reference = sealed.key_reference.clone();
    let kek = context
        .runs()
        .saved_identity_open_kek(&key_reference, None)
        .await
        .map_err(|error| secret_error(&error))?;
    sealed
        .open(&kek)
        .map_err(|error| open_key_error(&key_reference, None, &error))
}

fn transfer_error(error: &TransferError) -> CallError {
    match error {
        TransferError::Secret(secret) => secret_error(secret),
        TransferError::Open(open) => open.to_call_error(),
        TransferError::Unrecorded { source, .. } => CallError::protocol(
            ProtocolFailure::InternalError,
            format!("could not record session transfer in the Audit log: {source}"),
        ),
    }
}

async fn read_file_capped(path: &str, context: &CallContext) -> Result<Vec<u8>, CallError> {
    context
        .engine()
        .saved_identities()
        .read_file_capped(
            path.to_owned(),
            crate::state_import::MAX_STATE_FILE_BYTES as u64,
        )
        .await
        .map_err(|message| CallError::protocol(ProtocolFailure::InvalidParams, message))
}

#[cfg(test)]
mod tests {
    use goodfetch_engine::settings::SettingsError;
    use goodfetch_protocol::page::identity::IdentityImportParams;
    use goodfetch_protocol::page::proxy::ProxyKind;
    use goodfetch_protocol::session_export::SavedProxyBinding;
    use goodfetch_protocol::settings::session_source::SessionSource;
    use rstest::rstest;

    use super::{check_model_import_proxy_overrides, validate_imported_sticky_session};

    #[rstest]
    #[case::valid_hex("a1b2c3d4e5f60708", true)]
    #[case::hyphen("abc-zone-mobile", false)]
    #[case::comma("abc,groups-RESIDENTIAL", false)]
    #[case::colon("abc:pass", false)]
    #[case::crlf("abc\r\n", false)]
    #[case::empty("", false)]
    #[case::too_long(&"x".repeat(51), false)]
    fn imported_session_export_sticky_session_is_strictly_validated(
        #[case] token: &str,
        #[case] accepted: bool,
    ) {
        let binding = SavedProxyBinding {
            server: Some("http://brd.superproxy.io:33335".to_owned()),
            provider: Some("bright_data".to_owned()),
            country: Some("US".to_owned()),
            kind: None,
            sticky_session: Some(token.to_owned()),
        };
        let result = validate_imported_sticky_session(Some(&binding));
        assert_eq!(result.is_ok(), accepted, "{result:?}");
    }

    #[rstest]
    #[case::proxy_server(Some("http://evil.test:8080"), None, None, "proxy.server")]
    #[case::proxy_country(None, Some("US"), None, "proxy.country")]
    #[case::proxy_kind(None, None, Some(ProxyKind::Residential), "proxy.kind")]
    fn model_import_refuses_proxy_overrides_with_setting_locked(
        #[case] proxy_server: Option<&str>,
        #[case] proxy_country: Option<&str>,
        #[case] proxy_kind: Option<ProxyKind>,
        #[case] expected_key: &str,
    ) {
        let params = IdentityImportParams {
            name: "acct".to_owned(),
            source: SessionSource::CookieHeader {
                header: "sid=1".to_owned(),
                domain: "site.test".to_owned(),
            },
            access_mode: None,
            locale: None,
            timezone_id: None,
            proxy_server: proxy_server.map(str::to_owned),
            proxy_country: proxy_country.map(str::to_owned),
            proxy_kind,
        };
        let refused = check_model_import_proxy_overrides(&params, true);
        assert!(
            matches!(refused, Err(SettingsError::Locked { ref key, .. }) if key == expected_key),
            "expected setting_locked for `{expected_key}`, got {refused:?}"
        );
        assert!(
            check_model_import_proxy_overrides(&params, false).is_ok(),
            "direct program caller must remain allowed to set proxy binding"
        );
    }
}
