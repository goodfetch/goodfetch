//! The Plugin lockfile (ADR 0033), `goodfetch-plugins.lock`. The
//! engine reads its TOML as JSON, holds its version to the
//! `plugin-lockfile` format's rule (ADR 0066) before the rest, and writes it
//! back as `version`, then one `[[plugin]]` table for each Plugin it pins.

use std::io;
use std::path::{Path, PathBuf};

use goodfetch_protocol::formats::{Compatibility, PLUGIN_LOCKFILE};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::plugin::add::PLUGIN_LOCKFILE_INVALID;
use goodfetch_protocol::plugin::lockfile::{LOCKFILE_NAME, PluginLockfile};
use goodfetch_protocol::settings::ProjectSettings;
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

use crate::call_error::CallError;
use crate::call_error::format_refusal;
use crate::durable;
use crate::settings::json_of_table;

/// Project configuration takes precedence over user configuration.
pub(crate) fn path(project: Option<&ProjectSettings>, user_configuration: &Path) -> PathBuf {
    let beside = project.map_or(user_configuration, |project| Path::new(&project.path));
    beside
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(LOCKFILE_NAME)
}

/// The lockfile at `path`, an empty one when there is none.
#[expect(
    clippy::disallowed_methods,
    reason = "callers read the Plugin lockfile on the engine's blocking pool"
)]
pub(crate) fn load(path: &Path) -> Result<PluginLockfile, CallError> {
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

/// Writes a pin on the blocking pool, creating its project folder when absent.
pub(crate) fn save(path: &Path, pins: &PluginLockfile) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        durable::create_folder(folder)?;
    }
    replace(path, pins)
}

/// Rewrites an existing lockfile after a removal without creating a folder.
pub(crate) fn replace(path: &Path, pins: &PluginLockfile) -> io::Result<()> {
    durable::replace(path, text(pins).as_bytes())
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
