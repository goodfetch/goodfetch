//! `plugin.add` (ADR 0033, issue 889): a person's answer (ADR 0099) that
//! installs a Plugin from the OCI reference it is given and pins the digest
//! of its image index in the Plugin lockfile, `goodfetch-plugins.lock`,
//! beside the project's configuration or in the Goodfetch home's
//! configuration folder.
//!
//! The lockfile is read before anything is pulled: a name it pins to
//! another digest is refused with `plugin_digest_mismatch`, a Plugin the
//! store holds that it does not pin with `plugin_installed`, and a Plugin
//! it pins to the same digest that the store holds is answered again
//! without a pull. The lockfile is written only once the Plugin is in the
//! store.
//!
//! The answer states each permission the Plugin's manifest declares. With
//! `approve` (issue 900), given once the person saw them, the Operator
//! policy's `plugins.<name>` entry allows the Plugin, pins it to the
//! digest and approves each permission, recorded in the Audit log as
//! `plugin_approved`; a policy managed elsewhere is left as it is and the
//! answer carries the entry to add there.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use goodfetch_protocol::browser_cache::{
    ARTIFACT_DOWNLOAD_FAILED, ARTIFACT_UNAVAILABLE_OFFLINE, ArtifactDownloadFailedDetails,
    ArtifactId, ArtifactKind, ArtifactUnavailableOfflineDetails,
};
use goodfetch_protocol::checkpoint::{FILE_WRITE_FAILED, FileWriteFailedDetails, WriteSide};
use goodfetch_protocol::egress::EGRESS_OFFLINE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::plugin::add::{
    AttestationFailureReason, PLUGIN_ADD, PLUGIN_ARTIFACT_REFUSED, PLUGIN_DIGEST_MISMATCH,
    PLUGIN_INSTALLED, PluginAddParams, PluginAdded, PluginApproval, PluginDigestMismatchDetails,
};
use goodfetch_protocol::plugin::approvals::{
    Approvals, Origin, PLUGIN_APPROVED, Permission, StatedPermission, stated,
};
use goodfetch_protocol::plugin::index::{PluginIndex, SignerIdentity};
use goodfetch_protocol::plugin::lockfile::{LockedPlugin, PluginLockfile};
use goodfetch_protocol::plugin::settings::{PLUGINS, PluginEntry};
use goodfetch_protocol::settings::{SettingLimit, SettingsLayer};
use goodfetch_saved_file::{os_code, reason_of};
use indexmap::IndexSet;
use serde_json::{Map, Value, json};

use crate::browser_cache::{BrowserCache, CacheLocation, VerifyMode};
use crate::call_error::CallError;
use crate::composition::{CallContext, Handler};
use crate::config;
use crate::pinned_download::Fetching;
use crate::plugin_index::PluginIndexStore;
use crate::plugin_install::{self, AttestationFetchError, InstallError, PullFailure};
use crate::plugin_lockfile;
use crate::plugin_oci::Reference;
use crate::plugin_provenance::{self, AttestationTrustRoot, AttestationVerdict, ResolveError};
use crate::plugin_runtime::{self, RuntimeCatalog};
use crate::plugin_store::{Installed, PluginStore, StoreError};
use crate::secrets;
use crate::settings::{Opening, Resolved, rewrite};
use crate::settings_editor::{self, Change, SettingsEditor};
use crate::settings_error::settings_error;
use crate::tasks::BlockingThreads;

/// Shared dependencies injected into [`add_checked`] and
/// [`crate::plugin_update::update_checked`] for Plugin installation and update
/// transactions (ADRs 0033 and 0059).
pub struct InstallEnv<'a> {
    /// Provenance policy and trust root.
    pub provenance: &'a ProvenancePolicy<'a>,
    /// Outbound artifact downloader.
    pub fetching: &'a Fetching,
    /// Blocking pool handle.
    pub blocking: &'a BlockingThreads,
    /// Installed Plugin store.
    pub store: &'a PluginStore,
    /// Project lockfile path.
    pub lockfile: &'a Path,
    /// Shared runtime/browser artifact cache.
    pub cache: &'a BrowserCache,
    /// Language runtime catalog.
    pub catalog: &'a RuntimeCatalog,
    /// Clock timestamp for cache and index checks.
    pub now: jiff::Timestamp,
}

/// How [`commit_staged`] installs a staged Plugin and updates its lockfile.
pub(crate) enum CommitMode {
    /// Fresh install via `plugin.add`; skips rewriting the lockfile if the
    /// digest was already pinned.
    Add { pinned: bool },
    /// In-place replacement via `plugin.update`.
    Replace,
}

/// Verified metadata for committing one staged Plugin release.
pub(crate) struct StagedCommit<'a> {
    pub(crate) reference: &'a Reference,
    pub(crate) name: &'a str,
    pub(crate) digest: &'a str,
    pub(crate) verified_signer: Option<&'a SignerIdentity>,
    pub(crate) mode: CommitMode,
}

/// Provenance and index inputs used by `plugin.add` and `plugin.update` for look-alike
/// name protection and provenance attestation verification (ADR 0033,
/// issue 916).
pub struct ProvenancePolicy<'a> {
    /// The cached Plugin index, when available.
    pub index: Option<&'a PluginIndex>,
    /// Resolved settings holding any Operator policy exact-digest allowance.
    pub settings: Option<&'a Resolved>,
    /// Trust root for verifying provenance attestation signatures.
    pub trust: &'a AttestationTrustRoot,
}

/// The `plugin.*` handlers.
pub(crate) fn handlers() -> [Handler; 1] {
    [Handler::new(&PLUGIN_ADD, add_operation)]
}

/// Dependencies opened for a `plugin.add` or `plugin.update` RPC call.
pub(crate) struct InstallContext {
    pub(crate) lockfile: std::path::PathBuf,
    pub(crate) resolved: Resolved,
    pub(crate) fetching: Fetching,
    pub(crate) blocking: BlockingThreads,
    pub(crate) store: PluginStore,
    pub(crate) cache: BrowserCache,
    pub(crate) catalog: RuntimeCatalog,
    pub(crate) now: jiff::Timestamp,
    pub(crate) cached_index: Option<PluginIndex>,
}

/// Opens the lockfile path, settings, HTTP fetcher, store, runtime cache and
/// cached Plugin index for a `plugin.add` or `plugin.update` call.
pub(crate) async fn open_install_context(
    project: Option<goodfetch_protocol::settings::ProjectSettings>,
    context: &CallContext,
) -> Result<InstallContext, CallError> {
    let engine = context.engine();
    let lockfile = plugin_lockfile::path(
        project.as_ref(),
        engine.settings().files().user_configuration(),
    );
    let (settings, _) = engine
        .settings()
        .open(Opening {
            project,
            registered: context.registered_settings().clone(),
            acting_for_model: context.surface().acts_for_model(),
            exposed: context.exposed(),
            ..Opening::default()
        })
        .await
        .map_err(|error| settings_error(&error, context))?;
    let fetching = Fetching::of(
        settings.resolved(),
        engine.clock(),
        engine.owner(),
        Some(engine.secret_driver()),
    )
    .await;
    let blocking = engine.owner().blocking_threads();
    let store = PluginStore::new(engine.home().plugins());
    let location = CacheLocation::new(
        engine.home().root(),
        engine.home().browsers_path().map(Path::to_path_buf),
    );
    let cache = BrowserCache::new(&location, blocking.clone()).with_verify(VerifyMode::of(
        settings
            .resolved()
            .get(&goodfetch_protocol::browser_cache::VERIFY),
    ));
    let catalog = RuntimeCatalog::built_in();
    let now = engine.clock().timestamp();
    let index_folder = engine.home().plugin_index();
    let cached_index = blocking
        .run(move || {
            PluginIndexStore::new(index_folder)
                .status(now)
                .ok()
                .and_then(|status| status.index().cloned())
        })
        .await;
    Ok(InstallContext {
        lockfile,
        resolved: settings.resolved().clone(),
        fetching,
        blocking,
        store,
        cache,
        catalog,
        now,
        cached_index,
    })
}

async fn add_operation(
    params: PluginAddParams,
    context: CallContext,
) -> Result<PluginAdded, CallError> {
    let ctx = open_install_context(params.project, &context).await?;
    let provenance = ProvenancePolicy {
        index: ctx.cached_index.as_ref(),
        settings: Some(&ctx.resolved),
        trust: context.engine().plugin_attestation_trust_root(),
    };
    let env = InstallEnv {
        provenance: &provenance,
        fetching: &ctx.fetching,
        blocking: &ctx.blocking,
        store: &ctx.store,
        lockfile: &ctx.lockfile,
        cache: &ctx.cache,
        catalog: &ctx.catalog,
        now: ctx.now,
    };
    let mut added = add_checked(&params.reference, &env).await?;
    if params.approve {
        added.approval = approve(&added, &context).await?;
    }
    Ok(added)
}

/// Writes the person's approval of the Plugin `added` into the Operator
/// policy's `plugins.<name>` entry (ADR 0033): allowed, pinned to its
/// digest and each permission it declares approved, the entry's own
/// `settings` kept, recorded in the Audit log as `plugin_approved`. A
/// policy managed elsewhere is left as it is, and the entry to add there
/// is answered instead.
///
/// # Errors
///
/// The settings editor's refusals: `setting_invalid` for a policy that
/// does not read, and an internal error for a file that cannot be read or
/// written, or an approval written that the Audit log cannot record.
async fn approve(
    added: &PluginAdded,
    context: &CallContext,
) -> Result<Option<PluginApproval>, CallError> {
    approve_permissions(
        added.name.clone(),
        added.digest.clone(),
        added.permissions.clone(),
        ApprovalScope::Add,
        context,
    )
    .await
}

/// Adding approves loading and every stated permission. Updating approves
/// only the permissions added or widened in the diff (ADR 0033).
pub(crate) enum ApprovalScope {
    Add,
    Update {
        changes: BTreeSet<Permission>,
        pinned: bool,
    },
}

/// Intersect unchanged requests with the current grants. Overlapping domains
/// can name the same narrower grant, so record it once in declaration order.
fn approved_update(
    requested: Vec<StatedPermission>,
    previous: &Approvals,
    changes: &BTreeSet<Permission>,
) -> Vec<StatedPermission> {
    let mut granted = IndexSet::new();
    for item in requested {
        let permission = item.permission;
        if changes.contains(&permission) || previous.covers(&permission) {
            granted.insert(permission);
            continue;
        }
        // Only these two permissions use the domain matcher at call time.
        match permission {
            Permission::Effects { domain } => {
                retain_domain(&mut granted, domain, &previous.effects, |domain| {
                    Permission::Effects { domain }
                });
            }
            Permission::PageScript { domain } => {
                retain_domain(&mut granted, domain, &previous.page_script, |domain| {
                    Permission::PageScript { domain }
                });
            }
            _ => {}
        }
    }
    granted.into_iter().map(stated).collect()
}

fn retain_domain(
    granted: &mut IndexSet<Permission>,
    domain: String,
    previous: &BTreeSet<String>,
    permission: fn(String) -> Permission,
) {
    if previous
        .iter()
        .any(|entry| secrets::allowed(&domain, std::slice::from_ref(entry)))
    {
        granted.insert(permission(domain));
    } else {
        // A grant for a subdomain cannot authorize its parent.
        granted.extend(
            previous
                .iter()
                .filter(|entry| secrets::allowed(entry, std::slice::from_ref(&domain)))
                .cloned()
                .map(permission),
        );
    }
}

/// Writes or proposes the approved subset of the target permissions,
/// recording that same subset in the Audit log when written. Returns
/// `None` if the Operator withdrew the target's exact digest allowance.
pub(crate) async fn approve_permissions(
    name: String,
    digest: String,
    mut permissions: Vec<StatedPermission>,
    scope: ApprovalScope,
    context: &CallContext,
) -> Result<Option<PluginApproval>, CallError> {
    let path = context.engine().settings().files().operator_policy();
    let policy = path.display().to_string();
    SettingsEditor::of(context)
        .edit(move |draft| {
            let layer = SettingsLayer::OperatorPolicy;
            let held = draft.operator_policy()?;
            let mut plugins = match held.settings.get(PLUGINS.name) {
                Some(Value::Object(plugins)) => plugins.clone(),
                _ => Map::new(),
            };
            let existing = plugins
                .get(&name)
                .and_then(|entry| PluginEntry::read(entry).ok())
                .unwrap_or_default();
            // Read grants under the editor's lock so an update cannot
            // restore a permission revoked while the artifact downloaded.
            let allow = match scope {
                ApprovalScope::Add => Some(true),
                ApprovalScope::Update { changes, pinned } => {
                    if pinned
                        && (existing.allow != Some(true)
                            || existing.digest.as_ref() != Some(&digest))
                    {
                        // The store and lockfile already changed. Leave the
                        // Operator's later decision and the Audit log intact.
                        return Ok(Change::Kept(None));
                    }
                    permissions = approved_update(permissions, &existing.approved, &changes);
                    existing.allow
                }
            };
            let mut approved = Approvals::default();
            for stated in &permissions {
                approved.approve(&stated.permission);
            }
            let details = json!({
                "plugin": name,
                "digest": digest,
                "permissions": permissions,
            });
            let entry = PluginEntry {
                allow,
                digest: Some(digest),
                approved,
                ..existing
            };
            let entry = serde_json::to_value(&entry)
                .expect("invariant: a Plugin's entry serializes to JSON");
            if held.managed.is_some() {
                let key = format!("{}.{name}", PLUGINS.name);
                return Ok(Change::Kept(Some(PluginApproval::Managed {
                    entry: rewrite("", "settings", &key, &entry)?,
                })));
            }
            plugins.insert(name, entry);
            draft.set(layer, "settings", PLUGINS.name, &Value::Object(plugins))?;
            Ok::<_, settings_editor::Refused>(Change::Made {
                answer: Some(PluginApproval::Written { policy }),
                layer,
                kind: &PLUGIN_APPROVED,
                details,
            })
        })
        .await
        .map_err(|refused| config::edit_error(refused, context))
}

/// Resolves `raw_reference` against `provenance.index` (refusing look-alike
/// names without an exact digest with `plugin_name_ambiguous`), verifies the
/// artifact's provenance attestation against the index-recorded signer
/// (unless Operator policy in `provenance.settings` explicitly allows the
/// exact digest), pulls and stages the bundle, fetches any declared language
/// runtime into `cache`, commits to `store`, and pins the Plugin (including
/// its verified signer identity) in `lockfile`.
///
/// # Errors
///
/// `plugin_name_ambiguous` (`ProgramError`) for a look-alike or ambiguous
/// name without an exact digest, `plugin_attestation_invalid` for a missing
/// or mismatching provenance attestation without an Operator policy
/// exact-digest allowance.
///
/// `plugin_lockfile_invalid` or `format_version_unsupported` for a
/// lockfile the engine does not read, `plugin_digest_mismatch` when it
/// pins the Plugin's name to another digest, `plugin_installed` when the
/// store holds the Plugin and the lockfile does not pin it,
/// `artifact_unavailable_offline` and `artifact_download_failed` for a
/// pull that did not happen or failed, `plugin_artifact_refused` for an
/// artifact the engine refuses, and `file_write_failed` when the store or
/// the lockfile cannot be written. A failure before the rename leaves the
/// lockfile unchanged. If syncing its folder fails after the rename, the
/// new pin may already be visible.
///
/// # Cancel safety
///
/// Dropping the future before the bundle's unpack leaves the store and
/// the lockfile as they were. Past it, the Plugin may be in the store and
/// not pinned, which a later `plugin.add` refuses with `plugin_installed`.
pub async fn add_checked(
    raw_reference: &str,
    env: &InstallEnv<'_>,
) -> Result<PluginAdded, CallError> {
    let resolved_ref = env.provenance.resolve(raw_reference)?;
    let reference = resolved_ref.reference();
    let name = reference.plugin().to_owned();
    let digest = reference.index().to_string();
    let mut pins = {
        let path = env.lockfile.to_owned();
        env.blocking
            .run(move || plugin_lockfile::load(&path))
            .await?
    };
    let pinned_signer = match pins.locked(&name) {
        Some(locked) if locked.digest != digest => {
            return Err(mismatch(&name, &locked.digest, &digest, env.lockfile));
        }
        Some(locked) => Some(locked.signer.clone()),
        None => None,
    };
    let pinned = pinned_signer.is_some();
    if let Some(existing) = check_existing_install(
        env,
        ExistingInstallCheck {
            name: &name,
            digest: &digest,
            pinned,
            recorded_signer: pinned_signer.flatten(),
        },
    )
    .await?
    {
        return Ok(existing);
    }
    let (staged, verified_signer) = env
        .provenance
        .stage_checked(reference, env.fetching, env.blocking, env.store)
        .await?;
    let held = commit_staged(
        staged,
        StagedCommit {
            reference,
            name: &name,
            digest: &digest,
            verified_signer: verified_signer.as_ref(),
            mode: CommitMode::Add { pinned },
        },
        &mut pins,
        env,
    )
    .await?;
    Ok(added(held, digest, env.lockfile, verified_signer))
}

/// Ensures any declared language runtime is cached, commits `staged` to the
/// store (install or replace), records any verified signer identity, and
/// updates + saves `pins` when required.
pub(crate) async fn commit_staged(
    staged: plugin_install::StagedPlugin,
    commit: StagedCommit<'_>,
    pins: &mut PluginLockfile,
    env: &InstallEnv<'_>,
) -> Result<Installed, CallError> {
    let runtime = staged.manifest().runtime.clone();
    let version = staged.manifest().version.clone();
    let _held_runtime = plugin_runtime::ensure_installed(
        &runtime,
        (commit.name, &version),
        env.store,
        plugin_runtime::RuntimeTarget {
            cache: env.cache,
            catalog: env.catalog,
            now: env.now,
        },
        env.fetching,
        env.blocking,
    )
    .await?;
    let held = match commit.mode {
        CommitMode::Add { .. } => staged.commit(env.blocking, env.store).await,
        CommitMode::Replace => staged.commit_replace(env.blocking, env.store).await,
    }
    .map_err(|error| refusal(error, commit.reference, env.store))?;
    persist_verified_signer(
        env.blocking,
        env.store,
        commit.name,
        &held.bundle,
        commit.verified_signer,
    )
    .await;
    let locked_entry = LockedPlugin {
        name: commit.name.to_owned(),
        version: held.manifest.version.clone(),
        digest: commit.digest.to_owned(),
        signer: commit.verified_signer.map(ToString::to_string),
        approvals: None,
    };
    let should_save = match commit.mode {
        CommitMode::Add { pinned: true } => false,
        CommitMode::Add { pinned: false } => {
            pins.lock(locked_entry).map_err(|found| {
                mismatch(commit.name, &found.locked, commit.digest, env.lockfile)
            })?;
            true
        }
        CommitMode::Replace => {
            pins.replace(locked_entry);
            true
        }
    };
    if should_save {
        let path = env.lockfile.to_owned();
        let to_save = pins.clone();
        env.blocking
            .run(move || plugin_lockfile::save(&path, &to_save))
            .await
            .map_err(|error| unwritten(&error, env.lockfile, commit.name))?;
    }
    Ok(held)
}

struct ExistingInstallCheck<'a> {
    name: &'a str,
    digest: &'a str,
    pinned: bool,
    recorded_signer: Option<String>,
}

/// Checks whether `check.name` is already in `env.store`: returns `Ok(Some(_))`
/// when pinned to the same digest, `Err(plugin_installed)` when unpinned, or
/// `Ok(None)` when absent.
async fn check_existing_install(
    env: &InstallEnv<'_>,
    check: ExistingInstallCheck<'_>,
) -> Result<Option<PluginAdded>, CallError> {
    let (store, owned_name) = (env.store.clone(), check.name.to_owned());
    match env.blocking.run(move || store.installed(&owned_name)).await {
        Ok(held) if check.pinned => {
            let signer = check.recorded_signer.and_then(|recorded| {
                env.provenance
                    .index
                    .and_then(|idx| idx.entry(check.name))
                    .filter(|entry| entry.signer.to_string() == recorded)
                    .map(|entry| entry.signer.clone())
            });
            Ok(Some(added(
                held,
                check.digest.to_owned(),
                env.lockfile,
                signer,
            )))
        }
        Ok(held) => Err(installed(check.name, &held.manifest.version)),
        Err(StoreError::NotInstalled(_) | StoreError::Versions { versions: 0, .. }) => Ok(None),
        Err(error) => Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!("the Plugin store cannot be read: {error}"),
        )),
    }
}

/// Persists `signer` beside `bundle` in `store` when provenance verification
/// produced a verified [`SignerIdentity`].
pub(crate) async fn persist_verified_signer(
    blocking: &BlockingThreads,
    store: &PluginStore,
    name: &str,
    bundle: &Path,
    signer: Option<&SignerIdentity>,
) {
    let Some(signer) = signer.cloned() else {
        return;
    };
    let (store_clone, bundle) = (store.clone(), bundle.to_owned());
    if let Err(error) = blocking
        .run(move || store_clone.record_signer(&bundle, &signer))
        .await
    {
        tracing::warn!(plugin = %name, %error, "could not persist Plugin signer record");
    }
}

/// Fetches provenance attestations for `reference`, translating transport and
/// parse errors into `CallError` (or returning `Ok(None)` when Operator policy
/// allows the exact digest and no attestation could be fetched).
async fn fetch_attestations_or_allow(
    reference: &Reference,
    name: &str,
    digest: &str,
    policy_allows: bool,
    expected_signer: Option<&SignerIdentity>,
    fetching: &Fetching,
    store: &PluginStore,
) -> Result<Option<Vec<goodfetch_protocol::plugin::index::ProvenanceAttestation>>, CallError> {
    let artifact = ArtifactId {
        kind: ArtifactKind::Plugin,
        name: name.to_owned(),
        build: digest.to_owned(),
    };
    match plugin_install::fetch_attestations(reference, fetching).await {
        Ok(attestations) => Ok(Some(attestations)),
        Err(AttestationFetchError::Offline(layer)) => Err(offline(artifact, layer, store)),
        Err(AttestationFetchError::Pull(failure)) => {
            if policy_allows {
                Ok(None)
            } else {
                Err(pull_failed(artifact, reference, &failure))
            }
        }
        Err(AttestationFetchError::Malformed(_)) => {
            if policy_allows {
                Ok(None)
            } else {
                Err(plugin_provenance::attestation_invalid_error(
                    name,
                    digest,
                    AttestationFailureReason::Malformed,
                    expected_signer.cloned(),
                    None,
                ))
            }
        }
    }
}

impl ProvenancePolicy<'_> {
    pub(crate) fn allows_exact_digest(&self, name: &str, digest: &str) -> bool {
        self.settings.is_some_and(|settings| {
            plugin_provenance::policy_allows_exact_digest(settings, name, digest)
        })
    }

    /// Resolves an exact reference or a name listed in the Plugin index.
    pub(crate) fn resolve(
        &self,
        raw: &str,
    ) -> Result<plugin_provenance::ResolvedReference, CallError> {
        plugin_provenance::resolve_reference(raw, self.index).map_err(|error| match error {
            ResolveError::Ambiguous { name, similar } => {
                plugin_provenance::name_ambiguous_error(&name, similar)
            }
            ResolveError::Malformed(err) => {
                CallError::protocol(ProtocolFailure::InvalidParams, format!("{err}"))
            }
        })
    }

    /// Both install paths check provenance before staging and
    /// check the manifest against the store before requesting a runtime.
    pub(crate) async fn stage_checked(
        &self,
        reference: &Reference,
        fetching: &Fetching,
        blocking: &BlockingThreads,
        store: &PluginStore,
    ) -> Result<(plugin_install::StagedPlugin, Option<SignerIdentity>), CallError> {
        let signer = self.verified_signer(reference, fetching, store).await?;
        let staged = plugin_install::stage(reference, fetching, blocking, store)
            .await
            .map_err(|error| refusal(error, reference, store))?;
        let plugin_store = store.clone();
        let name = reference.plugin().to_owned();
        let manifest = staged.manifest().clone();
        blocking
            .run(move || plugin_store.check_scheme_conflict(&name, &manifest))
            .await
            .map_err(|error| refusal(InstallError::Store(error), reference, store))?;
        Ok((staged, signer))
    }

    /// Only a match against the index authenticates a signer. An exact
    /// digest allowance can admit the artifact, never identify its signer.
    async fn verified_signer(
        &self,
        reference: &Reference,
        fetching: &Fetching,
        store: &PluginStore,
    ) -> Result<Option<SignerIdentity>, CallError> {
        let name = reference.plugin();
        let digest = &reference.index().to_string();
        let policy_allows = self.allows_exact_digest(name, digest);
        if policy_allows && self.index.is_none() {
            return Ok(None);
        }
        let expected_signer = self
            .index
            .and_then(|idx| idx.entry(name))
            .map(|entry| &entry.signer);
        let origin = self
            .index
            .map_or(Origin::ThirdParty, |idx| idx.origin_of(name, Some(digest)));
        let Some(attestations) = fetch_attestations_or_allow(
            reference,
            name,
            digest,
            policy_allows,
            expected_signer,
            fetching,
            store,
        )
        .await?
        else {
            return Ok(None);
        };
        match plugin_provenance::verify_attestations(
            &attestations,
            digest,
            expected_signer,
            self.trust,
        ) {
            AttestationVerdict::Verified(signer) => Ok(Some(signer)),
            AttestationVerdict::Refused {
                reason,
                expected_signer,
                found_signer,
            } => {
                if policy_allows
                    || (origin == Origin::FirstParty && reason == AttestationFailureReason::Missing)
                {
                    return Ok(None);
                }
                Err(plugin_provenance::attestation_invalid_error(
                    name,
                    digest,
                    reason,
                    expected_signer,
                    found_signer,
                ))
            }
        }
    }
}

/// What `plugin.add` answers for the Plugin `held`, pinned to `digest` in
/// `lockfile`.
fn added(
    held: Installed,
    digest: String,
    lockfile: &Path,
    signer: Option<SignerIdentity>,
) -> PluginAdded {
    let permissions = Permission::needed_by(&held.manifest)
        .into_iter()
        .map(stated)
        .collect();
    PluginAdded {
        name: held.manifest.name,
        version: held.manifest.version,
        digest,
        lockfile: lockfile.display().to_string(),
        kinds: held.manifest.kinds,
        network_level: held.manifest.network_level,
        env: held.manifest.env,
        files: held.manifest.files,
        processes: held.manifest.processes,
        browsers: held.manifest.browsers,
        spend: held.manifest.spend,
        permissions,
        signer,
        approval: None,
    }
}

/// `plugin_digest_mismatch` for `name`, pinned to `locked` in `lockfile`
/// and given as `found`.
fn mismatch(name: &str, locked: &str, found: &str, lockfile: &Path) -> CallError {
    let lockfile = lockfile.display().to_string();
    CallError::new(
        &PLUGIN_DIGEST_MISMATCH,
        format!(
            "The Plugin lockfile {lockfile} pins the Plugin `{name}` to {locked}, not to {found}: nothing was installed."
        ),
        &PluginDigestMismatchDetails {
            name: name.to_owned(),
            locked: locked.to_owned(),
            found: found.to_owned(),
            fix: format!(
                "Give the reference with {locked}, or remove the Plugin `{name}` from {lockfile} to accept {found}"
            ),
            lockfile,
        },
    )
}

/// `plugin_installed` for `name`, whose `version` the store holds.
fn installed(name: &str, version: &str) -> CallError {
    CallError::new(
        &PLUGIN_INSTALLED,
        format!(
            "The Plugin `{name}` is installed already, at version {version}, and the Plugin lockfile does not pin it to this digest: `plugin update` replaces it."
        ),
        &(),
    )
}

/// The failure `plugin.add` answers for the install of `reference` into
/// `store` that failed with `error`.
pub(crate) fn refusal(
    error: InstallError,
    reference: &Reference,
    store: &PluginStore,
) -> CallError {
    let artifact = ArtifactId {
        kind: ArtifactKind::Plugin,
        name: reference.plugin().to_owned(),
        build: reference.index().to_string(),
    };
    match error {
        InstallError::Offline(layer) => offline(artifact, layer, store),
        InstallError::Pull(failure) => pull_failed(artifact, reference, &failure),
        InstallError::Document(error) => artifact_refused(reference, &error),
        InstallError::Bundle(error) => artifact_refused(reference, &error),
        InstallError::Store(StoreError::Installed { name, version }) => installed(&name, &version),
        InstallError::Store(StoreError::Unreadable { source, .. })
        | InstallError::Staging(source) => store_unwritten(&source, store, reference.plugin()),
        InstallError::Store(error) => artifact_refused(reference, &error),
    }
}

/// `artifact_unavailable_offline` for `artifact`, whose pull `egress.offline`,
/// set at `layer`, refused.
pub(crate) fn offline(
    artifact: ArtifactId,
    layer: SettingsLayer,
    store: &PluginStore,
) -> CallError {
    let name = artifact.name.clone();
    CallError::new(
        &ARTIFACT_UNAVAILABLE_OFFLINE,
        format!(
            "The Plugin `{name}` is not in the Plugin store, and `{}` refuses its pull",
            EGRESS_OFFLINE.name
        ),
        &ArtifactUnavailableOfflineDetails {
            artifact,
            pinned_by: Vec::new(),
            cache: store.folder().display().to_string(),
            limit: SettingLimit {
                key: EGRESS_OFFLINE.name.to_owned(),
                value: serde_json::Value::Bool(true),
                layer,
                origin: None,
            },
            fix: format!(
                "Run `plugin add` where `{}` is not set, or lift it where it was set",
                EGRESS_OFFLINE.name
            ),
        },
    )
}

/// `artifact_download_failed` for `artifact`, which `reference`'s registry
/// did not serve.
pub(crate) fn pull_failed(
    artifact: ArtifactId,
    reference: &Reference,
    failure: &PullFailure,
) -> CallError {
    let host = reference.registry().to_owned();
    CallError::new(
        &ARTIFACT_DOWNLOAD_FAILED,
        format!(
            "Pulling the Plugin `{}` from {host} failed: {failure}",
            artifact.name
        ),
        &ArtifactDownloadFailedDetails {
            artifact,
            pinned_by: Vec::new(),
            failure: failure.download_failure(),
            fix: format!("Retry, or check that {host} serves {reference}"),
            host,
        },
    )
}

/// `plugin_artifact_refused` for `reference`'s artifact, refused for
/// `why`.
fn artifact_refused(reference: &Reference, why: &dyn std::fmt::Display) -> CallError {
    CallError::new(
        &PLUGIN_ARTIFACT_REFUSED,
        format!(
            "The artifact of the Plugin `{}` is refused: {why}. Nothing was installed.",
            reference.plugin()
        ),
        &(),
    )
}

/// `file_write_failed`, side `engine`, for the Plugin `name`, which
/// `store` could not take.
fn store_unwritten(error: &io::Error, store: &PluginStore, name: &str) -> CallError {
    let folder = store.folder();
    CallError::new(
        &FILE_WRITE_FAILED,
        format!(
            "The Plugin store {} could not take the Plugin `{name}` ({error}): free space there, or make it writable.",
            folder.display()
        ),
        &FileWriteFailedDetails::before_replacement(
            reason_of(error.kind()),
            error.raw_os_error().and_then(os_code).map(str::to_owned),
            Some(folder.display().to_string()),
            WriteSide::Engine,
        ),
    )
}

/// `file_write_failed`, side `program`, for the lockfile `lockfile`, which
/// could not pin the installed Plugin `name`.
pub(crate) fn unwritten(error: &io::Error, lockfile: &Path, name: &str) -> CallError {
    CallError::new(
        &FILE_WRITE_FAILED,
        format!(
            "The Plugin `{name}` is installed, but the Plugin lockfile {} could not pin it ({error}).",
            lockfile.display()
        ),
        &FileWriteFailedDetails::before_replacement(
            reason_of(error.kind()),
            error.raw_os_error().and_then(os_code).map(str::to_owned),
            Some(lockfile.display().to_string()),
            WriteSide::Program,
        ),
    )
}

#[cfg(test)]
mod tests;
