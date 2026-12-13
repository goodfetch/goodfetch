//! The Plugin lockfile's text (ADR 0033), `goodfetch-plugins.lock`: the
//! engine reads its TOML as JSON, holds its version to the
//! `plugin-lockfile` format's rule (ADR 0066) before the rest, verifies
//! pinned digests and signer evidence against the installed Plugin store,
//! and writes it back as `version`, then one `[[plugin]]` table for each
//! Plugin it pins.
#![expect(
    clippy::disallowed_methods,
    reason = "lockfile reads run on the engine's blocking policy, never on an async worker"
)]

use std::io;
use std::path::{Path, PathBuf};

use goodfetch_protocol::formats::{Compatibility, PLUGIN_LOCKFILE};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::plugin::add::{
    AttestationFailureReason, PLUGIN_DIGEST_MISMATCH, PLUGIN_LOCKFILE_INVALID,
    PluginDigestMismatchDetails,
};
use goodfetch_protocol::plugin::index::{PluginIndex, SignerIdentity};
use goodfetch_protocol::plugin::lockfile::{LOCKFILE_NAME, LockedPlugin, PluginLockfile};
use goodfetch_protocol::settings::ProjectSettings;
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

use crate::call_error::{CallError, format_refusal};
use crate::plugin_provenance;
use crate::plugin_store::{Installed, PluginStore, StoreError};
use crate::settings::json_of_table;
use crate::tasks::BlockingThreads;

/// How strictly [`verify_pin_matches_installed`] requires installed signer
/// evidence beside the bundle when the lockfile records a signer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SignerCheck {
    /// Require the installed bundle to carry matching verified signer
    /// evidence whenever the lockfile records a signer (used by `plugin.add`
    /// reuse and `plugin.update`).
    RequireOnPin,
    /// Refuse only when installed signer evidence is present and disagrees
    /// with the lockfile's recorded signer (used on direct load so bundles
    /// placed without `.signer` metadata still check digests).
    RejectConflictOnly,
}

/// The lockfile path beside `project`'s configuration file, or beside
/// `user_configuration` when outside a project.
#[must_use]
pub(crate) fn path_for(project: Option<&ProjectSettings>, user_configuration: &Path) -> PathBuf {
    let beside = match project {
        Some(project) => Path::new(&project.path),
        None => user_configuration,
    };
    beside
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(LOCKFILE_NAME)
}

/// Reads the lockfile at `path`, returning an empty lockfile when absent.
///
/// # Errors
///
/// `plugin_lockfile_invalid` or `format_version_unsupported` when the file is
/// malformed or unsupported, and `internal_error` on other I/O failures.
pub(crate) fn read_file(path: &Path) -> Result<PluginLockfile, CallError> {
    match std::fs::read_to_string(path) {
        Ok(text) => read(&text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(PluginLockfile::empty()),
        Err(error) => Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "the Plugin lockfile {} cannot be read: {error}",
                path.display()
            ),
        )),
    }
}

/// `plugin_digest_mismatch` when the Plugin store holds `found` (or an
/// unrecorded digest) where `lockfile` pins `name` to `locked`.
#[must_use]
pub(crate) fn installed_digest_mismatch(
    name: &str,
    locked: &str,
    found: Option<&str>,
    lockfile: &Path,
) -> CallError {
    let found = found.unwrap_or("unknown");
    let lockfile = lockfile.display().to_string();
    CallError::new(
        &PLUGIN_DIGEST_MISMATCH,
        format!(
            "The Plugin lockfile {lockfile} pins the Plugin `{name}` to {locked}, but the Plugin store holds {found}: nothing was installed or approved."
        ),
        &PluginDigestMismatchDetails {
            name: name.to_owned(),
            locked: locked.to_owned(),
            found: found.to_owned(),
            fix: format!(
                "Reinstall or update `{name}` to {locked}, or update {lockfile} to accept {found}"
            ),
            lockfile,
        },
    )
}

/// Verifies that `installed` in the Plugin store matches the lockfile pin
/// `locked` in both digest and signer evidence, returning the actual verified
/// [`SignerIdentity`] of the installed build when known (ADR 0033, issue 4928).
///
/// # Errors
///
/// `plugin_digest_mismatch` when `installed.digest` is absent or differs from
/// `locked.digest`, and `plugin_attestation_invalid` when signer evidence
/// conflicts with (or under [`SignerCheck::RequireOnPin`] is missing for)
/// `locked.signer`.
pub(crate) fn verify_pin_matches_installed(
    name: &str,
    locked: &LockedPlugin,
    installed: &Installed,
    lockfile: &Path,
    index: Option<&PluginIndex>,
    signer_check: SignerCheck,
) -> Result<Option<SignerIdentity>, CallError> {
    if installed.digest.as_deref() != Some(locked.digest.as_str()) {
        return Err(installed_digest_mismatch(
            name,
            &locked.digest,
            installed.digest.as_deref(),
            lockfile,
        ));
    }
    let index_signer = index
        .and_then(|idx| idx.entry(name))
        .map(|entry| entry.signer.clone());
    match (&locked.signer, &installed.signer) {
        (Some(pin_signer), Some(inst_signer)) => {
            if inst_signer.to_string() != *pin_signer {
                let expected = index_signer.filter(|s| s.to_string() == *pin_signer);
                return Err(plugin_provenance::attestation_invalid_error(
                    name,
                    &locked.digest,
                    AttestationFailureReason::SignerMismatch,
                    expected,
                    Some(inst_signer.clone()),
                ));
            }
            Ok(Some(inst_signer.clone()))
        }
        (Some(pin_signer), None) => {
            if let Some(ref idx_signer) = index_signer
                && idx_signer.to_string() != *pin_signer
            {
                return Err(plugin_provenance::attestation_invalid_error(
                    name,
                    &locked.digest,
                    AttestationFailureReason::SignerMismatch,
                    Some(idx_signer.clone()),
                    None,
                ));
            }
            if signer_check == SignerCheck::RequireOnPin {
                return Err(plugin_provenance::attestation_invalid_error(
                    name,
                    &locked.digest,
                    AttestationFailureReason::Missing,
                    index_signer,
                    None,
                ));
            }
            Ok(index_signer)
        }
        (None, Some(inst_signer)) => Ok(Some(inst_signer.clone())),
        (None, None) => Ok(None),
    }
}

/// Re-verifies on `blocking` that the Plugin store and lockfile still match
/// `(name, digest, expected_signer)` before committing an Operator policy
/// approval (ADR 0033, issue 4928).
///
/// # Errors
///
/// `plugin_digest_mismatch` when the lockfile pin or installed digest changed,
/// `plugin_attestation_invalid` when signer evidence conflicts, or
/// `internal_error` when the store or lockfile cannot be read.
pub(crate) async fn verify_installed_identity(
    name: &str,
    digest: &str,
    expected_signer: Option<&SignerIdentity>,
    blocking: &BlockingThreads,
    store: &PluginStore,
    lockfile: &Path,
) -> Result<(), CallError> {
    let name = name.to_owned();
    let digest = digest.to_owned();
    let expected_signer = expected_signer.cloned();
    let store = store.clone();
    let path = lockfile.to_owned();
    blocking
        .run(move || {
            let pins = read_file(&path)?;
            let Some(locked) = pins.locked(&name) else {
                return Err(installed_digest_mismatch(
                    &name,
                    &digest,
                    Some("unpinned"),
                    &path,
                ));
            };
            if locked.digest != digest {
                return Err(installed_digest_mismatch(
                    &name,
                    &locked.digest,
                    Some(&digest),
                    &path,
                ));
            }
            let held = store.installed(&name).map_err(|error| match error {
                StoreError::NotInstalled(_) | StoreError::Versions { versions: 0, .. } => {
                    installed_digest_mismatch(&name, &digest, None, &path)
                }
                other => CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("the Plugin store cannot be read: {other}"),
                ),
            })?;
            let actual_signer = verify_pin_matches_installed(
                &name,
                locked,
                &held,
                &path,
                None,
                SignerCheck::RequireOnPin,
            )?;
            if expected_signer.is_some() && actual_signer != expected_signer {
                return Err(plugin_provenance::attestation_invalid_error(
                    &name,
                    &digest,
                    AttestationFailureReason::SignerMismatch,
                    expected_signer,
                    actual_signer,
                ));
            }
            Ok(())
        })
        .await
}

/// Reads a lockfile's text.
///
/// # Errors
///
/// `plugin_lockfile_invalid` for text that is no lockfile, and
/// `format_version_unsupported` for one of a version this engine does not
/// read.
pub fn read(text: &str) -> Result<PluginLockfile, CallError> {
    let document: DocumentMut = text.parse().map_err(|error: toml_edit::TomlError| {
        invalid(format!("it is not TOML: {}", error.message()))
    })?;
    let document = json_of_table(document.as_table());
    let found =
        PluginLockfile::version_of(&document).map_err(|error| invalid(error.to_string()))?;
    match PLUGIN_LOCKFILE
        .rule
        .compatibility(PLUGIN_LOCKFILE.version, found)
    {
        Compatibility::Compatible => {
            PluginLockfile::read(document).map_err(|error| invalid(error.to_string()))
        }
        refused => Err(format_refusal(
            &PLUGIN_LOCKFILE,
            &found.to_string(),
            refused,
        )),
    }
}

/// A lockfile's text, as the engine writes it.
#[must_use]
pub fn text(lockfile: &PluginLockfile) -> String {
    let mut document = DocumentMut::new();
    document["version"] = value(lockfile.version.to_string());
    let mut plugins = ArrayOfTables::new();
    for plugin in &lockfile.plugins {
        let mut table = Table::new();
        table["name"] = value(&plugin.name);
        table["version"] = value(&plugin.version);
        table["digest"] = value(&plugin.digest);
        if let Some(signer) = &plugin.signer {
            table["signer"] = value(signer);
        }
        if let Some(approvals) = &plugin.approvals {
            table["approvals"] = value(approvals);
        }
        plugins.push(table);
    }
    if !plugins.is_empty() {
        document["plugin"] = Item::ArrayOfTables(plugins);
    }
    document.to_string()
}

/// `plugin_lockfile_invalid`, its message naming `reason`.
fn invalid(reason: impl std::fmt::Display) -> CallError {
    CallError::new(
        &PLUGIN_LOCKFILE_INVALID,
        format!("The Plugin lockfile is refused: {reason}."),
        &(),
    )
}

#[cfg(test)]
mod tests;
