//! One Run's process Plugins (ADR 0033): the instances its calls start,
//! one per Plugin a setting names, each lazily, on the first call that
//! names it, and stopped with the Run's owner.
//!
//! A Plugin starts from its bundle in the Plugin store, confined to its
//! bundle and to its own temporary folder in Goodfetch home's
//! `instances`, which the Plugin's process deletes as it stops. Its
//! settings in the Run's `plugins` are checked against its manifest's
//! schema as it starts, and its environment holds only the variables its
//! manifest declares, valued from them ([`plugin_settings`]). It starts
//! only once the Operator policy lets it load and approves each Secret
//! value its environment holds (issue 900). A Plugin declaring a language
//! runtime runs from the shared runtime cache (issue 895).
//!
//! Size: one concern — one Run's lazy process-Plugin instance registry,
//! shared startup/admission/confinement path and immediate revocation stop
//! across Extractor, Secret provider and Hook kinds.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use goodfetch_confinement::deny_list::Places;
use goodfetch_confinement::launch::Launch;
use goodfetch_confinement::policy::{Instance, Policy};
use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{NOT_IN_PRODUCT, ProductVersion};
use goodfetch_protocol::egress::EGRESS_OFFLINE;
use goodfetch_protocol::plugin::approvals::{
    Origin, PLUGIN_DIRECT_STARTED, PLUGIN_NOT_ALLOWED, PLUGIN_REDUCED_CONFINEMENT, Permission,
    PluginNotAllowedDetails, PluginRefusal, admit, fix,
};
use goodfetch_protocol::plugin::index::{PluginIndex, Revocation, SignerIdentity};
use goodfetch_protocol::plugin::settings::{PLUGINS, PluginEntry};
use goodfetch_protocol::plugin::{
    Grant, HookStageName, NetworkLevel, PluginKindName, PluginManifest, Runtime,
};
use goodfetch_protocol::run::{PluginConfinement, PluginForm, PluginRun, RunId};
use serde_json::{Value, json};

use super::SdkHandlers;
use super::content_type_extractor::{
    ContentTypeExtractors, extractor_unsupported, manifest_handles_html,
    verify_declared_content_type,
};
use super::extractor::{ProcessExtractor, RunExtractor, SdkExtractor, unavailable};
use super::hook::{ProcessHook, hook_failed};
use super::notification::{ProcessNotificationChannel, unavailable as notification_unavailable};
use super::secret::ProcessSecretProvider;
use crate::audit::{AuditLog, Origin as AuditOrigin};
use crate::browser_cache::{BrowserCache, CacheLocation, HeldArtifact, VerifyMode};
use crate::call_error::CallError;
use crate::client::Client;
use crate::clock::Clock;
use crate::governor::Governor;
use crate::home::Home;
use crate::pinned_download::Fetching;
use crate::plugin_gate::{
    EffectsGate, Inserting, PluginEffectJournal, PluginFetch, StreamAccountant, permission_denied,
};
use crate::plugin_host::instance::{
    self, InstanceHooks, PluginInstance, QuarantineNotifier, Scope,
};
use crate::plugin_host::settings::{self as plugin_settings, EnvironmentError, PluginSettings};
use crate::plugin_host::spend::{PluginSpend, SpendAccountant};
use crate::plugin_index::{self, PluginIndexStore};
use crate::plugin_shim::PluginShim;
use crate::plugin_store::{Installed, PluginStore, StoreError};
use crate::run_state::RunState;
use crate::sandbox_probe::SandboxProbe;
use crate::secrets::{RunSecrets, SecretError};
use crate::settings::{Layers, Resolved, RunRecipe, resolve};
use crate::tasks::TaskOwner;

use super::prepare::{self, ConfinementPolicy};

/// Inputs for [`RunPlugins::prepare_gate_and_environment`].
struct PluginGateInput<'a> {
    manifest: &'a PluginManifest,
    approved: &'a goodfetch_protocol::plugin::approvals::Approvals,
    origin: Origin,
    given: serde_json::Map<String, Value>,
    layer: Option<goodfetch_protocol::settings::SettingsLayer>,
    resolved: &'a Resolved,
}

/// Host confinement and settings context for [`RunPlugins::build_launch`].
#[derive(Clone, Copy)]
struct LaunchTarget<'a> {
    name: &'a str,
    folder_suffix: Option<&'a str>,
    probe: &'a SandboxProbe,
    network_level: NetworkLevel,
    resolved: &'a Resolved,
    reduced_confinement: bool,
}

/// A running Plugin instance tracked by [`RunPlugins`] so revocations can
/// stop it immediately.
struct RunningInstance {
    digest: Option<String>,
    signer: Option<SignerIdentity>,
    instance: PluginInstance,
}

/// Key identifying one lazily started process-Plugin slot in
/// [`InstanceRegistry`].
///
/// Separate variants keep HTML Extractors and zero-egress content-type
/// Extractors (`-ct`, #4860) isolated even when one dual-type Plugin handles
/// both, while Secret providers stay keyed by their declared scheme and
/// external kinds (ADR 0087) by `(kind, plugin_name)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum InstanceSlot {
    /// HTML/default Extractor Plugin, keyed by Plugin name.
    Extractor(String),
    /// Confined, zero-egress content-type Extractor Plugin, keyed by Plugin
    /// name (#4860).
    ContentTypeExtractor(String),
    /// Secret provider Plugin, keyed by declared scheme.
    SecretProvider(String),
    /// Process-Plugin Hook, keyed by Plugin name.
    Hook(String),
    /// Notification channel Plugin, keyed by Plugin name.
    NotificationChannel(String),
    /// Process Plugin of a kind owned by another crate (ADR 0087), keyed by
    /// `(kind, plugin_name)`.
    OtherKind(PluginKindName, String),
}

impl InstanceSlot {
    /// Whether an initialized `(self, started)` slot belongs to Plugin `name`.
    fn matches_initialized(&self, started: &StartedSlot, name: &str) -> bool {
        match self {
            Self::Extractor(plugin)
            | Self::ContentTypeExtractor(plugin)
            | Self::Hook(plugin)
            | Self::NotificationChannel(plugin)
            | Self::OtherKind(_, plugin) => plugin == name,
            Self::SecretProvider(_) => matches!(
                started,
                StartedSlot::SecretProvider(provider) if provider.name() == name
            ),
        }
    }

    /// Whether this slot belongs to any Plugin in `revoked` and must be
    /// evicted on revocation.
    ///
    /// Name-keyed slots match whether initialized or not so no stale cell
    /// survives revocation; scheme-keyed Secret provider slots match by the
    /// initialized provider's Plugin name.
    fn matches_revoked(
        &self,
        cell: &tokio::sync::OnceCell<StartedSlot>,
        revoked: &BTreeSet<&str>,
    ) -> bool {
        match self {
            Self::Extractor(plugin)
            | Self::ContentTypeExtractor(plugin)
            | Self::Hook(plugin)
            | Self::NotificationChannel(plugin)
            | Self::OtherKind(_, plugin) => revoked.contains(plugin.as_str()),
            Self::SecretProvider(_) => matches!(
                cell.get(),
                Some(StartedSlot::SecretProvider(provider)) if revoked.contains(provider.name())
            ),
        }
    }
}

/// One lazily started process-Plugin handle stored inside an
/// [`InstanceSlot`]'s [`tokio::sync::OnceCell`].
#[derive(Clone, Debug)]
enum StartedSlot {
    Extractor(ProcessExtractor),
    ContentTypeExtractor(ProcessExtractor),
    SecretProvider(ProcessSecretProvider),
    Hook(Box<ProcessHook>),
    NotificationChannel(ProcessNotificationChannel),
    OtherKind {
        instance: PluginInstance,
        confinement: PluginConfinement,
    },
}

impl StartedSlot {
    fn as_extractor(&self) -> &ProcessExtractor {
        let Self::Extractor(extractor) = self else {
            unreachable!("invariant: InstanceSlot::Extractor stores StartedSlot::Extractor");
        };
        extractor
    }

    fn as_content_type_extractor(&self) -> &ProcessExtractor {
        let Self::ContentTypeExtractor(extractor) = self else {
            unreachable!(
                "invariant: InstanceSlot::ContentTypeExtractor stores StartedSlot::ContentTypeExtractor"
            );
        };
        extractor
    }

    fn as_secret_provider(&self) -> &ProcessSecretProvider {
        let Self::SecretProvider(provider) = self else {
            unreachable!(
                "invariant: InstanceSlot::SecretProvider stores StartedSlot::SecretProvider"
            );
        };
        provider
    }

    fn as_hook(&self) -> &ProcessHook {
        let Self::Hook(hook) = self else {
            unreachable!("invariant: InstanceSlot::Hook stores StartedSlot::Hook");
        };
        hook
    }

    fn as_notification_channel(&self) -> &ProcessNotificationChannel {
        let Self::NotificationChannel(channel) = self else {
            unreachable!(
                "invariant: InstanceSlot::NotificationChannel stores StartedSlot::NotificationChannel"
            );
        };
        channel
    }

    fn as_other_kind(&self) -> (&PluginInstance, PluginConfinement) {
        let Self::OtherKind {
            instance,
            confinement,
        } = self
        else {
            unreachable!("invariant: InstanceSlot::OtherKind stores StartedSlot::OtherKind");
        };
        (instance, *confinement)
    }
}

/// One lazily started process-Plugin slot cell.
type StartedSlotCell = Arc<tokio::sync::OnceCell<StartedSlot>>;

/// Unified process-Plugin registry behind one [`crate::sync::AsyncMutex`]:
/// tracks live running instances for revocation enforcement alongside every
/// per-kind lazy startup slot.
#[derive(Default)]
struct InstanceRegistry {
    /// Running Plugin instances, by Plugin name, tracked so revocations stop
    /// every live instance of a Plugin immediately (including dual-type
    /// Extractors with separate HTML and zero-egress content-type instances).
    running: BTreeMap<String, Vec<RunningInstance>>,
    /// Lazily started process-Plugin slots across every kind. Each cell is
    /// populated strictly outside the registry lock via
    /// `OnceCell::get_or_try_init`, so a failed start leaves the cell unset
    /// and retryable.
    slots: BTreeMap<InstanceSlot, StartedSlotCell>,
}

impl InstanceRegistry {
    /// Records a running instance under `name` for revocation tracking.
    fn track_running(&mut self, name: String, record: RunningInstance) {
        self.running.entry(name).or_default().push(record);
    }

    /// Returns (creating if absent) the lazy initialization cell for `slot`.
    fn slot(&mut self, slot: InstanceSlot) -> StartedSlotCell {
        Arc::clone(self.slots.entry(slot).or_default())
    }

    /// Whether `name` is currently active in this Run — either tracked as a
    /// live running instance or present in any initialized kind slot
    /// (including scheme-keyed Secret providers matched by Plugin name and
    /// external kinds).
    fn is_using(&self, name: &str) -> bool {
        if self
            .running
            .get(name)
            .is_some_and(|instances| !instances.is_empty())
        {
            return true;
        }
        self.slots.iter().any(|(slot, cell)| {
            cell.get()
                .is_some_and(|started| slot.matches_initialized(started, name))
        })
    }

    /// Removes every running instance matching a revocation in `index` and
    /// evicts every matching slot across all kind variants in one registry
    /// pass. Returns `(plugin_name, matched_instances)` pairs to stop and
    /// audit outside the lock.
    fn take_revoked_and_evict(
        &mut self,
        index: &PluginIndex,
    ) -> Vec<(String, Vec<(RunningInstance, Revocation)>)> {
        let mut to_stop = Vec::new();
        let names: Vec<String> = self.running.keys().cloned().collect();
        for name in names {
            let Some(records) = self.running.get_mut(&name) else {
                continue;
            };
            let mut kept = Vec::new();
            let mut matched = Vec::new();
            for record in std::mem::take(records) {
                let digest = record.digest.as_deref();
                let signer = plugin_index::effective_signer(
                    Some(index),
                    &name,
                    digest,
                    record.signer.as_ref(),
                );
                if let Some(revocation) = index.revocation_for(digest, signer) {
                    matched.push((record, revocation.clone()));
                } else {
                    kept.push(record);
                }
            }
            if kept.is_empty() {
                self.running.remove(&name);
            } else {
                *records = kept;
            }
            if !matched.is_empty() {
                to_stop.push((name, matched));
            }
        }
        if !to_stop.is_empty() {
            let revoked: BTreeSet<&str> = to_stop.iter().map(|(name, _)| name.as_str()).collect();
            self.slots
                .retain(|slot, cell| !slot.matches_revoked(cell, &revoked));
        }
        to_stop
    }
}

/// Persists started Plugins into a live Run's [`RunState`] so
/// `RunReport::plugins` lists them when the Run ends (ADRs 0016, 0033 and
/// 0104).
#[derive(Clone)]
pub struct PluginRunRecorder {
    state: RunState,
}

impl fmt::Debug for PluginRunRecorder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PluginRunRecorder")
            .finish_non_exhaustive()
    }
}

impl PluginRunRecorder {
    /// Creates a recorder writing started Plugins into `state`.
    #[must_use]
    pub fn new(state: RunState) -> Self {
        Self { state }
    }

    /// Records `plugin` in the Run's `run_plugins` table (ADRs 0016, 0033 and
    /// 0104).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the write was queued still writes the row.
    pub async fn record(&self, plugin: PluginRun) {
        if let Err(error) = self
            .state
            .write(move |connection| record_plugin(connection, &plugin))
            .await
        {
            tracing::warn!(%error, "could not record started Plugin in run state");
        }
    }
}

/// Records a Plugin or SDK handler that ran in the Run's `run_plugins` table
/// (ADRs 0016, 0033 and 0104).
fn record_plugin(connection: &rusqlite::Connection, plugin: &PluginRun) -> rusqlite::Result<()> {
    let missing = serde_json::to_string(&plugin.confinement_missing)
        .expect("invariant: confinement_missing encodes");
    let origin = plugin.origin.map(Origin::as_str);
    connection
        .prepare_cached(
            "INSERT OR REPLACE INTO run_plugins \
             (name, form, kind, origin, digest, network_level, confinement, confinement_missing) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .and_then(|mut cached| {
            cached.execute((
                &plugin.name,
                plugin.form.as_str(),
                &plugin.kind,
                origin,
                &plugin.digest,
                &plugin.network_level,
                plugin.confinement.as_str(),
                missing,
            ))
        })?;
    Ok(())
}

/// What a Run resolved for a Plugin kind owned by another crate (such as
/// Foxhound's `fetch` or `sink`, ADR 0087): either an SDK handler on the
/// Run's owning Connection or a lazily started process Plugin instance.
#[derive(Clone, Debug)]
pub enum RunKindPlugin {
    /// A process Plugin instance started from the Plugin store.
    Process {
        /// Its running instance.
        instance: PluginInstance,
        /// How it was confined (`full` or `reduced`).
        confinement: PluginConfinement,
    },
    /// An SDK handler registered on the Run's owning Connection (ADR 0104).
    Sdk {
        /// The owning Connection's Client handle.
        client: Client,
        /// The Run's clock.
        clock: Clock,
    },
}

/// One lazily computed target-connections fallback flag for a `(kind, name)`.
type LacksTargetCell = Arc<tokio::sync::OnceCell<bool>>;

/// One Run's process Plugins, started as its calls name them.
pub struct RunPlugins {
    store: PluginStore,
    index_store: PluginIndexStore,
    audit: Option<AuditLog>,
    run_recorder: Option<PluginRunRecorder>,
    quarantine_notifier: Option<Arc<dyn QuarantineNotifier>>,
    spend: Option<SpendAccountant>,
    streams: Option<StreamAccountant>,
    effects_journal: Option<PluginEffectJournal>,
    cache: CacheLocation,
    instances: PathBuf,
    places: Option<Arc<Places>>,
    product: Product,
    /// The engine's own identity (its Product, version, and install channel),
    /// used to word `not_in_product` refusals accurately for Collie Runs and
    /// Collie-named Recipes (ADRs 0087 and 0096).
    engine_identity: crate::product::Identity,
    /// Whether this Run's Connection sits behind Goodfetch Cloud's gateway
    /// (omitting install commands from `not_in_product` details, ADR 0096).
    behind_gateway: bool,
    recipe: Option<RunRecipe>,
    run_id: RunId,
    owner: Arc<TaskOwner>,
    /// How this Run locates its `plugin-shim` launcher executable (ADR 0051,
    /// issue 1077).
    shim: PluginShim,
    /// The engine's Resource governor, which samples each started Plugin's
    /// memory footprint once per `governor.sample_interval` (ADRs 0033 and
    /// 0040, issue 867).
    governor: Option<Governor>,
    /// What its Plugins' `net.fetch` waits on.
    clock: Clock,
    /// Shared cache locks held for each started Plugin's runtime until the
    /// Run drops.
    held_runtimes: crate::sync::AsyncMutex<Vec<HeldArtifact>>,
    /// Unified process-Plugin registry holding live running instances for
    /// revocation termination alongside every lazily started per-kind slot
    /// (HTML Extractor, zero-egress content-type Extractor, Secret provider,
    /// Hook, Notification channel, and external kinds). The lock is held only
    /// to find a slot's cell or update registry records, never across a start
    /// (`OnceCell::get_or_try_init`).
    registry: crate::sync::AsyncMutex<InstanceRegistry>,
    /// Cached answers to [`Self::plugin_lacks_target_connections`], keyed by
    /// `(kind, plugin_name)`. Every input (bundle manifest, index origin, and
    /// the Run's `plugins` setting) is fixed for the Run; entries for a
    /// revoked Plugin are removed in [`Self::enforce_revocations`].
    lacks_target_connections:
        crate::sync::AsyncMutex<BTreeMap<(PluginKindName, String), LacksTargetCell>>,
    /// The SDK handlers declared by the Connection that owns this Run (ADR
    /// 0104): only this Run's Connection's handlers are visible here.
    sdk_handlers: Option<SdkHandlers>,
    /// SDK handler `(kind, name)` pairs already recorded via
    /// [`Self::record_sdk_handler`] so each is recorded once per Run.
    recorded_sdk_handlers: crate::sync::AsyncMutex<BTreeSet<(String, String)>>,
    /// Whether this Run runs in `strict_replay` mode, forcing any pinned
    /// runtime/shim downloads offline (#4868).
    strict_replay: bool,
    /// The engine's shared confinement probe, set once when the Run opens.
    sandbox_probe: Option<SandboxProbe>,
}

impl std::fmt::Debug for RunPlugins {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunPlugins")
            .field("run_id", &self.run_id)
            .finish_non_exhaustive()
    }
}

impl RunPlugins {
    /// The Plugins of the Run `run_id` of `product`'s engine at `home`,
    /// confined away from `places`, none of which starts without them,
    /// started as tasks of the Run's `owner`, their `net.fetch` waiting on
    /// `clock`.
    pub fn new(
        home: &Home,
        places: Option<Arc<Places>>,
        product: Product,
        run_id: RunId,
        (owner, clock): (Arc<TaskOwner>, Clock),
    ) -> Self {
        Self {
            store: PluginStore::new(home.plugins()),
            index_store: PluginIndexStore::new(home.plugin_index()),
            audit: None,
            run_recorder: None,
            quarantine_notifier: None,
            spend: None,
            streams: None,
            effects_journal: None,
            cache: CacheLocation::new(home.root(), home.browsers_path().map(Path::to_path_buf)),
            instances: home.plugin_instances(),
            places,
            product,
            engine_identity: crate::product::Identity {
                product,
                product_version: ProductVersion::parse(env!("CARGO_PKG_VERSION"))
                    .expect("invariant: crate version is a valid ProductVersion"),
                channel: crate::product::Channel::Installer,
            },
            behind_gateway: false,
            recipe: None,
            run_id,
            held_runtimes: crate::sync::AsyncMutex::owned(Vec::new(), owner.state_owner()),
            registry: crate::sync::AsyncMutex::owned(
                InstanceRegistry::default(),
                owner.state_owner(),
            ),
            lacks_target_connections: crate::sync::AsyncMutex::owned(
                BTreeMap::new(),
                owner.state_owner(),
            ),
            recorded_sdk_handlers: crate::sync::AsyncMutex::owned(
                BTreeSet::new(),
                owner.state_owner(),
            ),
            owner,
            shim: PluginShim::CurrentExecutable,
            governor: None,
            clock,
            sdk_handlers: None,
            strict_replay: false,
            sandbox_probe: None,
        }
    }

    /// Attaches the Recipe whose manifest opened this Run, if any (ADR 0096),
    /// so runtime `not_in_product` refusals carry Recipe wording and `recipe`.
    #[must_use]
    pub fn with_recipe(mut self, recipe: Option<RunRecipe>) -> Self {
        self.recipe = recipe;
        self
    }

    /// Attaches the running engine's [`crate::product::Identity`] and whether
    /// this Run's Connection sits behind Goodfetch Cloud's gateway so runtime
    /// `not_in_product` refusals carry the channel's install command on a local
    /// Collie engine and omit it behind a gateway or on Foxhound (ADR 0096).
    #[must_use]
    pub fn with_engine_identity(
        mut self,
        engine_identity: crate::product::Identity,
        behind_gateway: bool,
    ) -> Self {
        self.engine_identity = engine_identity;
        self.behind_gateway = behind_gateway;
        self
    }

    /// Attaches the engine's shared [`SandboxProbe`] so page-layer callers can
    /// start Extractors and Hooks without reading `EngineContext::sandbox_probe`.
    #[must_use]
    pub fn with_sandbox_probe(mut self, probe: SandboxProbe) -> Self {
        self.sandbox_probe = Some(probe);
        self
    }

    /// Marks this Run as running in `strict_replay` mode so pinned runtime or
    /// shim downloads fail offline instead of hitting the network (#4868).
    #[must_use]
    pub fn with_strict_replay(mut self, strict_replay: bool) -> Self {
        self.strict_replay = strict_replay;
        self
    }

    /// Starts or reuses the Extractor `name` using the Run's attached
    /// [`SandboxProbe`].
    ///
    /// # Errors
    ///
    /// As [`Self::extractor`].
    pub async fn extractor_for_run(
        &self,
        name: &str,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
    ) -> Result<RunExtractor, StartError> {
        let probe = self
            .sandbox_probe
            .as_ref()
            .expect("invariant: RunPlugins created for a live Run carries its SandboxProbe");
        self.extractor(name, settings, secrets, probe).await
    }

    /// Whether the Extractor `name` handles HTML/XHTML pages (either an SDK
    /// handler, a legacy process Extractor Plugin with empty `content_types`,
    /// or one explicitly declaring `text/html` or `application/xhtml+xml`;
    /// #4860). Returns `true` when `name` is not installed so normal startup
    /// produces its canonical unavailable refusal.
    pub async fn extractor_handles_html(&self, name: &str) -> bool {
        if self.sdk_handlers.as_ref().is_some_and(|handlers| {
            handlers.has(goodfetch_protocol::plugin::extractor::EXTRACTOR.name, name)
        }) {
            return true;
        }
        let store = self.store.clone();
        let named = name.to_owned();
        match self
            .owner
            .blocking(move || store.resolve(&named, &PluginKindName::EXTRACT))
            .await
        {
            Ok(installed) => manifest_handles_html(&installed.manifest),
            Err(_) => true,
        }
    }

    /// Resolves an installed confined process Extractor Plugin for exact MIME
    /// `essence`, never substituting a same-name SDK handler (#4860).
    ///
    /// # Errors
    ///
    /// `convert_format_unsupported` (`extractor_type_absent`,
    /// `extractor_type_incompatible`, `extractor_conflict`, or
    /// `extractor_unconfined`), or `extractor_unavailable` when an explicit
    /// name is not installed.
    pub async fn resolve_content_type_extractor(
        &self,
        essence: &str,
        explicit: Option<&str>,
        settings: Option<&Resolved>,
        is_builtin: bool,
    ) -> Result<Option<Installed>, CallError> {
        ContentTypeExtractors {
            owner: &self.owner,
            store: &self.store,
            sdk_handlers: self.sdk_handlers.as_ref().map(SdkHandlers::declared),
            settings,
        }
        .select(essence, explicit, is_builtin)
        .await
    }

    /// Starts or reuses the confined process Extractor Plugin `installed` for
    /// `essence`, strictly bypassing `self.sdk_handlers`, enforcing full host
    /// confinement (refusing `reduced_confinement` or missing probe), and
    /// forbidding every outbound network call back (#4860).
    ///
    /// # Errors
    ///
    /// [`StartError::Secret`] on unresolved secret fields, or
    /// [`StartError::Refused`] on declared-type mismatch, unconfined/reduced
    /// confinement, policy/permission refusal, or startup failure.
    pub async fn process_extractor_for_content_type(
        &self,
        installed: Installed,
        essence: &str,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
    ) -> Result<ProcessExtractor, StartError> {
        verify_declared_content_type(&installed.manifest, essence).map_err(StartError::Refused)?;
        if installed.manifest.network_level != NetworkLevel::None {
            return Err(StartError::Refused(extractor_unsupported(
                Some(essence),
                goodfetch_protocol::convert::ConvertUnsupportedReason::ExtractorUnconfined,
                format!(
                    "Extractor Plugin `{}` declares network level `{}`, but content-type extraction requires `none`.",
                    installed.manifest.name,
                    installed.manifest.network_level.as_str()
                ),
            )));
        }
        let Some(probe) = self.sandbox_probe.as_ref() else {
            return Err(StartError::Refused(extractor_unsupported(
                Some(essence),
                goodfetch_protocol::convert::ConvertUnsupportedReason::ExtractorUnconfined,
                format!(
                    "Cannot verify host confinement for Extractor Plugin `{}` on `{essence}`.",
                    installed.manifest.name
                ),
            )));
        };
        let name = installed.manifest.name.clone();
        let started = self
            .instance_slot(InstanceSlot::ContentTypeExtractor(name.clone()))
            .await;
        let extractor = started
            .get_or_try_init(|| async {
                let (instance, _, confinement) = self
                    .start_instance_with_options(
                        installed,
                        settings,
                        secrets,
                        probe,
                        unavailable,
                        StartOptions {
                            require_full_confinement: true,
                            forbid_network: true,
                            content_type_for_unconfined: Some(essence),
                            folder_suffix: Some("-ct"),
                        },
                    )
                    .await?;
                Ok(StartedSlot::ContentTypeExtractor(
                    ProcessExtractor::new(name.clone(), instance).with_confinement(confinement),
                ))
            })
            .await?
            .as_content_type_extractor()
            .clone();
        if extractor.confinement() != PluginConfinement::Full {
            return Err(StartError::Refused(extractor_unsupported(
                Some(essence),
                goodfetch_protocol::convert::ConvertUnsupportedReason::ExtractorUnconfined,
                format!(
                    "Extractor Plugin `{name}` is running under `{}` confinement, but content-type extraction requires full confinement.",
                    extractor.confinement().as_str()
                ),
            )));
        }
        if !extractor.is_network_forbidden() {
            return Err(StartError::Refused(extractor_unsupported(
                Some(essence),
                goodfetch_protocol::convert::ConvertUnsupportedReason::ExtractorUnconfined,
                format!(
                    "Extractor Plugin `{name}` does not forbid outbound network callbacks, which content-type extraction requires."
                ),
            )));
        }
        Ok(extractor)
    }

    /// Starts or reuses the process-Plugin Hook `plugin_name` using the Run's
    /// attached [`SandboxProbe`].
    ///
    /// # Errors
    ///
    /// As [`Self::hook`].
    pub async fn hook_for_run(
        &self,
        plugin_name: &str,
        hook_name: &str,
        stage: &HookStageName,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
    ) -> Result<ProcessHook, StartError> {
        let probe = self
            .sandbox_probe
            .as_ref()
            .expect("invariant: RunPlugins created for a live Run carries its SandboxProbe");
        self.hook(plugin_name, hook_name, stage, settings, secrets, probe)
            .await
    }

    /// Starts or reuses a Plugin or SDK handler of `kind` named `name` using
    /// the Run's attached [`SandboxProbe`] (ADRs 0033, 0087 and 0104).
    ///
    /// # Errors
    ///
    /// As [`Self::plugin_of_kind`].
    ///
    /// # Cancel safety
    ///
    /// Cancel safe. Calls naming one `(kind, name)` wait on one start;
    /// dropping the call that starts it leaves the Plugin unstarted, and the
    /// next call starts it.
    pub async fn plugin_of_kind_for_run(
        &self,
        name: &str,
        kind: &PluginKindName,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        unavailable_error: impl Fn(&str) -> CallError,
    ) -> Result<RunKindPlugin, StartError> {
        let probe = self
            .sandbox_probe
            .as_ref()
            .expect("invariant: RunPlugins created for a live Run carries its SandboxProbe");
        self.plugin_of_kind(name, kind, settings, secrets, probe, unavailable_error)
            .await
    }

    /// Returns `true` when `name` resolves to an allowed third-party (or
    /// Private) process Plugin of `kind` whose manifest requests
    /// [`Grant::TargetConnections`], but Operator policy has not approved
    /// `target_connections` for it (ADR 0033, issue 1108). In that case the
    /// engine fetches the target itself rather than starting or calling the
    /// backend.
    ///
    /// First-party Plugins, SDK handlers, Plugins that do not request
    /// `target_connections`, and Plugins that would fail admission or lookup
    /// return `false` so normal dispatch or refusal runs unchanged.
    ///
    /// The result is cached per `(kind, name)` for the Run because the bundle
    /// manifest, index origin, and the Run's `plugins` setting are fixed for
    /// the Run (ADR 0140); entries for a revoked Plugin are cleared by
    /// [`Self::enforce_revocations`].
    ///
    /// # Cancel safety
    ///
    /// Cancel safe. Calls naming one `(kind, name)` share one resolution cell;
    /// dropping the future before resolution completes leaves the cell unset
    /// so the next call resolves it.
    pub async fn plugin_lacks_target_connections(
        &self,
        name: &str,
        kind: &PluginKindName,
        settings: Option<&Resolved>,
    ) -> bool {
        if let Some(handlers) = &self.sdk_handlers
            && handlers.has(kind.as_str(), name)
        {
            return false;
        }
        let cell = Arc::clone(
            self.lacks_target_connections
                .lock()
                .await
                .entry((*kind, name.to_owned()))
                .or_default(),
        );
        *cell
            .get_or_init(|| self.compute_lacks_target_connections(name, kind, settings))
            .await
    }

    async fn compute_lacks_target_connections(
        &self,
        name: &str,
        kind: &PluginKindName,
        settings: Option<&Resolved>,
    ) -> bool {
        let store = self.store.clone();
        let named = name.to_owned();
        let expected_kind = *kind;
        let Ok(installed) = self
            .owner
            .blocking(move || store.resolve(&named, &expected_kind))
            .await
        else {
            return false;
        };
        if !installed
            .manifest
            .permissions
            .grants
            .contains(&Grant::TargetConnections)
        {
            return false;
        }
        let Ok((origin, _)) = self
            .check_index(name, installed.digest.as_deref(), installed.signer.as_ref())
            .await
        else {
            return false;
        };
        if origin == Origin::FirstParty {
            return false;
        }
        let defaults;
        let resolved = if let Some(settings) = settings {
            settings
        } else {
            defaults = resolve(&Layers::default(), self.product, self.product)
                .expect("invariant: the built-in defaults resolve");
            &defaults
        };
        let Some(entry) = resolved
            .value(&PLUGINS)
            .get(name)
            .and_then(|value| PluginEntry::read(value).ok())
        else {
            return false;
        };
        if admit(
            origin,
            entry.allow,
            entry.digest.as_deref(),
            installed.digest.as_deref(),
        )
        .is_err()
        {
            return false;
        }
        !entry.approved.target_connections
    }

    /// Starts or reuses a Plugin or SDK handler of `kind` named `name`,
    /// resolving SDK handlers on the owning Connection first and otherwise
    /// launching the installed process Plugin under confinement.
    ///
    /// # Errors
    ///
    /// [`StartError::Secret`] for an unresolved secret field; otherwise
    /// [`StartError::Refused`] for `not_in_product`, policy, confinement,
    /// settings, or `unavailable_error(name)` when no Plugin of `kind` is
    /// installed under `name` or cannot start.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe. Calls naming one `(kind, name)` wait on one start;
    /// dropping the call that starts it leaves the Plugin unstarted.
    pub async fn plugin_of_kind(
        &self,
        name: &str,
        kind: &PluginKindName,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
        unavailable_error: impl Fn(&str) -> CallError,
    ) -> Result<RunKindPlugin, StartError> {
        if let Some(handlers) = &self.sdk_handlers
            && handlers.has(kind.as_str(), name)
        {
            if self
                .recorded_sdk_handlers
                .lock()
                .await
                .insert((kind.as_str().to_owned(), name.to_owned()))
            {
                self.record_sdk_handler(kind.as_str(), name).await;
            }
            return Ok(RunKindPlugin::Sdk {
                client: handlers.client().clone(),
                clock: self.clock,
            });
        }
        let started = self
            .instance_slot(InstanceSlot::OtherKind(*kind, name.to_owned()))
            .await;
        let (instance, confinement) = started
            .get_or_try_init(|| async {
                let (instance, confinement) = self
                    .start_other_kind(name, kind, settings, secrets, probe, &unavailable_error)
                    .await?;
                Ok(StartedSlot::OtherKind {
                    instance,
                    confinement,
                })
            })
            .await?
            .as_other_kind();
        Ok(RunKindPlugin::Process {
            instance: instance.clone(),
            confinement,
        })
    }

    async fn start_other_kind(
        &self,
        name: &str,
        kind: &PluginKindName,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
        unavailable_error: &impl Fn(&str) -> CallError,
    ) -> Result<(PluginInstance, PluginConfinement), StartError> {
        let store = self.store.clone();
        let named = name.to_owned();
        let expected_kind = *kind;
        let product = self.product;
        let installed = match self
            .owner
            .blocking(move || match store.resolve(&named, &expected_kind) {
                Ok(installed) => Ok(installed),
                Err(StoreError::Kind { .. }) => match store.installed(&named) {
                    Ok(other)
                        if !other
                            .manifest
                            .kinds
                            .iter()
                            .any(|declared| declared.in_product(product)) =>
                    {
                        let kinds: Vec<PluginKindName> = other.manifest.kinds.into_iter().collect();
                        Err(Err(kinds))
                    }
                    _ => Err(Ok(StoreError::Kind {
                        name: named,
                        kind: expected_kind,
                    })),
                },
                Err(error) => Err(Ok(error)),
            })
            .await
        {
            Ok(installed) => installed,
            Err(Ok(error)) => {
                tracing::warn!(
                    plugin = name,
                    kind = kind.as_str(),
                    %error,
                    "a Plugin cannot start"
                );
                return Err(StartError::Refused(unavailable_error(name)));
            }
            Err(Err(kinds)) => {
                return Err(StartError::Refused(plugin_not_in_product(
                    &self.engine_identity,
                    self.behind_gateway,
                    name,
                    &kinds,
                    self.recipe.as_ref(),
                )));
            }
        };
        let (instance, _, confinement) = self
            .start_instance(installed, settings, secrets, probe, unavailable_error)
            .await?;
        Ok((instance, confinement))
    }

    /// Attaches the owning Connection's declared [`SdkHandlers`] so this Run
    /// routes matching Plugin-kind calls to that Client only (ADR 0104).
    #[must_use]
    pub fn with_sdk_handlers(mut self, handlers: Option<SdkHandlers>) -> Self {
        self.sdk_handlers = handlers;
        self
    }

    /// The owning Connection's declared [`SdkHandlers`], if any.
    #[must_use]
    pub fn sdk_handlers(&self) -> Option<&SdkHandlers> {
        self.sdk_handlers.as_ref()
    }

    /// Resolves a registered SDK handler of `kind` named `name` on this Run's
    /// owning Connection, recording it once into `RunReport::plugins` as an
    /// unconfined SDK handler (ADR 0104).
    ///
    /// # Cancel safety
    ///
    /// Not cancel safe: once `recorded_sdk_handlers` records `(kind, name)`
    /// before awaiting `record_sdk_handler`, dropping the future skips the
    /// persistence write and suppresses recording on later calls for the same
    /// handler in this Run.
    pub async fn sdk_handler(&self, kind: &str, name: &str) -> Option<(Client, Clock)> {
        let handlers = self.sdk_handlers.as_ref()?;
        if !handlers.has(kind, name) {
            return None;
        }
        if self
            .recorded_sdk_handlers
            .lock()
            .await
            .insert((kind.to_owned(), name.to_owned()))
        {
            self.record_sdk_handler(kind, name).await;
        }
        Some((handlers.client().clone(), self.clock))
    }

    /// Attaches the engine's [`AuditLog`] so Plugin revocations enforced
    /// at start or on running instances are recorded in the Audit log.
    #[must_use]
    pub fn with_audit(mut self, audit: AuditLog) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Attaches a [`PluginRunRecorder`] so every started Plugin is recorded in
    /// the run file and listed in `RunReport::plugins` (ADRs 0016 and 0033).
    #[must_use]
    pub fn with_run_recorder(mut self, recorder: PluginRunRecorder) -> Self {
        self.run_recorder = Some(recorder);
        self
    }

    /// Attaches a [`QuarantineNotifier`] so quarantining a Plugin sends one
    /// "a Plugin quarantined" Notification per Run and Plugin (ADRs 0027 and
    /// 0033, issue 837).
    #[must_use]
    pub fn with_quarantine_notifier(mut self, notifier: Arc<dyn QuarantineNotifier>) -> Self {
        self.quarantine_notifier = Some(notifier);
        self
    }

    /// Attaches the Run's spend accountant so started Plugin instances
    /// account for declared spend against currency Limits (ADR 0033).
    #[must_use]
    pub fn with_spend(mut self, spend: SpendAccountant) -> Self {
        self.spend = Some(spend);
        self
    }

    /// Attaches the Run's stream accountant so `net.connect` and `proxy_tcp`
    /// streams charge `plugin_stream_bytes`/`plugin_stream_time` and write to
    /// the Run trace (ADR 0033, issue 833).
    #[must_use]
    pub fn with_streams(mut self, streams: StreamAccountant) -> Self {
        self.streams = Some(streams);
        self
    }

    /// Attaches the Run's Effect journal writer so Plugin Effects toward the
    /// run's sites are authorized, audited and journaled (ADR 0033, issue 845).
    #[must_use]
    pub fn with_effects_journal(mut self, journal: PluginEffectJournal) -> Self {
        self.effects_journal = Some(journal);
        self
    }

    /// Configures how this Run locates its `plugin-shim` launcher executable
    /// (current executable vs linked-engine env var / pinned download, ADR
    /// 0051, issue 1077).
    #[must_use]
    pub fn with_shim(mut self, shim: PluginShim) -> Self {
        self.shim = shim;
        self
    }

    /// Attaches the engine's Resource governor so each started process Plugin
    /// registers its PID on start and unregisters on stop (ADRs 0033 and 0040,
    /// issue 867).
    #[must_use]
    pub fn with_governor(mut self, governor: Governor) -> Self {
        self.governor = Some(governor);
        self
    }

    /// Looks up or creates the lazy initialization cell for `slot`, releasing
    /// the registry lock immediately before any startup work runs.
    async fn instance_slot(&self, slot: InstanceSlot) -> StartedSlotCell {
        self.registry.lock().await.slot(slot)
    }

    /// Tracks a running [`PluginInstance`] under `name`, `digest` and
    /// `signer` so [`Self::enforce_revocations`] stops it at once if a
    /// revocation arrives.
    pub async fn track_instance(
        &self,
        name: String,
        digest: Option<String>,
        signer: Option<SignerIdentity>,
        instance: PluginInstance,
    ) {
        self.registry.lock().await.track_running(
            name,
            RunningInstance {
                digest,
                signer,
                instance,
            },
        );
    }

    /// Whether this live Run is currently using the Plugin `name` (either a
    /// running instance is tracked for it or any kind slot in the registry has
    /// been initialized for it, including Secret providers matched by Plugin
    /// name and external kinds; ADR 0033, issue 928).
    pub async fn is_using(&self, name: &str) -> bool {
        self.registry.lock().await.is_using(name)
    }

    /// Checks whether asking for Plugin `name` of kind `kind` is supported by
    /// this Run's Product (ADRs 0094 and 0098; issue 928). Refuses with
    /// `not_in_product` when `kind` is not carried by `self.product` (such as
    /// `sink` or `fetch_backend` on Collie) or when `name` is installed in the
    /// shared store with only kinds outside `self.product`.
    ///
    /// # Errors
    ///
    /// `not_in_product` when the requested kind or installed Plugin belongs to
    /// Foxhound and this Run runs on Collie.
    pub async fn check_product_kind(
        &self,
        name: &str,
        kind: &PluginKindName,
        product_version: &ProductVersion,
    ) -> Result<(), CallError> {
        let identity = crate::product::Identity {
            product_version: product_version.clone(),
            ..self.engine_identity.clone()
        };
        if !kind.in_product(self.product) {
            return Err(plugin_not_in_product(
                &identity,
                self.behind_gateway,
                name,
                std::slice::from_ref(kind),
                self.recipe.as_ref(),
            ));
        }
        let store = self.store.clone();
        let named = name.to_owned();
        if let Ok(installed) = self.owner.blocking(move || store.installed(&named)).await
            && !installed
                .manifest
                .kinds
                .iter()
                .any(|declared| declared.in_product(self.product))
        {
            let kinds: Vec<PluginKindName> = installed.manifest.kinds.into_iter().collect();
            return Err(plugin_not_in_product(
                &identity,
                self.behind_gateway,
                name,
                &kinds,
                self.recipe.as_ref(),
            ));
        }
        Ok(())
    }

    /// Stops every currently running instance whose digest or signer
    /// matches a revocation in `index`, evicts it from the Run's cache,
    /// and records `plugin_revoked` in the Audit log. Returns the names of
    /// the stopped Plugins.
    pub async fn enforce_revocations(&self, index: &PluginIndex) -> Vec<String> {
        let to_stop = self.registry.lock().await.take_revoked_and_evict(index);
        if !to_stop.is_empty() {
            let revoked: BTreeSet<&str> = to_stop.iter().map(|(name, _)| name.as_str()).collect();
            self.lacks_target_connections
                .lock()
                .await
                .retain(|(_, plugin_name), _| !revoked.contains(plugin_name.as_str()));
        }
        let mut stopped = Vec::with_capacity(to_stop.len());
        let now = self.clock.timestamp();
        for (name, matched) in to_stop {
            let mut audited = false;
            for (record, revocation) in matched {
                let error =
                    plugin_index::revoked_error(&name, record.digest.as_deref(), &revocation);
                record.instance.stop_with(error).await;
                if !audited && let Some(audit) = &self.audit {
                    plugin_index::audit_revocation(
                        audit,
                        &name,
                        record.digest.as_deref(),
                        &revocation,
                        Some(self.run_id.clone()),
                        true,
                        now,
                    )
                    .await;
                    audited = true;
                }
            }
            stopped.push(name);
        }
        stopped
    }

    /// The Extractor of the installed Plugin `name`, its instance started
    /// on the first call with its settings in the Run's `settings` and its
    /// environment valued from them, a secret field's reference resolved
    /// by the Run's `secrets`, once the engine's `probe` finds that this
    /// host confines a Plugin (ADR 0049).
    ///
    /// # Errors
    ///
    /// [`StartError::Secret`] for a secret field whose reference gives no
    /// value; otherwise [`StartError::Refused`]: `plugin_not_allowed` when
    /// the Operator policy does not let the Plugin load,
    /// `plugin_permission_denied` for a permission it needs as it starts
    /// that the policy has not approved, `setting_invalid` naming
    /// the field for settings the Plugin's schema refuses,
    /// `confinement_unavailable` naming the environment and its fix where
    /// this host cannot confine the instance, and
    /// `extractor_unavailable` when no Plugin of the Extractor kind is
    /// installed under `name`, or its instance cannot be set up; why is
    /// logged at `warn`. A Plugin that cannot launch fails its first call
    /// instead, as its instance answers.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe. Calls naming one Plugin wait on one start; dropping
    /// the call that starts it leaves the Plugin unstarted, and the next
    /// call starts it, as after a failed start.
    pub async fn extractor(
        &self,
        name: &str,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
    ) -> Result<RunExtractor, StartError> {
        if let Some(handlers) = &self.sdk_handlers
            && handlers.has(goodfetch_protocol::plugin::extractor::EXTRACTOR.name, name)
        {
            let kind = goodfetch_protocol::plugin::extractor::EXTRACTOR.name;
            if self
                .recorded_sdk_handlers
                .lock()
                .await
                .insert((kind.to_owned(), name.to_owned()))
            {
                self.record_sdk_handler(kind, name).await;
            }
            return Ok(RunExtractor::Sdk(SdkExtractor::new(
                name.to_owned(),
                handlers.client().clone(),
                self.clock,
            )));
        }
        let started = self
            .instance_slot(InstanceSlot::Extractor(name.to_owned()))
            .await;
        let extractor = started
            .get_or_try_init(|| async {
                self.start(name, settings, secrets, probe)
                    .await
                    .map(StartedSlot::Extractor)
            })
            .await?
            .as_extractor()
            .clone();
        Ok(RunExtractor::Process(extractor))
    }

    /// Resolves `name` as an Extractor from the store, translating a
    /// Foxhound-only Plugin (such as a Sink or Fetch backend on Collie) into
    /// `not_in_product` instead of `extractor_unavailable`.
    async fn resolve_extractor(&self, name: &str) -> Result<Installed, StartError> {
        let store = self.store.clone();
        let named = name.to_owned();
        let product = self.product;
        match self
            .owner
            .blocking(
                move || match store.resolve(&named, &PluginKindName::EXTRACT) {
                    Ok(installed) => Ok(installed),
                    Err(StoreError::Kind { .. }) => match store.installed(&named) {
                        Ok(other)
                            if !other
                                .manifest
                                .kinds
                                .iter()
                                .any(|kind| kind.in_product(product)) =>
                        {
                            let kinds: Vec<PluginKindName> =
                                other.manifest.kinds.into_iter().collect();
                            Err(Err(kinds))
                        }
                        _ => Err(Ok(StoreError::Kind {
                            name: named,
                            kind: PluginKindName::EXTRACT,
                        })),
                    },
                    Err(error) => Err(Ok(error)),
                },
            )
            .await
        {
            Ok(installed) => Ok(installed),
            Err(Ok(error)) => {
                tracing::warn!(extractor = name, %error, "an Extractor's Plugin cannot start");
                Err(StartError::Refused(unavailable(name)))
            }
            Err(Err(kinds)) => Err(StartError::Refused(plugin_not_in_product(
                &self.engine_identity,
                self.behind_gateway,
                name,
                &kinds,
                self.recipe.as_ref(),
            ))),
        }
    }

    /// The Secret provider of the installed Plugin claiming `scheme`, its
    /// instance started on the first call for that scheme.
    ///
    /// # Errors
    ///
    /// [`SecretStartError::NoScheme`] when no installed Secret provider declares
    /// `scheme`, [`SecretStartError::SchemeConflict`] when more than one does,
    /// or [`SecretStartError::Start`] for any policy, confinement, settings,
    /// secret or startup refusal.
    pub async fn secret_provider(
        &self,
        scheme: &str,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
    ) -> Result<ProcessSecretProvider, SecretStartError> {
        let started = self
            .instance_slot(InstanceSlot::SecretProvider(scheme.to_owned()))
            .await;
        let provider = started
            .get_or_try_init(|| async {
                self.start_secret_provider(scheme, settings, secrets, probe)
                    .await
                    .map(StartedSlot::SecretProvider)
            })
            .await?
            .as_secret_provider()
            .clone();
        Ok(provider)
    }

    /// Starts the Secret provider instance for `scheme`.
    async fn start_secret_provider(
        &self,
        scheme: &str,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
    ) -> Result<ProcessSecretProvider, SecretStartError> {
        let store = self.store.clone();
        let wanted = scheme.to_owned();
        let installed = self
            .owner
            .blocking(move || store.resolve_secret_scheme(&wanted))
            .await
            .map_err(|error| match error {
                StoreError::NoScheme(scheme) => SecretStartError::NoScheme(scheme),
                StoreError::SchemeConflict { scheme, existing } => {
                    SecretStartError::SchemeConflict { scheme, existing }
                }
                other => {
                    tracing::warn!(scheme, %other, "a Secret provider Plugin cannot be resolved");
                    SecretStartError::Start(StartError::Refused(secret_plugin_unavailable(scheme)))
                }
            })?;
        let name = installed.manifest.name.clone();
        let (instance, _, _) = self
            .start_instance(
                installed,
                settings,
                secrets,
                probe,
                secret_plugin_unavailable,
            )
            .await
            .map_err(SecretStartError::Start)?;
        Ok(ProcessSecretProvider::new(name, instance))
    }

    /// The process-Plugin Hook named `plugin_name`, started lazily on first
    /// call for `stage` (ADRs 0033, 0088 and 0104; issue 954).
    ///
    /// # Errors
    ///
    /// [`StartError::Secret`] when resolving a secret setting fails;
    /// [`StartError::Refused`] when the Plugin is missing, does not declare
    /// the `hook` kind or `stage`, is denied by Operator policy, fails
    /// settings validation, or cannot be confined on this host.
    pub async fn hook(
        &self,
        plugin_name: &str,
        hook_name: &str,
        stage: &HookStageName,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
    ) -> Result<ProcessHook, StartError> {
        let started = self
            .instance_slot(InstanceSlot::Hook(plugin_name.to_owned()))
            .await;
        let hook = started
            .get_or_try_init(|| async {
                self.start_hook(plugin_name, hook_name, stage, settings, secrets, probe)
                    .await
                    .map(|hook| StartedSlot::Hook(Box::new(hook)))
            })
            .await?
            .as_hook()
            .clone();
        if !hook.implements_stage(stage) {
            return Err(StartError::Refused(hook_failed(
                stage,
                hook_name,
                "HookStageUnsupported",
                &format!(
                    "the Plugin `{plugin_name}` does not declare Hook stage `{}` in its manifest",
                    stage.as_str()
                ),
                None,
            )));
        }
        Ok(hook)
    }

    async fn start_hook(
        &self,
        plugin_name: &str,
        hook_name: &str,
        stage: &HookStageName,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
    ) -> Result<ProcessHook, StartError> {
        let store = self.store.clone();
        let named = plugin_name.to_owned();
        let installed = self
            .owner
            .blocking(move || store.resolve(&named, &PluginKindName::HOOK))
            .await
            .map_err(|error| {
                tracing::warn!(plugin = plugin_name, hook = hook_name, %error, "a Hook Plugin cannot start");
                StartError::Refused(hook_failed(
                    stage,
                    hook_name,
                    "HookPluginUnavailable",
                    &format!("the Hook Plugin `{plugin_name}` is not installed or is not a Hook: {error}"),
                    None,
                ))
            })?;
        let stages = installed.manifest.hook_stages.clone();
        let stage_for_err = *stage;
        let hook_name_owned = hook_name.to_owned();
        let (instance, effects, _) = self
            .start_instance(installed, settings, secrets, probe, move |name| {
                hook_failed(
                    &stage_for_err,
                    &hook_name_owned,
                    "HookPluginUnavailable",
                    &format!("the Hook Plugin `{name}` could not start"),
                    None,
                )
            })
            .await?;
        Ok(ProcessHook::new(
            plugin_name.to_owned(),
            instance,
            effects,
            stages,
        ))
    }

    /// The Notification channel of the installed Plugin `plugin_name`, serving
    /// `notifications.channels.<channel_name>`, started lazily on first send
    /// (ADRs 0027 and 0033; issue 1023).
    ///
    /// # Errors
    ///
    /// [`StartError::Secret`] when resolving a secret setting fails;
    /// [`StartError::Refused`] when no Notification channel Plugin is
    /// installed under `plugin_name` (`notification_channel_unavailable`),
    /// Operator policy refuses it, settings fail validation, or the host
    /// cannot confine it.
    pub async fn notification_channel(
        &self,
        plugin_name: &str,
        channel_name: &str,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
    ) -> Result<ProcessNotificationChannel, StartError> {
        let started = self
            .instance_slot(InstanceSlot::NotificationChannel(plugin_name.to_owned()))
            .await;
        let channel = started
            .get_or_try_init(|| async {
                self.start_notification_channel(plugin_name, channel_name, settings, secrets, probe)
                    .await
                    .map(StartedSlot::NotificationChannel)
            })
            .await?
            .as_notification_channel()
            .clone();
        Ok(channel)
    }

    async fn start_notification_channel(
        &self,
        plugin_name: &str,
        channel_name: &str,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
    ) -> Result<ProcessNotificationChannel, StartError> {
        let store = self.store.clone();
        let named = plugin_name.to_owned();
        let installed = self
            .owner
            .blocking(move || store.resolve(&named, &PluginKindName::NOTIFICATION))
            .await
            .map_err(|error| {
                tracing::warn!(
                    plugin = plugin_name,
                    channel = channel_name,
                    %error,
                    "a Notification channel Plugin cannot start"
                );
                StartError::Refused(notification_unavailable(channel_name))
            })?;
        let channel_for_err = channel_name.to_owned();
        let (instance, _, _) = self
            .start_instance(installed, settings, secrets, probe, move |_| {
                notification_unavailable(&channel_for_err)
            })
            .await?;
        Ok(ProcessNotificationChannel::new(
            plugin_name.to_owned(),
            instance,
        ))
    }

    /// Starts the instance of the installed Plugin `name`, as
    /// [`Self::extractor`] tells: the host's confinement is checked before
    /// any setting is read, so a host that cannot confine the Plugin
    /// resolves none of its secrets.
    async fn start(
        &self,
        name: &str,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
    ) -> Result<ProcessExtractor, StartError> {
        let installed = self.resolve_extractor(name).await?;
        let (instance, _, confinement) = self
            .start_instance(installed, settings, secrets, probe, unavailable)
            .await?;
        Ok(ProcessExtractor::new(name.to_owned(), instance).with_confinement(confinement))
    }

    /// Shared instance startup path for any installed process Plugin: checks
    /// the index, admission policy, host confinement, settings/environment,
    /// `net.fetch` gate, language runtime, confinement setup and spend
    /// accounting, then launches and tracks the instance.
    async fn start_instance(
        &self,
        installed: Installed,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
        unavailable_error: impl Fn(&str) -> CallError,
    ) -> Result<(PluginInstance, Option<EffectsGate>, PluginConfinement), StartError> {
        self.start_instance_with_options(
            installed,
            settings,
            secrets,
            probe,
            unavailable_error,
            StartOptions::default(),
        )
        .await
    }

    async fn start_instance_with_options(
        &self,
        installed: Installed,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
        unavailable_error: impl Fn(&str) -> CallError,
        options: StartOptions<'_>,
    ) -> Result<(PluginInstance, Option<EffectsGate>, PluginConfinement), StartError> {
        Box::pin(self.start_instance_inner(
            installed,
            settings,
            secrets,
            probe,
            unavailable_error,
            options,
        ))
        .await
    }

    async fn start_instance_inner(
        &self,
        installed: Installed,
        settings: Option<&Resolved>,
        secrets: &RunSecrets,
        probe: &SandboxProbe,
        unavailable_error: impl Fn(&str) -> CallError,
        options: StartOptions<'_>,
    ) -> Result<(PluginInstance, Option<EffectsGate>, PluginConfinement), StartError> {
        let name = installed.manifest.name.clone();
        let cannot_start = |reason: &dyn std::fmt::Display| {
            tracing::warn!(plugin = %name, %reason, "a Plugin cannot start");
            StartError::Refused(unavailable_error(&name))
        };
        let defaults;
        let resolved = if let Some(settings) = settings {
            settings
        } else {
            defaults = resolve(&Layers::default(), self.product, self.product)
                .expect("invariant: the built-in defaults resolve");
            &defaults
        };
        let (origin, signer) = self
            .check_index(
                &name,
                installed.digest.as_deref(),
                installed.signer.as_ref(),
            )
            .await?;
        let entry = admitted(origin, resolved, &name, &installed, &unavailable_error)?;
        let network_level = installed.manifest.network_level;
        check_direct_approval(&name, network_level, origin, &entry)?;
        check_remote_fetch_vendor_approval(&name, &installed.manifest, origin, &entry)?;
        let (confinement, confinement_missing, reduced_confinement) = self
            .check_confinement(&name, network_level, origin, &entry, probe, options)
            .await?;
        let (given, layer) = plugin_settings::given(settings, &name);
        let (fetch, effects, environment, direct_destinations) = self
            .prepare_gate_and_environment(
                &name,
                PluginGateInput {
                    manifest: &installed.manifest,
                    approved: &entry.approved,
                    origin,
                    given,
                    layer,
                    resolved,
                },
                secrets,
                &cannot_start,
                options.forbid_network,
            )
            .await?;
        let resolved_runtime = self
            .resolve_runtime(
                &name,
                &installed.manifest.runtime,
                resolved,
                &unavailable_error,
            )
            .await?;
        let digest = installed.digest.clone();
        let (plugin, spend) = (
            self.build_launch(
                installed,
                environment,
                resolved_runtime,
                LaunchTarget {
                    name: &name,
                    folder_suffix: options.folder_suffix,
                    probe,
                    network_level,
                    resolved,
                    reduced_confinement,
                },
                &cannot_start,
            )
            .await?,
            self.spend
                .clone()
                .map(|accountant| PluginSpend::new(accountant).with_overrides(entry.spend)),
        );
        let instance = self.start_process_instance(plugin, fetch, spend, direct_destinations);
        self.record_started(
            StartedPlugin {
                name,
                network_level,
                origin,
                digest,
                signer,
                confinement,
                confinement_missing,
                layer,
            },
            instance.clone(),
        )
        .await;
        Ok((instance, effects, confinement))
    }

    fn start_process_instance(
        &self,
        plugin: SetUp,
        fetch: PluginFetch,
        spend: Option<PluginSpend>,
        direct_destinations: Vec<goodfetch_confinement::windows::broker::AllowedDestination>,
    ) -> PluginInstance {
        PluginInstance::start_with(
            &self.owner,
            instance::Plugin {
                launcher: plugin.launcher,
                launcher_env: plugin.launcher_env,
                launch: plugin.launch,
                manifest: plugin.manifest,
                product: self.product,
                fetch: Arc::new(fetch),
                clock: self.clock,
                spend,
            },
            Scope::Run(self.run_id.clone()),
            InstanceHooks {
                audit: self.audit.clone(),
                quarantine_notifier: self.quarantine_notifier.clone(),
                governor: self.governor.clone(),
                direct_destinations,
                ..InstanceHooks::default()
            },
        )
    }

    async fn build_launch(
        &self,
        installed: Installed,
        environment: BTreeMap<String, String>,
        resolved_runtime: Option<(PathBuf, PathBuf)>,
        target: LaunchTarget<'_>,
        cannot_start: &impl Fn(&dyn std::fmt::Display) -> StartError,
    ) -> Result<SetUp, StartError> {
        let LaunchTarget {
            name,
            folder_suffix,
            probe,
            network_level,
            resolved,
            reduced_confinement,
        } = target;
        let folder_name = match folder_suffix {
            Some(suffix) => format!("{}-{name}{suffix}", self.run_id),
            None => format!("{}-{name}", self.run_id),
        };
        let folder = self.instances.join(folder_name);
        let places = self.places.clone();
        let cache_root = self.cache.root().to_path_buf();
        let (launcher, is_helper) = self.select_launcher(probe, network_level, resolved).await?;
        self.owner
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
                    reduced_confinement,
                )
            })
            .await
            .map_err(|reason| cannot_start(&reason))
    }

    /// Selects the launcher executable for a process Plugin: the root-owned
    /// `goodfetch-sandbox` helper when the host requires it, otherwise the
    /// resolved `plugin-shim` executable (current executable, env var, or
    /// downloaded `EngineExecutable` pin, ADRs 0033, 0051 and 0115; issue 1077).
    async fn select_launcher(
        &self,
        probe: &SandboxProbe,
        network_level: NetworkLevel,
        resolved: &Resolved,
    ) -> Result<(PathBuf, bool), StartError> {
        let cache = BrowserCache::new(&self.cache, self.owner.blocking_threads()).with_verify(
            VerifyMode::of(resolved.get(&goodfetch_protocol::browser_cache::VERIFY)),
        );
        let fetching = if self.shim.needs_cache() {
            let fetching = Fetching::of(resolved, self.clock, &self.owner, None).await;
            Some(if self.strict_replay {
                fetching.force_offline()
            } else {
                fetching
            })
        } else {
            None
        };
        let (launcher, is_helper, held) = prepare::resolve_launcher(
            &self.owner,
            probe,
            &self.shim,
            &cache,
            fetching.as_ref(),
            self.clock.timestamp(),
            network_level,
        )
        .await
        .map_err(StartError::Refused)?;
        if let Some(held) = held {
            self.held_runtimes.lock().await.push(held);
        }
        Ok((launcher, is_helper))
    }

    /// Checks host confinement for `network_level`, permitting reduced
    /// confinement only for a first-party Plugin whose Operator policy sets
    /// `plugins.<name>.reduced_confinement = true` and only when
    /// `options.require_full_confinement` is `false` (ADR 0033; #4860).
    async fn check_confinement(
        &self,
        name: &str,
        network_level: NetworkLevel,
        origin: Origin,
        entry: &PluginEntry,
        probe: &SandboxProbe,
        options: StartOptions<'_>,
    ) -> Result<(PluginConfinement, Vec<String>, bool), StartError> {
        let reduced_prefix;
        let policy = if options.require_full_confinement {
            reduced_prefix = format!(
                "Extractor Plugin `{name}` cannot run under reduced confinement for content-type extraction"
            );
            ConfinementPolicy::FullOnly {
                content_type: options.content_type_for_unconfined,
                reduced_allowed: entry.reduced_confinement,
                reduced_message_prefix: &reduced_prefix,
            }
        } else {
            ConfinementPolicy::RunPolicy {
                origin,
                reduced_allowed: entry.reduced_confinement,
            }
        };
        prepare::verify_confinement(&self.owner, probe, network_level, name, policy)
            .await
            .map_err(StartError::Refused)
    }

    /// Audits a `direct` or reduced-confinement Plugin start, records the
    /// started Plugin for the Run report, and tracks the running instance for
    /// revocation enforcement.
    async fn record_started(&self, started: StartedPlugin, instance: PluginInstance) {
        if started.network_level == NetworkLevel::Direct {
            self.audit_direct_start(
                &started.name,
                started.origin,
                started.digest.as_deref(),
                started.layer,
            )
            .await;
        }
        if started.confinement == PluginConfinement::Reduced {
            self.audit_reduced_confinement(
                &started.name,
                started.network_level,
                started.digest.as_deref(),
                &started.confinement_missing,
                started.layer,
            )
            .await;
        }
        if let Some(recorder) = &self.run_recorder {
            recorder
                .record(PluginRun {
                    name: started.name.clone(),
                    form: PluginForm::Process,
                    kind: None,
                    origin: Some(started.origin),
                    digest: started.digest.clone(),
                    network_level: started.network_level.as_str().to_owned(),
                    confinement: started.confinement,
                    confinement_missing: started.confinement_missing,
                })
                .await;
        }
        self.track_instance(started.name, started.digest, started.signer, instance)
            .await;
    }

    /// Records an SDK handler used by this Run so `RunReport::plugins` lists
    /// it with form `sdk_handler`, its declared `kind`, and
    /// `confinement: unconfined` (ADRs 0016, 0033 and 0104).
    pub async fn record_sdk_handler(&self, kind: &str, name: &str) {
        if let Some(recorder) = &self.run_recorder {
            recorder
                .record(PluginRun {
                    name: name.to_owned(),
                    form: PluginForm::SdkHandler,
                    kind: Some(kind.to_owned()),
                    origin: None,
                    digest: None,
                    network_level: "unconfined".to_owned(),
                    confinement: PluginConfinement::Unconfined,
                    confinement_missing: Vec::new(),
                })
                .await;
        }
    }

    /// Audits and records a Bridge Sink (Airbyte destination or Singer target)
    /// started in a rootless container at `direct` network level so
    /// `RunReport::plugins` marks it as a Bridge Sink (ADRs 0016, 0026 and
    /// 0033).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the audit entry is recorded may skip recording
    /// the Bridge Sink row in `RunReport::plugins`.
    pub async fn record_bridge_sink(
        &self,
        name: &str,
        digest: &str,
        layer: Option<goodfetch_protocol::settings::SettingsLayer>,
    ) {
        self.audit_direct_start(name, Origin::ThirdParty, Some(digest), layer)
            .await;
        if let Some(recorder) = &self.run_recorder {
            recorder
                .record(PluginRun {
                    name: name.to_owned(),
                    form: PluginForm::BridgeSink,
                    kind: Some("sink".to_owned()),
                    origin: Some(Origin::ThirdParty),
                    digest: Some(digest.to_owned()),
                    network_level: NetworkLevel::Direct.as_str().to_owned(),
                    confinement: PluginConfinement::Container,
                    confinement_missing: Vec::new(),
                })
                .await;
        }
    }

    /// Validates the Plugin's settings, builds its [`PluginFetch`] gate,
    /// verifies configured destinations under ADR 0017 when `direct`, and
    /// resolves its environment variables (including Secrets).
    async fn prepare_gate_and_environment(
        &self,
        name: &str,
        input: PluginGateInput<'_>,
        secrets: &RunSecrets,
        cannot_start: &impl Fn(&dyn std::fmt::Display) -> StartError,
        forbid_network: bool,
    ) -> Result<
        (
            PluginFetch,
            Option<EffectsGate>,
            BTreeMap<String, String>,
            Vec<goodfetch_confinement::windows::broker::AllowedDestination>,
        ),
        StartError,
    > {
        let PluginGateInput {
            manifest,
            approved,
            origin,
            given,
            layer,
            resolved,
        } = input;
        let checked_settings = PluginSettings::checked(name, manifest, given, layer)
            .map_err(|invalid| StartError::Refused(invalid.into()))?;
        let (fetch, effects) = self
            .build_fetch(name, manifest, approved, origin, resolved, secrets)
            .map_err(|invalid| cannot_start(&invalid))?;
        let (fetch, effects) = if forbid_network {
            (fetch.forbid_network(), None)
        } else {
            (fetch, effects)
        };
        let direct_destinations = if manifest.network_level == NetworkLevel::Direct {
            fetch
                .check_direct_destinations(
                    checked_settings.values(),
                    checked_settings.secret_paths(),
                    origin,
                )
                .await
                .map_err(StartError::Refused)?
        } else {
            Vec::new()
        };
        let environment = checked_settings
            .environment(plugin_settings::EnvironmentContext {
                name,
                manifest,
                approved,
                plugin_origin: origin,
                secrets,
                run_id: &self.run_id,
                layer,
            })
            .await
            .map_err(|error| match error {
                EnvironmentError::Secret(error) => StartError::Secret(error),
                EnvironmentError::Denied(permission) => {
                    StartError::Refused(permission_denied(name, permission))
                }
                ungranted @ EnvironmentError::Ungranted { .. } => cannot_start(&ungranted),
            })?;
        Ok((fetch, effects, environment, direct_destinations))
    }

    /// Records `plugin_direct_started` in the Audit log when a Plugin starts
    /// at network level `direct` (ADR 0033, issue 855).
    async fn audit_direct_start(
        &self,
        name: &str,
        origin: Origin,
        digest: Option<&str>,
        layer: Option<goodfetch_protocol::settings::SettingsLayer>,
    ) {
        let Some(audit) = &self.audit else {
            return;
        };
        let mut details = json!({
            "plugin": name,
            "origin": origin,
            "network_level": NetworkLevel::Direct.as_str(),
        });
        if let Some(digest) = digest {
            details["digest"] = json!(digest);
        }
        let audit_origin = AuditOrigin {
            actor: Actor::Engine,
            surface: None,
            layer,
            run_id: Some(self.run_id.clone()),
        };
        if let Err(error) = audit
            .record(
                &audit_origin,
                &PLUGIN_DIRECT_STARTED,
                details,
                self.clock.timestamp(),
            )
            .await
        {
            tracing::warn!(
                plugin = name,
                %error,
                "could not record `plugin_direct_started` in the Audit log"
            );
        }
    }

    /// Records `plugin_reduced_confinement` in the Audit log when a first-party
    /// Plugin starts under Operator-approved reduced confinement (ADR 0033,
    /// issue 948).
    async fn audit_reduced_confinement(
        &self,
        name: &str,
        network_level: NetworkLevel,
        digest: Option<&str>,
        confinement_missing: &[String],
        layer: Option<goodfetch_protocol::settings::SettingsLayer>,
    ) {
        let Some(audit) = &self.audit else {
            return;
        };
        let mut details = json!({
            "plugin": name,
            "origin": Origin::FirstParty,
            "network_level": network_level.as_str(),
            "confinement_missing": confinement_missing,
        });
        if let Some(digest) = digest {
            details["digest"] = json!(digest);
        }
        let audit_origin = AuditOrigin {
            actor: Actor::Engine,
            surface: None,
            layer,
            run_id: Some(self.run_id.clone()),
        };
        if let Err(error) = audit
            .record(
                &audit_origin,
                &PLUGIN_REDUCED_CONFINEMENT,
                details,
                self.clock.timestamp(),
            )
            .await
        {
            tracing::warn!(
                plugin = name,
                %error,
                "could not record `plugin_reduced_confinement` in the Audit log"
            );
        }
    }

    /// Builds a Plugin's [`PluginFetch`] wired with Secret insertion and the
    /// Run's [`EffectsGate`] (when an Effect journal is attached).
    fn build_fetch(
        &self,
        name: &str,
        manifest: &PluginManifest,
        approved: &goodfetch_protocol::plugin::approvals::Approvals,
        origin: Origin,
        resolved: &Resolved,
        secrets: &RunSecrets,
    ) -> Result<(PluginFetch, Option<EffectsGate>), crate::egress::InvalidEntry> {
        let mut fetch = PluginFetch::of(resolved, name, self.clock, self.owner.blocking_threads())?
            .with_target_connections(origin == Origin::FirstParty || approved.target_connections)
            .inserting(Inserting::new(
                name,
                (manifest, approved),
                resolved,
                secrets.clone(),
                self.run_id.clone(),
            ));
        let mut effects = None;
        if let Some(journal) = &self.effects_journal {
            let page_policy = fetch.page_policy().clone();
            let gate = EffectsGate::new(
                name.to_owned(),
                manifest.clone(),
                approved.clone(),
                page_policy,
                self.audit.clone(),
                self.run_id.clone(),
                self.clock,
                journal.clone(),
            );
            fetch = fetch.with_effects(gate.clone());
            effects = Some(gate);
        }
        if let Some(streams) = &self.streams {
            fetch = fetch.with_streams(streams.clone());
        }
        Ok((fetch, effects))
    }

    /// Checks the cached Plugin index for revocations and expiry, auditing
    /// any revocation refusal, and returns the Plugin's [`Origin`] and
    /// resolved [`SignerIdentity`] (from the installed store record or the
    /// index entry matching `(name, digest)`).
    async fn check_index(
        &self,
        name: &str,
        digest: Option<&str>,
        signer: Option<&SignerIdentity>,
    ) -> Result<(Origin, Option<SignerIdentity>), StartError> {
        prepare::check_index(
            self.index_store.clone(),
            prepare::IndexCheck {
                owner: &self.owner,
                audit: self.audit.as_ref(),
                run_id: Some(self.run_id.clone()),
                now: self.clock.timestamp(),
                name,
                digest,
                signer,
            },
            &unavailable,
        )
        .await
        .map_err(StartError::Refused)
    }

    /// Resolves and locks a Plugin's declared language runtime from the shared
    /// cache, refusing with `artifact_unavailable_offline` under
    /// `egress.offline` when absent without attempting a download.
    async fn resolve_runtime(
        &self,
        name: &str,
        runtime: &Runtime,
        resolved: &Resolved,
        unavailable_error: &impl Fn(&str) -> CallError,
    ) -> Result<Option<(PathBuf, PathBuf)>, StartError> {
        let offline = resolved
            .effective(&EGRESS_OFFLINE)
            .filter(|effective| effective.value == Value::Bool(true))
            .map(|effective| effective.layer);
        let cache = BrowserCache::new(&self.cache, self.owner.blocking_threads()).with_verify(
            VerifyMode::of(resolved.get(&goodfetch_protocol::browser_cache::VERIFY)),
        );
        let resolved_rt = prepare::resolve_runtime(
            prepare::RuntimeRequest {
                owner: &self.owner,
                store: &self.store,
                cache: &cache,
                now: self.clock.timestamp(),
                name,
                runtime,
                offline,
                missing_log: "a Plugin's declared language runtime is not in the runtime cache; run `plugin add` first",
            },
            unavailable_error,
        )
        .await
        .map_err(StartError::Refused)?;
        if let Some((held, files, executable)) = resolved_rt {
            self.held_runtimes.lock().await.push(held);
            Ok(Some((files, executable)))
        } else {
            Ok(None)
        }
    }

    /// Checks that a Plugin of the Extractor kind is installed under
    /// `name`, or registered as an SDK handler on this Connection: nothing starts.
    ///
    /// # Errors
    ///
    /// Why the store holds no such Plugin, which names it and no path.
    pub async fn check_extractor(&self, name: &str) -> Result<(), StoreError> {
        self.check_kind(name, &PluginKindName::EXTRACT).await
    }

    /// Checks that a Challenge solver Plugin is installed under `name`, or
    /// registered as an SDK handler on this Connection: nothing starts
    /// (ADRs 0033 and 0104).
    ///
    /// # Errors
    ///
    /// Why the store holds no such Plugin, which names it and no path.
    pub async fn check_challenge_solver(&self, name: &str) -> Result<(), StoreError> {
        self.check_kind(name, &PluginKindName::CHALLENGE).await
    }

    async fn check_kind(&self, name: &str, kind: &PluginKindName) -> Result<(), StoreError> {
        if self
            .sdk_handlers
            .as_ref()
            .is_some_and(|handlers| handlers.has(kind.as_str(), name))
        {
            return Ok(());
        }
        let store = self.store.clone();
        let name = name.to_owned();
        let expected = *kind;
        self.owner
            .blocking(move || store.resolve(&name, &expected).map(drop))
            .await
    }
}

/// Why a Plugin's instance does not start.
#[derive(Debug)]
pub enum StartError {
    /// The call's failure: its settings refused, or the Plugin unavailable.
    Refused(CallError),
    /// A secret field's reference gave no value, which the caller answers
    /// as any Secret's failure.
    Secret(SecretError),
}

/// Why a Secret provider Plugin's instance does not start.
#[derive(Debug)]
pub enum SecretStartError {
    /// No installed Secret provider Plugin declares the requested scheme.
    NoScheme(String),
    /// More than one installed Secret provider Plugin claims the scheme.
    SchemeConflict {
        /// The conflicting scheme.
        scheme: String,
        /// The installed Plugins claiming it.
        existing: String,
    },
    /// Any other start refusal or secret-resolution failure.
    Start(StartError),
}

/// Generic unavailable error for a Secret provider Plugin that could not
/// start (translated to `secret_unavailable` by the Secret provider driver).
fn secret_plugin_unavailable(name: &str) -> CallError {
    CallError::new(
        &goodfetch_protocol::secrets::SECRET_UNAVAILABLE,
        format!(
            "The Secret provider Plugin `{name}` could not start; why is in the log at `warn`."
        ),
        &(),
    )
}

/// The Operator policy's entry for the Plugin `name` in `resolved`, a Run's
/// settings, once it lets `installed` load: a Plugin from the store counts
/// as third-party until its origin is recorded (issue 911), so it loads
/// only when the entry allows it, at the digest the entry pins.
///
/// # Errors
///
/// `plugin_not_allowed` naming why.
pub(crate) fn admitted(
    origin: Origin,
    resolved: &Resolved,
    name: &str,
    installed: &Installed,
    unavailable_error: &impl Fn(&str) -> CallError,
) -> Result<PluginEntry, StartError> {
    let entry = match &resolved.value(&PLUGINS)[name] {
        Value::Null => PluginEntry::default(),
        entry => PluginEntry::read(entry).map_err(|reason| {
            tracing::warn!(plugin = name, %reason, "a Plugin's entry does not read");
            StartError::Refused(unavailable_error(name))
        })?,
    };
    let found = installed.digest.as_deref();
    admit(origin, entry.allow, entry.digest.as_deref(), found).map_err(|refusal| {
        let (pinned, found, field) = match &refusal {
            PluginRefusal::Digest { pinned } => {
                (Some(pinned.clone()), found.map(str::to_owned), "digest")
            }
            PluginRefusal::NotAllowed | PluginRefusal::Denied => (None, None, "allow"),
        };
        let details = PluginNotAllowedDetails {
            plugin: name.to_owned(),
            reason: refusal.reason(),
            pinned,
            found,
            fix: fix(name, field),
        };
        StartError::Refused(CallError::new(
            &PLUGIN_NOT_ALLOWED,
            format!("the Plugin `{name}` cannot load: {refusal}"),
            &details,
        ))
    })?;
    Ok(entry)
}

/// Refuses a non-first-party `direct` Plugin whose Operator policy does not
/// explicitly approve `Permission::Direct` (ADR 0033, issue 855).
fn check_direct_approval(
    name: &str,
    network_level: NetworkLevel,
    origin: Origin,
    entry: &PluginEntry,
) -> Result<(), StartError> {
    if network_level == NetworkLevel::Direct
        && origin != Origin::FirstParty
        && !entry.approved.covers(&Permission::Direct)
    {
        return Err(StartError::Refused(permission_denied(
            name,
            Permission::Direct,
        )));
    }
    Ok(())
}

/// Refuses a non-first-party `fetch` Plugin whose manifest requires
/// [`Permission::RemoteFetchVendor`] when Operator policy has not approved it
/// (ADR 0033, issue 1108).
fn check_remote_fetch_vendor_approval(
    name: &str,
    manifest: &PluginManifest,
    origin: Origin,
    entry: &PluginEntry,
) -> Result<(), StartError> {
    if origin != Origin::FirstParty
        && Permission::needed_by(manifest).contains(&Permission::RemoteFetchVendor)
        && !entry.approved.covers(&Permission::RemoteFetchVendor)
    {
        return Err(StartError::Refused(permission_denied(
            name,
            Permission::RemoteFetchVendor,
        )));
    }
    Ok(())
}

/// Per-start overrides for [`RunPlugins::start_instance_with_options`].
#[derive(Clone, Copy, Default)]
struct StartOptions<'a> {
    /// Refuse reduced confinement and require full host confinement (#4860).
    require_full_confinement: bool,
    /// Forbid every outbound network call back (`net.fetch` and `net.connect`)
    /// at the [`PluginFetch`] gate (#4860).
    forbid_network: bool,
    /// Content type carried in `extractor_unconfined` details when full
    /// confinement is required.
    content_type_for_unconfined: Option<&'a str>,
    /// Optional suffix appended to the instance temporary folder name
    /// (`{run_id}-{name}{folder_suffix}`) so distinct instances of a Plugin
    /// within one Run never collide on the same working folder.
    folder_suffix: Option<&'a str>,
}

/// Facts about a process Plugin instance that just started, recorded into the
/// Audit log and `run_plugins`.
struct StartedPlugin {
    name: String,
    network_level: NetworkLevel,
    origin: Origin,
    digest: Option<String>,
    signer: Option<SignerIdentity>,
    confinement: PluginConfinement,
    confinement_missing: Vec<String>,
    layer: Option<goodfetch_protocol::settings::SettingsLayer>,
}

/// What starts one instance, set up on the blocking policy.
pub(crate) struct SetUp {
    pub(crate) launcher: PathBuf,
    pub(crate) launcher_env: Vec<(String, String)>,
    pub(crate) launch: Launch,
    pub(crate) manifest: PluginManifest,
}

/// Sets up the instance of `installed`, an Extractor, with `environment`,
/// its folder `folder`, under `places`. Its error is the log's text, which
/// may name paths.
#[expect(
    clippy::disallowed_methods,
    reason = "called on the tasks module's blocking policy, never on an async worker"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "internal blocking setup helper assembling a Plugin launch from resolved values"
)]
pub(crate) fn set_up(
    installed: Installed,
    environment: BTreeMap<String, String>,
    resolved_runtime: Option<(PathBuf, PathBuf)>,
    folder: &Path,
    places: Option<&Places>,
    cache_root: &Path,
    launcher: PathBuf,
    is_helper: bool,
    reduced_confinement: bool,
) -> Result<SetUp, String> {
    let places =
        places.ok_or("the engine's environment names no home folder to confine it from")?;
    std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    let canonical = |path: &Path| std::fs::canonicalize(path).map_err(|error| error.to_string());
    let bundle = canonical(&installed.bundle)?;
    let folder = canonical(folder)?;
    let (runtime_folder, program, args) = match resolved_runtime {
        Some((files, executable)) => {
            let runtime_dir = canonical(&files)?;
            let entrypoint = bundle.join(&installed.manifest.entrypoint);
            (
                Some(runtime_dir),
                canonical(&executable)?,
                vec![entrypoint.to_string_lossy().into_owned()],
            )
        }
        None => (
            None,
            bundle.join(&installed.manifest.entrypoint),
            Vec::new(),
        ),
    };
    let instance = Instance {
        bundle,
        runtime: runtime_folder,
        folders: vec![folder.clone()],
        env: environment,
    };
    let policy =
        Policy::of(&installed.manifest, &instance, places).map_err(|error| error.to_string())?;
    let launcher_env = if is_helper {
        vec![
            (
                goodfetch_protocol::settings::HOME_VARIABLE.to_owned(),
                places.goodfetch_home.to_string_lossy().into_owned(),
            ),
            (
                goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE.to_owned(),
                cache_root.to_string_lossy().into_owned(),
            ),
        ]
    } else {
        Vec::new()
    };
    Ok(SetUp {
        launcher,
        launcher_env,
        launch: Launch {
            policy,
            program,
            args,
            folder,
            proxy_relay: None,
            proxy_loopback: None,
            windows_broker: None,
            reduced_confinement,
        },
        manifest: installed.manifest,
    })
}

/// Checks whether an installed Plugin `name` in `store_folder` declares only
/// kinds that `product` lacks (such as `sink` or `fetch_backend` on Collie),
/// returning its unsupported kinds when so (ADRs 0094 and 0098; issue 928).
#[must_use]
pub fn unsupported_only_kinds(
    store_folder: PathBuf,
    name: &str,
    product: Product,
) -> Option<Vec<PluginKindName>> {
    let store = PluginStore::new(store_folder);
    let installed = store.installed(name).ok()?;
    if installed
        .manifest
        .kinds
        .iter()
        .any(|kind| kind.in_product(product))
    {
        return None;
    }
    Some(installed.manifest.kinds.into_iter().collect())
}

/// Constructs a `not_in_product` [`CallError`] when a Collie Run or a
/// Collie-named Recipe run asks for a Foxhound-only Plugin or Plugin kind
/// (ADRs 0094, 0096 and 0098; issue 928).
#[must_use]
pub fn plugin_not_in_product(
    identity: &crate::product::Identity,
    behind_gateway: bool,
    name: &str,
    kinds: &[PluginKindName],
    recipe: Option<&RunRecipe>,
) -> CallError {
    let listed = kinds
        .iter()
        .map(PluginKindName::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let requested = format!("plugin {name} (kind: {listed})");
    let (message, details) = match recipe {
        Some(recipe) if !recipe.product.contains(Product::Foxhound) => identity
            .not_in_product_for_recipe(
                &recipe.name,
                recipe.product,
                &requested,
                Product::Foxhound,
                behind_gateway,
            ),
        _ => identity.not_in_product(
            crate::product::Requested::Name(&requested),
            Product::Foxhound,
            behind_gateway,
        ),
    };
    CallError::new(&NOT_IN_PRODUCT, message, &details)
}

#[cfg(test)]
mod tests;
