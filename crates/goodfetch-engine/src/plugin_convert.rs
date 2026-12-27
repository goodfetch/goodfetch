//! Offline `document.convert` execution via a confined process Extractor
//! Plugin selected by content type (ADRs 0033 and 0119; spec #4755, #4860).
//!
//! Verifies the selected Extractor, declared content type, Plugin index
//! revocations, Operator admission and permissions, full host confinement
//! (never reduced or unconfined, never substituting a same-name SDK handler),
//! and zero-network isolation before handing over any bytes.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use goodfetch_protocol::connection::{CancelledBy, cancelled_call};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertParams, ConvertResult, ConvertUnsupportedReason,
};
use goodfetch_protocol::page::Metadata;
use goodfetch_protocol::plugin::NetworkLevel;
use goodfetch_protocol::plugin::approvals::{Origin, Permission};
use goodfetch_protocol::plugin::extractor::{ExtractContentParams, ExtractContentResult};
use goodfetch_protocol::run::PluginConfinement;
use goodfetch_protocol::settings::TIMEOUT_PLUGIN;
use serde_json::Map;
use url::Url;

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

/// Validated inputs for attempting offline conversion through a content-type
/// Extractor Plugin.
pub struct OfflineConvertRequest<'a> {
    /// Lowercased `type/subtype` MIME essence of the input bytes.
    pub essence: &'a str,
    /// Whether `essence` has a built-in offline reader (HTML/XHTML or any
    /// built-in document family in `goodfetch_extractor`), used to preserve
    /// the zero-scan fast path and enforce `ExtractorConflict` on implicit
    /// Plugin claims.
    pub is_builtin: bool,
    /// Length of the decoded raw bytes.
    pub raw_bytes_length: u64,
    /// Original `document.convert` parameters.
    pub params: &'a ConvertParams,
}

/// Attempts offline conversion using an installed, confined process Extractor
/// Plugin matching `request.essence` (or explicitly named by
/// `request.params.extractor`).
///
/// Returns:
/// - `Ok(None)` when no Extractor was explicitly requested and none matched
///   `request.essence` (preserving the built-in HTML/PDF conversion path with
///   zero `F1.file_opens` when no Plugins are configured).
/// - `Ok(Some(ConvertResult))` when a confined process Extractor Plugin ran
///   offline and produced the requested formats.
/// - `Err(CallError)` on any refusal (absent/incompatible/conflicting type,
///   same-name SDK handler, missing or reduced confinement, Operator policy or
///   permission refusal, incompatible formats, cancellation, or handler error).
///
/// # Errors
///
/// Protocol `CallError` for every refusal, confinement, cancellation, timeout,
/// or Plugin execution failure.
///
/// # Cancel safety
///
/// Dropping the future cancels the task's child [`TaskOwner`], tearing down
/// any started Plugin instance and its temporary directory.
pub async fn try_convert_with_plugin(
    context: &CallContext,
    resolved: Option<&Resolved>,
    request: OfflineConvertRequest<'_>,
) -> Result<Option<ConvertResult>, CallError> {
    let engine = context.engine();
    let Some(installed) = prepare::select_offline_extractor(
        engine.owner(),
        engine.home().plugins(),
        Some(context.sdk_handlers()),
        resolved,
        request.essence,
        request.params.extractor.as_deref(),
        request.is_builtin,
    )
    .await?
    else {
        return Ok(None);
    };

    let (parsed_base_url, formats) = validate_convert_request(request.essence, request.params)?;
    if context.is_cancelled() {
        return Err(cancelled());
    }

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
        request.essence,
        resolved,
        effective_settings,
    )
    .await?;

    if context.is_cancelled() {
        cleanup_offline_folder(engine, prepared.setup.launch.folder).await;
        drop(prepared.held_artifacts);
        return Err(cancelled());
    }

    let result = run_offline_extractor(
        context,
        effective_settings,
        prepared,
        parsed_base_url.as_ref(),
        &request,
    )
    .await?;

    Ok(Some(build_convert_result(
        request.essence,
        parsed_base_url.map(String::from),
        formats,
        request.raw_bytes_length,
        result,
    )))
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

async fn run_offline_extractor(
    context: &CallContext,
    resolved: &Resolved,
    prepared: PreparedOfflinePlugin,
    parsed_base_url: Option<&Url>,
    request: &OfflineConvertRequest<'_>,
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
    let params = ExtractContentParams {
        url: parsed_base_url.map_or_else(String::new, |url| url.as_str().to_owned()),
        html: String::new(),
        handler: None,
        content_type: Some(request.essence.to_owned()),
        bytes: Some(request.params.bytes.clone()),
        filename: request.params.filename.clone(),
    };

    let outcome = ExtractorDriver::new(&extractor, &accounts, &clock, &deadline)
        .with_counted_work(engine.counted_work())
        .with_forbid_network_callbacks(true)
        .with_cancel(context.child_cancellation())
        .content_for_params(params)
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

fn validate_convert_request(
    essence: &str,
    params: &ConvertParams,
) -> Result<(Option<Url>, ConvertFormats), CallError> {
    let parsed_base_url = match params.base_url.as_deref() {
        Some(raw) => Some(Url::parse(raw).map_err(|error| {
            extractor_unsupported(
                Some(essence),
                ConvertUnsupportedReason::InvalidBaseUrl,
                format!(
                    "`{raw}` is not a valid absolute URL ({error}); pass an absolute URL such as `https://example.com/page` or omit `base_url`."
                ),
            )
        })?),
        None => None,
    };

    let formats = match params.formats {
        Some(formats) if !formats.is_empty() => formats,
        _ if !params.fields.is_empty() => ConvertFormats::default(),
        _ => ConvertFormats {
            markdown: Some(true),
            ..ConvertFormats::default()
        },
    };

    if formats.ocr == Some(true) {
        return Err(extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::OcrAssetsUnavailable,
            "Local OCR is not available for Extractor Plugin conversion; omit `ocr`.".to_owned(),
        ));
    }

    if !params.fields.is_empty()
        || formats.html.is_some()
        || formats.links == Some(true)
        || formats.images == Some(true)
        || formats.tables == Some(true)
        || formats.contacts == Some(true)
        || formats.per_page_markdown == Some(true)
        || formats.layout == Some(true)
    {
        return Err(extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::IncompatibleFormats,
            format!(
                "Extractor Plugin conversion for `{essence}` supports `markdown`, `text`, and `metadata`; omit HTML-only or paginated formats and `fields`."
            ),
        ));
    }

    Ok((parsed_base_url, formats))
}

fn build_convert_result(
    essence: &str,
    base_url: Option<String>,
    formats: ConvertFormats,
    raw_bytes_length: u64,
    result: ExtractContentResult,
) -> ConvertResult {
    let metadata = (formats.metadata == Some(true)).then(|| Metadata {
        title: result.title,
        meta: result.metadata,
        ..Metadata::default()
    });
    ConvertResult {
        content_type: essence.to_owned(),
        encoding: None,
        encoding_source: None,
        base_url,
        main_content: None,
        markdown: (formats.markdown == Some(true)).then_some(result.markdown),
        text: (formats.text == Some(true)).then_some(result.text),
        html: None,
        links: None,
        images: None,
        tables: None,
        metadata,
        contacts: None,
        fields: Map::new(),
        text_status: None,
        pages: None,
        omissions: Vec::new(),
        raw_bytes_length,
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

/// Maps an [`ExtractContentResult`] from a process Extractor Plugin into a
/// [`BTreeMap`] of metadata fields (kept for unit verification).
#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn validate_convert_request_accepts_markdown_text_and_metadata_only() {
        let ok_params = ConvertParams {
            bytes: String::new(),
            content_type: Some("application/x-custom".to_owned()),
            filename: None,
            encoding: None,
            base_url: Some("https://example.test/doc".to_owned()),
            formats: Some(ConvertFormats {
                markdown: Some(true),
                text: Some(true),
                metadata: Some(true),
                ..ConvertFormats::default()
            }),
            fields: BTreeMap::new(),
            max_bytes: None,
            extractor: Some("custom-ext".to_owned()),
        };
        let (url, formats) =
            validate_convert_request("application/x-custom", &ok_params).expect("valid formats");
        assert_eq!(
            url.as_ref().map(Url::as_str),
            Some("https://example.test/doc")
        );
        assert_eq!(formats.markdown, Some(true));
        assert_eq!(formats.text, Some(true));
        assert_eq!(formats.metadata, Some(true));

        let bad_params = ConvertParams {
            formats: Some(ConvertFormats {
                links: Some(true),
                ..ConvertFormats::default()
            }),
            ..ok_params
        };
        let err = validate_convert_request("application/x-custom", &bad_params)
            .expect_err("links unsupported for Extractor Plugin");
        assert_eq!(err.code(), "convert_format_unsupported");
        assert_eq!(
            err.details()
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str()),
            Some("incompatible_formats")
        );
    }
}
