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
use goodfetch_protocol::plugin::approvals::{Origin, Permission};
use goodfetch_protocol::plugin::extractor::{
    EXTRACTOR, ExtractContentParams, ExtractContentResult,
};
use goodfetch_protocol::plugin::{NetworkLevel, Runtime};
use goodfetch_protocol::run::PluginConfinement;
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_PLUGIN};
use serde_json::Map;
use url::Url;

use crate::browser_cache::{BrowserCache, CacheLocation, HeldArtifact, VerifyMode};
use crate::call_error::CallError;
use crate::composition::CallContext;
use crate::deadline::Deadline;
use crate::engine_context::EngineContext;
use crate::plugin_gate::{PluginFetch, permission_denied};
use crate::plugin_host::instance::{self, InstanceHooks, PluginInstance, Scope};
use crate::plugin_host::settings::{self as plugin_settings, EnvironmentError, PluginSettings};
use crate::plugin_index::{self, LoadRefusal, PluginIndexStore};
use crate::plugin_kinds::content_type_extractor::{
    SelectedExtractor, extractor_unsupported, select_for_content_type,
    settings_has_configured_plugins,
};
use crate::plugin_kinds::extractor::{ExtractorDriver, ProcessExtractor, unavailable};
use crate::plugin_kinds::run_plugins::{SetUp, StartError, admitted, set_up};
use crate::plugin_kinds::{Accounts, PluginCall};
use crate::plugin_runtime::{self, RuntimeCatalog};
use crate::plugin_store::{Installed, PluginStore};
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
    /// Validated standard Base64 encoding of the raw input bytes.
    pub base64_bytes: &'a str,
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
    let plugins_configured = settings_has_configured_plugins(resolved);
    let is_builtin = request.is_builtin;
    if request.params.extractor.is_none() && !plugins_configured && is_builtin {
        return Ok(None);
    }

    let engine = context.engine();
    let store = PluginStore::new(engine.home().plugins());
    let essence_owned = request.essence.to_owned();
    let explicit_owned = request.params.extractor.clone();
    let sdk_extractors = context.sdk_handlers().get(EXTRACTOR.name).cloned();
    let selected = engine
        .owner()
        .blocking(move || {
            select_for_content_type(
                &store,
                &essence_owned,
                explicit_owned.as_deref(),
                sdk_extractors.as_ref(),
                plugins_configured,
                is_builtin,
            )
        })
        .await?;

    let SelectedExtractor::Matched(installed) = selected else {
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
        *installed,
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
    held_artifacts: Vec<HeldArtifact>,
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

async fn prepare_offline_plugin(
    engine: &EngineContext,
    installed: Installed,
    essence: &str,
    explicit_settings: Option<&Resolved>,
    resolved: &Resolved,
) -> Result<PreparedOfflinePlugin, CallError> {
    let name = installed.manifest.name.clone();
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

    let origin = check_offline_index(engine, &name, &installed).await?;
    let entry = admitted(origin, resolved, &name, &installed, &unavailable).map_err(start_error)?;

    if origin != Origin::FirstParty {
        for permission in Permission::needed_by(&installed.manifest) {
            if !entry.approved.covers(&permission) {
                return Err(permission_denied(&name, permission));
            }
        }
    }

    verify_full_confinement(engine, &name, essence, entry.reduced_confinement).await?;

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

    let cache_location = CacheLocation::new(
        engine.home().root(),
        engine.home().browsers_path().map(Path::to_path_buf),
    );
    let cache = BrowserCache::new(&cache_location, engine.blocking_threads()).with_verify(
        VerifyMode::of(resolved.get(&goodfetch_protocol::browser_cache::VERIFY)),
    );

    let mut held_artifacts = Vec::new();
    let (launcher, is_helper) =
        resolve_offline_launcher(engine, &cache, &mut held_artifacts).await?;
    let resolved_runtime = resolve_offline_runtime(
        engine,
        &name,
        &installed.manifest.runtime,
        &cache,
        &mut held_artifacts,
    )
    .await?;

    let places = engine.places().cloned();
    let cache_root = cache_location.root().to_path_buf();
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
        held_artifacts,
    })
}

async fn check_offline_index(
    engine: &EngineContext,
    name: &str,
    installed: &Installed,
) -> Result<Origin, CallError> {
    let index_store = PluginIndexStore::new(engine.home().plugin_index());
    let now = engine.clock().timestamp();
    let status = engine
        .owner()
        .blocking(move || index_store.status(now))
        .await
        .map_err(|error| {
            tracing::warn!(extractor = name, %error, "the Plugin index could not be read");
            unavailable(name)
        })?;
    let effective_signer = installed.signer.clone().or_else(|| {
        status
            .index()
            .and_then(|idx| idx.entry(name))
            .filter(|entry| {
                installed
                    .digest
                    .as_deref()
                    .is_none_or(|digest| entry.digest == digest)
            })
            .map(|entry| entry.signer.clone())
    });
    match plugin_index::check_load(
        &status,
        name,
        installed.digest.as_deref(),
        effective_signer.as_ref(),
    ) {
        Ok(origin) => Ok(origin),
        Err(LoadRefusal::Revoked { revocation, error }) => {
            plugin_index::audit_revocation(
                engine.audit(),
                name,
                installed.digest.as_deref(),
                &revocation,
                None,
                false,
                now,
            )
            .await;
            Err(*error)
        }
        Err(LoadRefusal::ExpiredIndex(error)) => Err(*error),
    }
}

async fn verify_full_confinement(
    engine: &EngineContext,
    name: &str,
    essence: &str,
    reduced_confinement: bool,
) -> Result<(), CallError> {
    if engine.places().is_none() {
        return Err(extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::ExtractorUnconfined,
            format!(
                "Cannot verify confinement for offline Extractor Plugin `{name}` because the engine environment has no home folder."
            ),
        ));
    }
    let probe = engine.sandbox_probe().clone();
    match engine
        .owner()
        .blocking(move || probe.plugin_confinement(NetworkLevel::None))
        .await
    {
        Ok(()) => Ok(()),
        Err((_missing, refusal)) => {
            if reduced_confinement {
                Err(extractor_unsupported(
                    Some(essence),
                    ConvertUnsupportedReason::ExtractorUnconfined,
                    format!(
                        "Offline conversion refuses reduced confinement for Extractor Plugin `{name}`: {}",
                        refusal.message()
                    ),
                ))
            } else {
                Err(refusal)
            }
        }
    }
}

async fn resolve_offline_launcher(
    engine: &EngineContext,
    cache: &BrowserCache,
    held_artifacts: &mut Vec<HeldArtifact>,
) -> Result<(PathBuf, bool), CallError> {
    let probe = engine.sandbox_probe().clone();
    let helper = engine
        .owner()
        .blocking(move || {
            probe
                .needs_sandbox_helper(NetworkLevel::None)
                .then(|| probe.sandbox_helper_path().to_path_buf())
        })
        .await;
    if let Some(helper) = helper {
        return Ok((helper, true));
    }
    let resolved_shim = engine
        .plugin_shim()
        .resolve(
            cache,
            None,
            engine.clock().timestamp(),
            &engine.blocking_threads(),
        )
        .await?;
    if let Some(held) = resolved_shim.held {
        held_artifacts.push(held);
    }
    Ok((resolved_shim.launcher, false))
}

async fn resolve_offline_runtime(
    engine: &EngineContext,
    name: &str,
    runtime: &Runtime,
    cache: &BrowserCache,
    held_artifacts: &mut Vec<HeldArtifact>,
) -> Result<Option<(PathBuf, PathBuf)>, CallError> {
    if *runtime == Runtime::None {
        return Ok(None);
    }
    let store = PluginStore::new(engine.home().plugins());
    let catalog = RuntimeCatalog::built_in();
    let resolved_rt = plugin_runtime::resolve_for_start(
        runtime,
        &store,
        cache,
        &catalog,
        Some(SettingsLayer::Run),
        &engine.blocking_threads(),
        engine.clock().timestamp(),
    )
    .await?;
    if let Some((held, executable)) = resolved_rt {
        let files = held.files();
        held_artifacts.push(held);
        Ok(Some((files, executable)))
    } else {
        tracing::warn!(
            plugin = name,
            "an Extractor Plugin's declared language runtime is not cached for offline conversion"
        );
        Err(unavailable(name))
    }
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
        bytes: Some(request.base64_bytes.to_owned()),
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
        description: None,
        canonical: None,
        lang: None,
        open_graph: Vec::new(),
        twitter: Vec::new(),
        json_ld: Vec::new(),
        microdata: Vec::new(),
        meta: result.metadata,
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
