//! `plugin.update` (ADRs 0033, 0052 and 0099; issue 924): a person's answer
//! that previews or applies an update to an installed Plugin, showing the new
//! digest, verified signer identity and [`PermissionDiff`] (added, widened and
//! removed permissions).
//!
//! - Any added or widened permission requires explicit approval (`approve:
//!   true`), else the apply is refused with `plugin_permission_denied` and the
//!   store, lockfile and Operator policy stay untouched.
//! - Approval covers only the additions and widenings shown. Other rights
//!   carry forward only if the Operator policy still grants them.
//! - If the Operator withdraws an exact digest allowance before the policy
//!   edit, the store and lockfile update stands with no approval recorded.
//! - A release whose verified signer differs from the previously recorded
//!   signer is refused with `plugin_signer_changed` until explicitly approved
//!   (`approve_signer_change: true`).
//! - Plugins are never updated automatically on engine start, Run start or
//!   Plugin index refresh.

use std::collections::BTreeSet;

use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::plugin::approvals::{
    PLUGIN_PERMISSION_DENIED, Permission, PluginPermissionDeniedDetails, StatedPermission, fix,
    stated,
};
use goodfetch_protocol::plugin::index::SignerIdentity;
use goodfetch_protocol::plugin::update::{
    PLUGIN_SIGNER_CHANGED, PLUGIN_UPDATE, PermissionDiff, PluginSignerChangedDetails,
    PluginUpdateParams, PluginUpdated,
};

use crate::call_error::CallError;
use crate::composition::{CallContext, Handler};
use crate::plugin_add::{self, CommitMode, InstallEnv, ProvenancePolicy, StagedCommit};
use crate::plugin_lockfile;
use crate::plugin_store::{Installed, PluginStore, StoreError};
use crate::tasks::BlockingThreads;

/// Options controlling whether [`update_checked`] previews or applies the
/// update, and which approvals the person gave.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpdateOptions {
    /// Inspect the target release without modifying the store or lockfile.
    pub preview: bool,
    /// Person approved added or widened permissions.
    pub approve: bool,
    /// Person approved a changed signer identity.
    pub approve_signer_change: bool,
}

/// The `plugin.update` handler.
pub(crate) fn handlers() -> [Handler; 1] {
    [Handler::new(&PLUGIN_UPDATE, update_operation)]
}

async fn update_operation(
    params: PluginUpdateParams,
    context: CallContext,
) -> Result<PluginUpdated, CallError> {
    let ctx = plugin_add::open_install_context(params.project, &context).await?;
    let provenance = ProvenancePolicy {
        index: ctx.cached_index.as_ref(),
        settings: Some(&ctx.resolved),
        trust: context.engine().plugin_attestation_trust_root(),
    };
    let options = UpdateOptions {
        preview: params.preview,
        approve: params.approve,
        approve_signer_change: params.approve_signer_change,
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
    let (mut updated, target_permissions) =
        update_checked(&params.reference, options, &env).await?;
    if updated.applied {
        // The CLI confirms even an empty diff. Only statements in an
        // approved addition or widening can authorize a new grant.
        let changes: BTreeSet<_> = approval_statements(&updated.diff)
            .map(|item| item.permission.clone())
            .collect();
        let pinned = provenance.allows_exact_digest(&updated.name, &updated.digest);
        if changes.is_empty() && pinned {
            return Ok(updated);
        }
        updated.approval = plugin_add::approve_permissions(
            updated.name.clone(),
            updated.digest.clone(),
            target_permissions,
            plugin_add::ApprovalScope::Update { changes, pinned },
            &context,
        )
        .await?;
    }
    Ok(updated)
}

/// Previews or applies an update of an installed Plugin to `raw_reference`,
/// verifying provenance, checking for signer changes, computing the
/// [`PermissionDiff`], and updating `store` and `lockfile` only when not in
/// preview mode and all required approvals are present (ADR 0033, issue 924).
///
/// Returns the [`PluginUpdated`] answer together with the target release's
/// full [`StatedPermission`] list (so the RPC handler can update Operator
/// policy approvals when applied).
///
/// # Errors
///
/// - `plugin_name_ambiguous` for a look-alike or ambiguous name without a
///   digest,
/// - `plugin_attestation_invalid` for a missing, malformed, bad-signature or
///   wrong-digest or wrong-signer attestation without an exact-digest policy
///   allowance,
/// - `plugin_signer_changed` when the verified signer differs from the
///   previously recorded signer and `options.approve_signer_change` is false,
/// - `plugin_permission_denied` when the diff adds or widens permissions and
///   `options.approve` is false,
/// - `invalid_params` when the Plugin is not installed or the reference is
///   malformed,
/// - plus download, artifact and file-write errors from `plugin.add`.
///
/// # Cancel safety
///
/// A preview leaves the store and lockfile unchanged. On apply, blocking
/// work already started runs to completion. The runtime may be installed
/// and the Plugin replaced in the store while the lockfile still holds
/// the old pin. Once the lockfile is renamed, the new pin may be visible
/// even if syncing its parent folder fails.
pub async fn update_checked(
    raw_reference: &str,
    options: UpdateOptions,
    env: &InstallEnv<'_>,
) -> Result<(PluginUpdated, Vec<StatedPermission>), CallError> {
    let resolved_ref = env.provenance.resolve(raw_reference)?;
    let reference = resolved_ref.reference();
    let name = reference.plugin().to_owned();
    let digest = reference.index().to_string();

    let installed = read_installed(env.store, &name, env.blocking).await?;
    let path = env.lockfile.to_owned();
    let mut pins = env
        .blocking
        .run(move || plugin_lockfile::load(&path))
        .await?;
    let previous_signer = pins.locked(&name).and_then(|locked| locked.signer.clone());
    let previous_digest = installed
        .digest
        .clone()
        .or_else(|| pins.locked(&name).map(|locked| locked.digest.clone()));

    let (staged, verified_signer) = env
        .provenance
        .stage_checked(reference, env.fetching, env.blocking, env.store)
        .await?;
    let rotation = previous_signer
        .as_deref()
        .zip(verified_signer.as_ref())
        .filter(|(previous, signer)| *previous != signer.to_string());
    let signer_changed = rotation.is_some();

    let new_manifest = staged.manifest().clone();
    let diff = PermissionDiff::between(&installed.manifest, &new_manifest);
    let target_permissions: Vec<StatedPermission> = Permission::needed_by(&new_manifest)
        .into_iter()
        .map(stated)
        .collect();

    let (version, applied) = if options.preview {
        drop(staged);
        (new_manifest.version, false)
    } else {
        check_update_approvals(&name, &digest, options, rotation, &diff)?;
        let held = plugin_add::commit_staged(
            staged,
            StagedCommit {
                reference,
                name: &name,
                digest: &digest,
                verified_signer: verified_signer.as_ref(),
                mode: CommitMode::Replace,
            },
            &mut pins,
            env,
        )
        .await?;
        (held.manifest.version, true)
    };

    Ok((
        PluginUpdated {
            name: installed.manifest.name,
            previous_version: installed.manifest.version,
            version,
            previous_digest,
            digest,
            lockfile: env.lockfile.display().to_string(),
            previous_signer,
            signer: verified_signer,
            signer_changed,
            diff,
            applied,
            approval: None,
        },
        target_permissions,
    ))
}

fn check_update_approvals(
    name: &str,
    digest: &str,
    options: UpdateOptions,
    rotation: Option<(&str, &SignerIdentity)>,
    diff: &PermissionDiff,
) -> Result<(), CallError> {
    if let Some((previous, found)) = rotation
        && !options.approve_signer_change
    {
        return Err(signer_changed_error(name, previous, found, digest));
    }
    if diff.requires_approval && !options.approve {
        return Err(permission_approval_required(name, diff));
    }
    Ok(())
}

async fn read_installed(
    store: &PluginStore,
    name: &str,
    blocking: &BlockingThreads,
) -> Result<Installed, CallError> {
    let store = store.clone();
    let plugin_name = name.to_owned();
    blocking
        .run(move || store.installed(&plugin_name))
        .await
        .map_err(|error| match error {
            StoreError::NotInstalled(_) | StoreError::Versions { versions: 0, .. } => {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "the Plugin `{name}` is not installed: install it with `plugin add` first"
                    ),
                )
            }
            other => CallError::protocol(
                ProtocolFailure::InternalError,
                format!("the Plugin store cannot be read: {other}"),
            ),
        })
}

fn signer_changed_error(
    name: &str,
    previous_signer: &str,
    found_signer: &SignerIdentity,
    digest: &str,
) -> CallError {
    let details = PluginSignerChangedDetails {
        name: name.to_owned(),
        previous_signer: previous_signer.to_owned(),
        found_signer: found_signer.clone(),
        digest: digest.to_owned(),
        fix: format!(
            "Review the new signer `{found_signer}` (previously `{previous_signer}`) and run `plugin update` interactively to approve the signer change."
        ),
    };
    CallError::new(
        &PLUGIN_SIGNER_CHANGED,
        format!(
            "The Plugin `{name}` release `{digest}` was signed by `{found_signer}`, which differs from the previously installed signer `{previous_signer}`: nothing was updated."
        ),
        &details,
    )
}

fn approval_statements(diff: &PermissionDiff) -> impl Iterator<Item = &StatedPermission> {
    let widened = diff
        .widened
        .iter()
        .filter_map(|item| item.statement.as_ref());
    diff.added.iter().chain(widened)
}

fn permission_approval_required(name: &str, diff: &PermissionDiff) -> CallError {
    let first = approval_statements(diff)
        .next()
        .map_or(Permission::Direct, |item| item.permission.clone());
    let details = PluginPermissionDeniedDetails {
        plugin: name.to_owned(),
        fix: fix(name, first.field()),
        permission: first,
    };
    CallError::new(
        &PLUGIN_PERMISSION_DENIED,
        format!(
            "Updating the Plugin `{name}` adds or widens permissions ({} added, {} widened): approve the diff with `plugin update` before applying.",
            diff.added.len(),
            diff.widened.len()
        ),
        &details,
    )
}
