//! Shared stateless startup preparation primitives for process Plugins
//! (index verification and revocation auditing, host confinement verification,
//! launcher/shim selection, and cached language runtime resolution), used by
//! both per-Run [`super::run_plugins::RunPlugins`] and stateless offline
//! [`crate::plugin_convert`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use goodfetch_protocol::convert::ConvertUnsupportedReason;
use goodfetch_protocol::plugin::approvals::Origin;
use goodfetch_protocol::plugin::index::SignerIdentity;
use goodfetch_protocol::plugin::{NetworkLevel, Runtime};
use goodfetch_protocol::run::{PluginConfinement, RunId};
use goodfetch_protocol::settings::SettingsLayer;
use jiff::Timestamp;

use super::content_type_extractor::{ContentTypeExtractors, extractor_unsupported};
use crate::audit::AuditLog;
use crate::browser_cache::{BrowserCache, CacheLocation, HeldArtifact, VerifyMode};
use crate::call_error::CallError;
use crate::pinned_download::Fetching;
use crate::plugin_index::{self, LoadRefusal, PluginIndexStore};
use crate::plugin_runtime::{self, RuntimeCatalog};
use crate::plugin_shim::PluginShim;
pub(crate) use crate::plugin_store::Installed;
use crate::plugin_store::PluginStore;
use crate::sandbox_probe::SandboxProbe;
use crate::settings::Resolved;
use crate::tasks::{BlockingThreads, TaskOwner};

/// Opaque guard keeping cached launcher/runtime artifacts pinned while a
/// process Plugin instance is alive.
pub(crate) struct HeldPluginArtifacts(Vec<HeldArtifact>);

impl HeldPluginArtifacts {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn push(&mut self, artifact: HeldArtifact) {
        self.0.push(artifact);
    }
}

/// Confinement policy applied when verifying host sandbox capabilities for a
/// process Plugin start.
pub(crate) enum ConfinementPolicy<'a> {
    /// Standard per-Run Plugin policy: permits reduced confinement only for
    /// `Origin::FirstParty` with Operator-approved `reduced_confinement`.
    RunPolicy {
        origin: Origin,
        reduced_allowed: bool,
    },
    /// Full host confinement only (content-type extraction and offline
    /// `document.convert`, `#4860`): refuses reduced confinement with
    /// `convert_format_unsupported` (`ExtractorUnconfined`).
    FullOnly {
        content_type: Option<&'a str>,
        reduced_allowed: bool,
        reduced_message_prefix: &'a str,
    },
}

/// Builds a [`BrowserCache`] rooted at `(home_root, browsers_path)` with the
/// verification mode from `resolved`.
pub(crate) fn open_plugin_cache(
    home_root: &Path,
    browsers_path: Option<&Path>,
    blocking: BlockingThreads,
    resolved: &Resolved,
) -> (PathBuf, BrowserCache) {
    let location = CacheLocation::new(home_root, browsers_path.map(Path::to_path_buf));
    let cache_root = location.root().to_path_buf();
    let cache = BrowserCache::new(&location, blocking).with_verify(VerifyMode::of(
        resolved.get(&goodfetch_protocol::browser_cache::VERIFY),
    ));
    (cache_root, cache)
}

/// Inputs for verifying a Plugin against the cached Plugin index.
pub(crate) struct IndexCheck<'a> {
    pub(crate) owner: &'a TaskOwner,
    pub(crate) audit: Option<&'a AuditLog>,
    pub(crate) run_id: Option<RunId>,
    pub(crate) now: Timestamp,
    pub(crate) name: &'a str,
    pub(crate) digest: Option<&'a str>,
    pub(crate) signer: Option<&'a SignerIdentity>,
}

/// Checks the cached Plugin index for revocations and expiry, audits any
/// revocation refusal when `audit` is present, and returns the Plugin's
/// [`Origin`] and effective [`SignerIdentity`] in one lookup.
pub(crate) async fn check_index(
    index_store: PluginIndexStore,
    check: IndexCheck<'_>,
    unavailable_error: &impl Fn(&str) -> CallError,
) -> Result<(Origin, Option<SignerIdentity>), CallError> {
    let now = check.now;
    let status = check
        .owner
        .blocking(move || index_store.status(now))
        .await
        .map_err(|error| {
            tracing::warn!(extractor = check.name, %error, "the Plugin index could not be read");
            unavailable_error(check.name)
        })?;
    match plugin_index::check_load_with_signer(&status, check.name, check.digest, check.signer) {
        Ok(found) => Ok(found),
        Err(LoadRefusal::Revoked { revocation, error }) => {
            if let Some(audit) = check.audit {
                plugin_index::audit_revocation(
                    audit,
                    check.name,
                    check.digest,
                    &revocation,
                    check.run_id,
                    false,
                    now,
                )
                .await;
            }
            Err(*error)
        }
        Err(LoadRefusal::ExpiredIndex(error)) => Err(*error),
    }
}

/// Checks host confinement for `network_level` against `policy`.
pub(crate) async fn verify_confinement(
    owner: &TaskOwner,
    probe: &SandboxProbe,
    network_level: NetworkLevel,
    name: &str,
    policy: ConfinementPolicy<'_>,
) -> Result<(PluginConfinement, Vec<String>, bool), CallError> {
    let probe = probe.clone();
    match owner
        .blocking(move || probe.plugin_confinement(network_level))
        .await
    {
        Ok(()) => Ok((PluginConfinement::Full, Vec::new(), false)),
        Err((missing, refusal)) => match policy {
            ConfinementPolicy::FullOnly {
                content_type,
                reduced_allowed,
                reduced_message_prefix,
            } => {
                tracing::warn!(
                    plugin = %name,
                    %refusal,
                    "content-type extraction requires full host confinement"
                );
                if reduced_allowed {
                    Err(extractor_unsupported(
                        content_type,
                        ConvertUnsupportedReason::ExtractorUnconfined,
                        format!("{reduced_message_prefix}: {}", refusal.message()),
                    ))
                } else {
                    Err(refusal)
                }
            }
            ConfinementPolicy::RunPolicy {
                origin,
                reduced_allowed,
            } => {
                if origin == Origin::FirstParty && reduced_allowed {
                    Ok((PluginConfinement::Reduced, missing, true))
                } else {
                    tracing::warn!(plugin = %name, %refusal, "this host cannot confine a Plugin");
                    Err(refusal)
                }
            }
        },
    }
}

/// Returns the configured `goodfetch-sandbox` helper path when this host
/// needs it to confine a process Plugin at `network_level` (ADR 0033, #884).
pub(crate) async fn sandbox_helper_for(
    owner: &TaskOwner,
    probe: &SandboxProbe,
    network_level: NetworkLevel,
) -> Option<PathBuf> {
    let probe = probe.clone();
    owner
        .blocking(move || {
            probe
                .needs_sandbox_helper(network_level)
                .then(|| probe.sandbox_helper_path().to_path_buf())
        })
        .await
}

/// Resolves the launcher executable for a process Plugin: the root-owned
/// `goodfetch-sandbox` helper when the host requires it, otherwise the
/// resolved `plugin-shim` executable (ADRs 0033, 0051 and 0115; issue 1077).
pub(crate) async fn resolve_launcher(
    owner: &TaskOwner,
    probe: &SandboxProbe,
    shim: &PluginShim,
    cache: &BrowserCache,
    fetching: Option<&Fetching>,
    now: Timestamp,
    network_level: NetworkLevel,
) -> Result<(PathBuf, bool, Option<HeldArtifact>), CallError> {
    if let Some(helper) = sandbox_helper_for(owner, probe, network_level).await {
        return Ok((helper, true, None));
    }
    let resolved_shim = shim
        .resolve(cache, fetching, now, &owner.blocking_threads())
        .await?;
    Ok((resolved_shim.launcher, false, resolved_shim.held))
}

/// Inputs for resolving a Plugin's cached language runtime.
pub(crate) struct RuntimeRequest<'a> {
    pub(crate) owner: &'a TaskOwner,
    pub(crate) store: &'a PluginStore,
    pub(crate) cache: &'a BrowserCache,
    pub(crate) now: Timestamp,
    pub(crate) name: &'a str,
    pub(crate) runtime: &'a Runtime,
    pub(crate) offline: Option<SettingsLayer>,
    pub(crate) missing_log: &'a str,
}

/// Resolves and locks a Plugin's declared language runtime from the shared
/// cache, refusing with `artifact_unavailable_offline` when `offline` is set.
pub(crate) async fn resolve_runtime(
    req: RuntimeRequest<'_>,
    unavailable_error: &impl Fn(&str) -> CallError,
) -> Result<Option<(HeldArtifact, PathBuf, PathBuf)>, CallError> {
    if *req.runtime == Runtime::None {
        return Ok(None);
    }
    let catalog = RuntimeCatalog::built_in();
    let resolved_rt = plugin_runtime::resolve_for_start(
        req.runtime,
        req.store,
        req.cache,
        &catalog,
        req.offline,
        &req.owner.blocking_threads(),
        req.now,
    )
    .await?;
    if let Some((held, executable)) = resolved_rt {
        let files = held.files();
        Ok(Some((held, files, executable)))
    } else {
        tracing::warn!(plugin = req.name, "{}", req.missing_log);
        Err(unavailable_error(req.name))
    }
}

/// Resolved offline launcher, runtime, cache root, and pinned artifact guards
/// for stateless `document.convert` execution.
pub(crate) struct OfflineLaunchDeps {
    pub(crate) cache_root: PathBuf,
    pub(crate) launcher: PathBuf,
    pub(crate) is_helper: bool,
    pub(crate) resolved_runtime: Option<(PathBuf, PathBuf)>,
    pub(crate) held_artifacts: HeldPluginArtifacts,
}

/// Inputs for resolving offline cache, launcher, and runtime dependencies.
pub(crate) struct OfflineLaunchRequest<'a> {
    pub(crate) owner: &'a TaskOwner,
    pub(crate) home_root: &'a Path,
    pub(crate) browsers_path: Option<&'a Path>,
    pub(crate) plugins_dir: PathBuf,
    pub(crate) probe: &'a SandboxProbe,
    pub(crate) shim: &'a PluginShim,
    pub(crate) resolved: &'a Resolved,
    pub(crate) now: Timestamp,
    pub(crate) name: &'a str,
    pub(crate) runtime: &'a Runtime,
}

/// Prepares the offline cache, launcher/shim, and cached language runtime for
/// a stateless `document.convert` Plugin execution without leaking cache or
/// runtime internals outside `plugin_kinds`.
pub(crate) async fn resolve_offline_launch_deps(
    req: OfflineLaunchRequest<'_>,
    unavailable_error: &impl Fn(&str) -> CallError,
) -> Result<OfflineLaunchDeps, CallError> {
    let (cache_root, cache) = open_plugin_cache(
        req.home_root,
        req.browsers_path,
        req.owner.blocking_threads(),
        req.resolved,
    );
    let mut held_artifacts = HeldPluginArtifacts::new();
    let (launcher, is_helper, held_shim) = resolve_launcher(
        req.owner,
        req.probe,
        req.shim,
        &cache,
        None,
        req.now,
        NetworkLevel::None,
    )
    .await?;
    if let Some(held) = held_shim {
        held_artifacts.push(held);
    }
    let store = PluginStore::new(req.plugins_dir);
    let resolved_runtime = resolve_runtime(
        RuntimeRequest {
            owner: req.owner,
            store: &store,
            cache: &cache,
            now: req.now,
            name: req.name,
            runtime: req.runtime,
            offline: Some(SettingsLayer::Run),
            missing_log: "an Extractor Plugin's declared language runtime is not cached for offline conversion",
        },
        unavailable_error,
    )
    .await?
    .map(|(held, files, executable)| {
        held_artifacts.push(held);
        (files, executable)
    });
    Ok(OfflineLaunchDeps {
        cache_root,
        launcher,
        is_helper,
        resolved_runtime,
        held_artifacts,
    })
}

/// Convenience wrapper for [`check_index`] taking a Plugin index folder path.
pub(crate) async fn check_index_at(
    index_dir: PathBuf,
    check: IndexCheck<'_>,
    unavailable_error: &impl Fn(&str) -> CallError,
) -> Result<(Origin, Option<SignerIdentity>), CallError> {
    check_index(PluginIndexStore::new(index_dir), check, unavailable_error).await
}

/// Selects a process Extractor Plugin matching `essence` from `plugins_dir`.
pub(crate) async fn select_offline_extractor(
    owner: &TaskOwner,
    plugins_dir: PathBuf,
    sdk_handlers: Option<&BTreeMap<String, BTreeSet<String>>>,
    settings: Option<&Resolved>,
    essence: &str,
    explicit_name: Option<&str>,
    is_builtin: bool,
) -> Result<Option<Installed>, CallError> {
    let store = PluginStore::new(plugins_dir);
    let extractors = ContentTypeExtractors {
        owner,
        store: &store,
        sdk_handlers,
        settings,
    };
    extractors.select(essence, explicit_name, is_builtin).await
}
