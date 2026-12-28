//! Offline `document.convert` execution primitives via a confined process
//! Extractor Plugin selected by content type (ADRs 0033, 0087, and 0119;
//! spec #4755, #4860, #5152).
//!
//! Splits selection ([`select_offline_extractor`]) from execution
//! ([`run_offline_extractor`]) so callers validate `base_url`, formats, and
//! fields via `goodfetch-extractor` before preparing or starting any Plugin
//! process, while keeping `PluginInstance`, `prepare`, `admitted`, `set_up`,
//! and `PluginFetch::offline_conversion` crate-private and keeping
//! `goodfetch-engine` decoupled from `goodfetch-extractor` (ADR 0087).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use goodfetch_protocol::connection::{CancelledBy, cancelled_call};
use goodfetch_protocol::convert::ConvertUnsupportedReason;
use goodfetch_protocol::plugin::NetworkLevel;
use goodfetch_protocol::plugin::approvals::{Origin, Permission};
use goodfetch_protocol::plugin::extractor::ExtractContentResult;
use goodfetch_protocol::run::PluginConfinement;
use goodfetch_protocol::settings::TIMEOUT_PLUGIN;

use crate::call_error::CallError;
use crate::composition::CallContext;
use crate::deadline::Deadline;
use crate::engine_context::EngineContext;
use crate::plugin_gate::{PluginFetch, permission_denied};
use crate::plugin_host::instance::{self, InstanceHooks, PluginInstance, Scope};
use crate::plugin_host::settings::{self as plugin_settings, EnvironmentError, PluginSettings};
use crate::plugin_kinds::content_type_extractor::extractor_unsupported;
use crate::plugin_kinds::extractor::{ExtractorDriver, ProcessExtractor, unavailable};
use crate::plugin_kinds::prepare::{self, ConfinementPolicy, HeldPluginArtifacts, Installed};
use crate::plugin_kinds::run_plugins::{SetUp, StartError, admitted, set_up};
use crate::plugin_kinds::{Accounts, PluginCall};
use crate::settings::{Layers, Resolved, resolve};
use crate::tasks::TaskOwner;

/// Validated document payload handed to an already-selected offline process
/// Extractor Plugin via [`run_offline_extractor`].
pub struct OfflineDocument<'a> {
    /// Lowercased `type/subtype` MIME essence of the decoded input bytes.
    pub essence: &'a str,
    /// Decoded raw document bytes (Base64-encoded by
    /// [`ExtractorDriver::content_for_document`]).
    pub bytes: &'a [u8],
    /// Optional validated absolute base URL passed as the Extractor's `url`.
    pub base_url: Option<&'a str>,
    /// Optional caller-supplied filename hint.
    pub filename: Option<&'a str>,
}

/// Selects an installed, confined process Extractor Plugin matching `essence`
/// (or explicitly named by `explicit_extractor`) without preparing or starting
/// any Plugin process.
///
/// Returns `Ok(None)` when no Extractor was explicitly requested and none
/// matched `essence` (preserving the built-in conversion fast path with zero
/// `F1.file_opens` when no Plugins are configured).
///
/// # Errors
///
/// Protocol [`CallError`] for absent/incompatible/conflicting content-type
/// claims, same-name SDK handler non-substitution, or an unknown explicitly
/// requested Extractor.
///
/// # Cancel safety
///
/// Cancel-safe: dropping the future abandons awaiting the read-only Plugin
/// store scan without starting any Plugin process, creating files, or mutating
/// any state; any already-dispatched blocking scan runs to completion and its
/// result is discarded.
pub async fn select_offline_extractor(
    context: &CallContext,
    resolved: Option<&Resolved>,
    essence: &str,
    explicit_extractor: Option<&str>,
    is_builtin: bool,
) -> Result<Option<Installed>, CallError> {
    let engine = context.engine();
    prepare::select_offline_extractor(
        engine.owner(),
        engine.home().plugins(),
        Some(context.sdk_handlers()),
        resolved,
        essence,
        explicit_extractor,
        is_builtin,
    )
    .await
}

/// Runs a previously selected offline process Extractor Plugin (`installed`)
/// against `document`, verifying `network_level: none`, Plugin index
/// revocations, Operator admission and permissions, full host confinement, and
/// invoking [`ExtractorDriver::content_for_document`] with outbound network
/// call backs unconditionally forbidden.
///
/// Callers must validate `base_url`, formats, and `fields` via
/// `goodfetch-extractor` before invoking this function so invalid requests
/// refuse without Plugin startup overhead.
///
/// # Errors
///
/// Protocol [`CallError`] for policy/permission/confinement refusals,
/// cancellation, timeout, or Plugin execution failure.
///
/// # Cancel safety
///
/// Dropping the future cancels the task's child [`TaskOwner`], tearing down
/// any started Plugin instance and its temporary directory.
pub async fn run_offline_extractor(
    context: &CallContext,
    resolved: Option<&Resolved>,
    installed: Installed,
    document: OfflineDocument<'_>,
) -> Result<ExtractContentResult, CallError> {
    if context.is_cancelled() {
        return Err(cancelled());
    }

    let engine = context.engine();
    let defaults;
    let effective_settings = if let Some(settings) = resolved {
        settings
    } else {
        let product = context.identity().product;
        defaults = resolve(&Layers::default(), product, product)
            .expect("invariant: built-in defaults resolve");
        &defaults
    };

    let prepared = prepare_offline_plugin(
        engine,
        installed,
        document.essence,
        resolved,
        effective_settings,
    )
    .await?;

    if context.is_cancelled() {
        cleanup_offline_folder(engine, prepared.setup.launch.folder).await;
        drop(prepared.held_artifacts);
        return Err(cancelled());
    }

    execute_offline_extractor(context, effective_settings, prepared, document).await
}

struct PreparedOfflinePlugin {
    name: String,
    setup: SetUp,
    fetch: PluginFetch,
    held_artifacts: HeldPluginArtifacts,
}

async fn cleanup_offline_folder(engine: &EngineContext, folder: PathBuf) {
    engine
        .owner()
        .blocking(move || remove_offline_folder(&folder))
        .await;
}

#[expect(
    clippy::disallowed_methods,
    reason = "called on the tasks module's blocking policy, never on an async worker"
)]
fn remove_offline_folder(folder: &Path) {
    let _ = std::fs::remove_dir_all(folder);
}

async fn verify_offline_policy(
    engine: &EngineContext,
    installed: &Installed,
    name: &str,
    essence: &str,
    resolved: &Resolved,
) -> Result<(), CallError> {
    if installed.manifest.network_level != NetworkLevel::None {
        return Err(extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::ExtractorUnconfined,
            format!(
                "Extractor Plugin `{name}` declares network level `{}`, which is refused for offline conversion; offline conversion requires `network_level: none`.",
                installed.manifest.network_level.as_str()
            ),
        ));
    }

    let (origin, _) = prepare::check_index_at(
        engine.home().plugin_index(),
        prepare::IndexCheck {
            owner: engine.owner(),
            audit: Some(engine.audit()),
            run_id: None,
            now: engine.clock().timestamp(),
            name,
            digest: installed.digest.as_deref(),
            signer: installed.signer.as_ref(),
        },
        &unavailable,
    )
    .await?;
    let entry = admitted(origin, resolved, name, installed, &unavailable).map_err(start_error)?;

    if origin != Origin::FirstParty {
        for permission in Permission::needed_by(&installed.manifest) {
            if !entry.approved.covers(&permission) {
                return Err(permission_denied(name, permission));
            }
        }
    }

    if engine.places().is_none() {
        return Err(extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::ExtractorUnconfined,
            format!(
                "Cannot verify confinement for offline Extractor Plugin `{name}` because the engine environment has no home folder."
            ),
        ));
    }
    let reduced_prefix =
        format!("Offline conversion refuses reduced confinement for Extractor Plugin `{name}`");
    prepare::verify_confinement(
        engine.owner(),
        engine.sandbox_probe(),
        NetworkLevel::None,
        name,
        ConfinementPolicy::FullOnly {
            content_type: Some(essence),
            reduced_allowed: entry.reduced_confinement,
            reduced_message_prefix: &reduced_prefix,
        },
    )
    .await?;
    Ok(())
}

async fn prepare_offline_plugin(
    engine: &EngineContext,
    installed: Installed,
    essence: &str,
    explicit_settings: Option<&Resolved>,
    resolved: &Resolved,
) -> Result<PreparedOfflinePlugin, CallError> {
    let name = installed.manifest.name.clone();
    verify_offline_policy(engine, &installed, &name, essence, resolved).await?;

    let (given, layer) = plugin_settings::given(explicit_settings, &name);
    let checked_settings = PluginSettings::checked(&name, &installed.manifest, given, layer)
        .map_err(CallError::from)?;
    let environment = checked_settings
        .offline_environment(&installed.manifest)
        .map_err(|error| map_offline_env_error(&name, essence, error))?;

    let fetch = PluginFetch::offline_conversion(
        resolved,
        engine.clock(),
        engine.blocking_threads(),
    )
    .map_err(|error| {
        tracing::warn!(plugin = %name, %error, "offline Plugin fetch gate could not be built");
        unavailable(&name)
    })?;

    let launch_deps = prepare::resolve_offline_launch_deps(
        prepare::OfflineLaunchRequest {
            owner: engine.owner(),
            home_root: engine.home().root(),
            browsers_path: engine.home().browsers_path(),
            plugins_dir: engine.home().plugins(),
            probe: engine.sandbox_probe(),
            shim: engine.plugin_shim(),
            resolved,
            now: engine.clock().timestamp(),
            name: &name,
            runtime: &installed.manifest.runtime,
        },
        &unavailable,
    )
    .await?;

    let places = engine.places().cloned();
    let cache_root = launch_deps.cache_root;
    let launcher = launch_deps.launcher;
    let is_helper = launch_deps.is_helper;
    let resolved_runtime = launch_deps.resolved_runtime;
    let folder = engine
        .home()
        .plugin_instances()
        .join(format!("convert-{:016x}-{name}", engine.draw_u64()));

    let setup = engine
        .owner()
        .blocking(move || {
            set_up(
                installed,
                environment,
                resolved_runtime,
                &folder,
                places.as_deref(),
                &cache_root,
                launcher,
                is_helper,
                false,
            )
        })
        .await
        .map_err(|reason| {
            tracing::warn!(plugin = %name, %reason, "offline Extractor Plugin setup failed");
            unavailable(&name)
        })?;

    Ok(PreparedOfflinePlugin {
        name,
        setup,
        fetch,
        held_artifacts: launch_deps.held_artifacts,
    })
}

async fn execute_offline_extractor(
    context: &CallContext,
    resolved: &Resolved,
    prepared: PreparedOfflinePlugin,
    document: OfflineDocument<'_>,
) -> Result<ExtractContentResult, CallError> {
    let engine = context.engine();
    let clock = engine.clock();
    let task_owner = Arc::new(engine.owner().child());
    let cancel_on_drop = CancelOnDrop(Arc::clone(&task_owner));

    let instance = PluginInstance::start_with(
        &task_owner,
        instance::Plugin {
            launcher: prepared.setup.launcher,
            launcher_env: prepared.setup.launcher_env,
            launch: prepared.setup.launch,
            manifest: prepared.setup.manifest,
            product: context.identity().product,
            fetch: Arc::new(prepared.fetch),
            clock,
            spend: None,
        },
        Scope::Task(None),
        InstanceHooks {
            audit: Some(engine.audit().clone()),
            governor: Some(engine.governor().clone()),
            ..InstanceHooks::default()
        },
    );

    let extractor = ProcessExtractor::new(prepared.name, instance.clone())
        .with_confinement(PluginConfinement::Full);
    let deadline = Deadline::of_resolved(Some(resolved), &TIMEOUT_PLUGIN);
    let accounts = OfflineConvertAccounts;

    let outcome = ExtractorDriver::new(&extractor, &accounts, &clock, &deadline)
        .with_counted_work(engine.counted_work())
        .with_cancel(context.child_cancellation())
        .content_for_document(
            document.base_url.unwrap_or(""),
            document.essence,
            document.bytes,
            document.filename,
        )
        .await;

    instance.stop().await;
    task_owner.stop().await;
    drop(cancel_on_drop);
    drop(prepared.held_artifacts);

    match outcome {
        Ok(result) => {
            if context.is_cancelled() {
                Err(cancelled())
            } else {
                Ok(result)
            }
        }
        Err(failure) => {
            let error = failure.into_error();
            if context.is_cancelled()
                && error.code() != goodfetch_protocol::connection::CALL_CANCELLED.name
            {
                Err(cancelled())
            } else {
                Err(error)
            }
        }
    }
}

fn map_offline_env_error(name: &str, essence: &str, error: EnvironmentError) -> CallError {
    match error {
        EnvironmentError::Denied(permission) => permission_denied(name, permission),
        EnvironmentError::Ungranted { variable, field } => extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::ExtractorUnconfined,
            format!(
                "Offline conversion cannot supply secret field `{field}` for `{variable}` to Extractor Plugin `{name}`."
            ),
        ),
        EnvironmentError::Secret(error) => {
            tracing::warn!(plugin = name, %error, "offline Extractor Plugin secret failed");
            unavailable(name)
        }
    }
}

fn start_error(error: StartError) -> CallError {
    match error {
        StartError::Refused(call_error) => call_error,
        StartError::Secret(secret_error) => CallError::protocol(
            goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
            secret_error.to_string(),
        ),
    }
}

fn cancelled() -> CallError {
    CallError::from_wire(cancelled_call(
        CancelledBy::Client,
        "`document.convert` was cancelled.",
    ))
}

struct CancelOnDrop(Arc<TaskOwner>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// No-op [`Accounts`] for stateless offline `document.convert` calls that own
/// no Run, Usage ledger charge, or Run trace.
struct OfflineConvertAccounts;

impl Accounts for OfflineConvertAccounts {
    fn call_starts<'call>(
        &'call self,
        _call: &'call PluginCall<'call>,
    ) -> BoxFuture<'call, Result<(), CallError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn call_ended<'call>(
        &'call self,
        _call: &'call PluginCall<'call>,
    ) -> BoxFuture<'call, Result<(), CallError>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::plugin::approvals::Permission;

    use super::*;

    #[test]
    fn map_offline_env_error_preserves_permission_and_unconfined_codes() {
        let denied = map_offline_env_error(
            "custom-ext",
            "application/x-custom",
            EnvironmentError::Denied(Permission::Secret {
                reference: "env:API_KEY".to_owned(),
            }),
        );
        assert_eq!(denied.code(), "plugin_permission_denied");

        let ungranted = map_offline_env_error(
            "custom-ext",
            "application/x-custom",
            EnvironmentError::Ungranted {
                variable: "API_KEY".to_owned(),
                field: "token".to_owned(),
            },
        );
        assert_eq!(ungranted.code(), "convert_format_unsupported");
        assert_eq!(
            ungranted
                .details()
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str()),
            Some("extractor_unconfined")
        );
    }
}
