//! The settings files (ADRs 0028, 0083 and 0098): the Operator policy and
//! user configuration of each major in Goodfetch home, which both Products
//! read, and a project's configuration, found upward from a folder. Each
//! is TOML: a `version` and its tables of settings nested by key. Reading
//! one checks its version under the format registry's rule; rewriting one
//! changes only the value it writes, so every other entry, the other
//! Product's and unknown ones included, keeps its bytes.
//!
//! The Operator policy and user configuration are shared stores (ADR
//! 0098): beside `version` each records `lowest_minor`, the lowest minor
//! of its Product major that can use it, which an engine writing a key its
//! minor added raises ([`set`]), and which every read checks. A project's
//! configuration keeps ADR 0030's default rule, since a project pins its
//! Product version. A new major that finds an Operator policy only for an
//! older major refuses until `upgrade-files` has given it its copy (ADR
//! 0030).

mod rewrite;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use goodfetch_protocol::catalog::{Authority, Product, ProtocolVersion};
use goodfetch_protocol::connection::{ProductVersion, VersionLine};
use goodfetch_protocol::daemon;
use goodfetch_protocol::formats::{
    Compatibility, Format, OPERATOR_POLICY, Rule, USER_CONFIGURATION,
};
use goodfetch_protocol::home::{OPERATOR_POLICY_FILE, USER_CONFIGURATION_FILE};
use goodfetch_protocol::http_listener;
use goodfetch_protocol::settings::{PROJECT_CONFIGURATION_FILE, SettingsFile, SettingsLayer};
use serde_json::{Map, Number, Value};
use sha2::{Digest as _, Sha256};
use toml_edit::{DocumentMut, Item};

use self::rewrite::clear_key_overlaps;
pub use self::rewrite::{remove, rewrite, set};
use super::error::SettingsError;
use super::keys::{self, Key};
use super::resolve::{HostDefaults, Layers, Policy, Resolved, resolve};
use super::values::Values;
use crate::home::Home;
use crate::lowest_minor::{Marker, Opener};

/// The key beside `version` that records a shared settings file's lowest
/// minor (ADR 0098).
pub const LOWEST_MINOR_KEY: &str = "lowest_minor";

/// Where one major's Operator policy and user configuration are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsFiles {
    operator_policy: PathBuf,
    user_configuration: PathBuf,
    root: PathBuf,
    version: ProductVersion,
}

impl SettingsFiles {
    /// The files of `version`'s major in `home`, which both Products share
    /// (ADR 0098).
    pub fn of(home: &Home, version: &ProductVersion) -> Self {
        let folder = home.per_major(version);
        Self {
            operator_policy: folder.join(OPERATOR_POLICY_FILE),
            user_configuration: folder.join(USER_CONFIGURATION_FILE),
            root: home.root().to_owned(),
            version: version.clone(),
        }
    }

    /// The Operator policy's path.
    pub fn operator_policy(&self) -> &Path {
        &self.operator_policy
    }

    /// User configuration's path.
    pub fn user_configuration(&self) -> &Path {
        &self.user_configuration
    }

    /// `error`, its `fix` naming these files where it names their layers: a
    /// key only the machine's own layers hold (ADR 0098), set anywhere else,
    /// is to be set in the user configuration or Operator policy file at
    /// these paths.
    #[must_use]
    pub fn named_in(&self, error: SettingsError) -> SettingsError {
        match error {
            SettingsError::NotApplicable { key, layer, .. }
                if keys::find(&key)
                    .is_some_and(|found| matches!(found.setting.authority, Authority::Machine)) =>
            {
                SettingsError::NotApplicable {
                    fix: format!(
                        "set `{key}` in user configuration, `{}`, or an Operator policy, `{}`",
                        self.user_configuration.display(),
                        self.operator_policy.display()
                    ),
                    key,
                    layer,
                }
            }
            SettingsError::NotApplicable { key, layer, .. }
                if keys::find(&key).is_some_and(|found| {
                    matches!(found.setting.authority, Authority::OperatorPolicyAlone)
                }) =>
            {
                SettingsError::NotApplicable {
                    fix: format!(
                        "set `{key}` in an Operator policy, `{}`",
                        self.operator_policy.display()
                    ),
                    key,
                    layer,
                }
            }
            error => error,
        }
    }

    /// Reads both, on an engine of `engine` at this major's version; a
    /// missing file sets nothing. Blocking: run it on the tasks module's
    /// blocking policy.
    ///
    /// # Errors
    ///
    /// `setting_invalid` for a file that does not read or parse,
    /// `format_version_unsupported` for one of a version this engine cannot
    /// read or whose lowest minor is newer than it, or for an Operator
    /// policy found only for an older major, and the refusals of
    /// [`Values::read`] for its keys.
    pub fn load(&self, engine: Product) -> Result<MachineLayers, SettingsError> {
        let member = self.stored_group_member();
        self.load_for(engine, member.as_deref())
    }

    /// Reads this home's Group member name from `<per_major>/group-store.sqlite`
    /// when that store exists, so an Attached engine running on a Group member's
    /// machine applies that Group member's `[group_member.<name>]` scope too
    /// (ADR 0055). Does no SQLite work when no group store file exists.
    pub(super) fn stored_group_member(&self) -> Option<String> {
        let path = self
            .operator_policy
            .parent()?
            .join(goodfetch_protocol::home::GROUP_STORE);
        if !path.is_file() {
            return None;
        }
        let connection = crate::sqlite_store::File::new(&path, None)
            .connect_existing(crate::sqlite_store::Access::ReadOnly)
            .ok()??;
        let mut statement = connection
            .prepare_cached("SELECT name FROM identity LIMIT 1")
            .ok()?;
        statement.query_row([], |row| row.get::<_, String>(0)).ok()
    }

    /// Reads both files as [`Self::load`] does, applying the `[group_member.<name>]`
    /// scope of `group_member` when this engine runs on that Group member
    /// (ADRs 0028 and 0055). Blocking.
    ///
    /// # Errors
    ///
    /// As [`Self::load`].
    pub fn load_for(
        &self,
        engine: Product,
        group_member: Option<&str>,
    ) -> Result<MachineLayers, SettingsError> {
        self.load_for_snapshot(engine, group_member).0
    }

    /// Reads both files as [`Self::load_for`] does, also returning the parsed
    /// Operator policy when `operator-policy.toml` itself parsed cleanly even
    /// if `configuration.toml` later fails to read or parse. Used by
    /// [`crate::settings::MachineSettings`] so Operator policy locks and caps
    /// remain enforceable when user configuration is broken. Blocking.
    pub(crate) fn load_for_snapshot(
        &self,
        engine: Product,
        group_member: Option<&str>,
    ) -> (Result<MachineLayers, SettingsError>, Option<Policy>) {
        let policy_text = match read(&self.operator_policy, SettingsLayer::OperatorPolicy) {
            Ok(text) => text,
            Err(error) => return (Err(error), None),
        };
        if policy_text.is_none()
            && let Some(older) = self.older_operator_policy()
        {
            return (
                Err(SettingsError::OlderMajorPolicy {
                    path: older.display().to_string(),
                    major: older
                        .parent()
                        .and_then(Path::file_name)
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    current: self.version.line().to_string(),
                }),
                None,
            );
        }
        let parsed_policy = match &policy_text {
            Some(text) => match operator_policy(text, engine, &self.version) {
                Ok(policy) => Some(policy),
                Err(error) => return (Err(error), None),
            },
            None => None,
        };
        let user_text = match read(&self.user_configuration, SettingsLayer::UserConfiguration) {
            Ok(text) => text,
            Err(error) => return (Err(error), parsed_policy),
        };
        let (user_configuration, user_group_members) = match &user_text {
            Some(text) => match user_configuration_with_members(
                SettingsLayer::UserConfiguration,
                text,
                engine,
                &self.version,
            ) {
                Ok(values) => values,
                Err(error) => return (Err(error), parsed_policy),
            },
            None => (Values::default(), BTreeMap::new()),
        };
        let layers = MachineLayers {
            operator_policy: parsed_policy.clone().unwrap_or_default(),
            user_configuration,
            user_group_members,
            group_member: group_member.map(str::to_owned),
            files: vec![
                SettingsFile {
                    layer: SettingsLayer::OperatorPolicy,
                    path: self.operator_policy.display().to_string(),
                    found: policy_text.is_some(),
                },
                SettingsFile {
                    layer: SettingsLayer::UserConfiguration,
                    path: self.user_configuration.display().to_string(),
                    found: user_text.is_some(),
                },
            ],
            version_defaults: version_defaults(&self.version),
        };
        (Ok(layers), parsed_policy)
    }

    /// The machine's settings on an engine of `engine`: both files read as
    /// [`Self::load`] reads them and resolved as the engine resolves them
    /// before any Run, on the catalog's defaults and those of the Product
    /// version. Blocking.
    ///
    /// # Errors
    ///
    /// As [`Self::load`], and as [`MachineLayers::resolve`].
    pub fn machine_settings(&self, engine: Product) -> Result<Resolved, SettingsError> {
        self.load(engine)?.resolve(engine)
    }
}

impl SettingsFiles {
    /// The Operator policy of the newest older major in Goodfetch home, if
    /// any: during `0.y` previews each `0.y` minor counts as a major (ADR
    /// 0030), older than every release major.
    ///
    /// The older majors are looked up by their folders' names, newest first,
    /// so the usual start, with no Operator policy anywhere, never lists
    /// Goodfetch home (a directory stream's 32 KiB buffer at every engine's
    /// start). Only a release major without an older major's policy lists
    /// it, since the previews before it have no known count.
    fn older_operator_policy(&self) -> Option<PathBuf> {
        let line = self.version.line();
        let (major, minor) = (line.major(), line.minor());
        let policy = |folder: String| {
            Some(self.root.join(folder).join(OPERATOR_POLICY_FILE)).filter(|path| path.is_file())
        };
        if major == 0 {
            return (0..minor)
                .rev()
                .find_map(|older| policy(format!("0.{older}")));
        }
        (1..major)
            .rev()
            .find_map(|older| policy(older.to_string()))
            .or_else(|| self.newest_preview_operator_policy())
    }

    /// The Operator policy of the newest `0.y` preview in Goodfetch home, if
    /// any, found by listing it.
    #[expect(
        clippy::disallowed_methods,
        reason = "scans Goodfetch home under the caller's blocking policy"
    )]
    fn newest_preview_operator_policy(&self) -> Option<PathBuf> {
        let entries = std::fs::read_dir(&self.root).ok()?;
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let line = VersionLine::parse(&name).filter(|line| line.is_preview())?;
                let policy = entry.path().join(OPERATOR_POLICY_FILE);
                policy.is_file().then_some((line, policy))
            })
            .max_by_key(|(order, _)| *order)
            .map(|(_, policy)| policy)
    }
}

/// The layers a machine keeps: its Operator policy and user configuration,
/// per-Group-member machine-specific overrides, the files they came from, and
/// the defaults its Product version gives.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MachineLayers {
    /// The Operator policy.
    pub operator_policy: Policy,
    /// User configuration.
    pub user_configuration: Values,
    /// Per-Group-member machine-specific settings from user configuration
    /// (`[group_member.<name>]`).
    pub user_group_members: BTreeMap<String, Values>,
    /// This Daemon's Group member name when it belongs to a Daemon group;
    /// only this member's `[group_member.<name>]` scope applies.
    pub group_member: Option<String>,
    /// The files read.
    pub files: Vec<SettingsFile>,
    /// The defaults that follow the Product version of the executable
    /// reading these files, in place of the catalog's, whose crate keeps
    /// the internal `0.0.x` (ADR 0030).
    pub version_defaults: HostDefaults,
}

impl MachineLayers {
    /// `host`'s defaults over those of the Product version: the defaults
    /// every resolution over these layers takes.
    pub fn defaults_under(&self, host: HostDefaults) -> HostDefaults {
        self.version_defaults.clone().and(host)
    }

    /// The machine-specific settings scoped to this engine's Group member,
    /// merging the Operator policy's `[group_member.<name>]` table with user
    /// configuration's; empty when this engine is in no group or has no entry.
    pub fn group_member_values(&self) -> Values {
        let Some(member) = self.group_member.as_deref() else {
            return Values::default();
        };
        let mut combined = self
            .operator_policy
            .group_members
            .get(member)
            .cloned()
            .unwrap_or_default();
        if let Some(user) = self.user_group_members.get(member) {
            combined.merge_from(user);
        }
        combined
    }

    /// These layers resolved on an engine of `engine` before any Run, on
    /// the catalog's defaults and those of the Product version.
    ///
    /// # Errors
    ///
    /// The refusals of [`resolve`].
    pub fn resolve(self, engine: Product) -> Result<Resolved, SettingsError> {
        let group_member = self.group_member_values();
        resolve(
            &Layers {
                host: self.version_defaults,
                operator_policy: self.operator_policy,
                user_configuration: self.user_configuration,
                group_member,
                ..Layers::default()
            },
            engine,
            engine,
        )
    }
}

/// The defaults of the Product version `version`: where its foreground
/// Daemon and its HTTP listener listen, each on a port of its own major's
/// (ADRs 0027, 0030 and 0049).
fn version_defaults(version: &ProductVersion) -> HostDefaults {
    HostDefaults::default()
        .with(
            &daemon::ADDRESS,
            Value::String(daemon::default_address(version).to_string()),
        )
        .with(
            &http_listener::PORT,
            serde_json::json!(http_listener::default_port(version)),
        )
}

/// The project configuration file in `folder` or the nearest folder above
/// it (ADR 0083). Blocking.
pub fn find_project(folder: &Path) -> Option<PathBuf> {
    folder
        .ancestors()
        .map(|folder| folder.join(PROJECT_CONFIGURATION_FILE))
        .find(|path| path.is_file())
}

/// Reads user configuration's text, on an engine of `engine` at the Product
/// version `version`, whose minor must meet the file's lowest minor (ADR
/// 0098).
///
/// # Errors
///
/// As [`configuration`], and `format_version_unsupported` for a file whose
/// lowest minor is newer than `version`.
pub fn user_configuration(
    layer: SettingsLayer,
    text: &str,
    engine: Product,
    version: &ProductVersion,
) -> Result<Values, SettingsError> {
    user_configuration_with_members(layer, text, engine, version).map(|(values, _)| values)
}

/// Reads user configuration's `[settings]` and `[group_member.<name>]` tables,
/// checking its format version and lowest minor (ADRs 0055 and 0098).
///
/// # Errors
///
/// As [`user_configuration`], plus `setting_not_applicable` when a key outside
/// the machine-specific group-member scope appears under `[group_member.<name>]`.
pub fn user_configuration_with_members(
    layer: SettingsLayer,
    text: &str,
    engine: Product,
    version: &ProductVersion,
) -> Result<(Values, BTreeMap<String, Values>), SettingsError> {
    let (tables, clear) = file_tables(
        layer,
        text,
        &USER_CONFIGURATION,
        &["settings", "group_member"],
        Some(version),
    )?;
    let mut values = Values::read(layer, &tables[0], engine)?;
    if let Some(clear) = clear {
        let cleared = parse_clear_keys(layer, &USER_CONFIGURATION, &clear)?;
        values.apply_clear(layer, &cleared, engine, layer.is_configuration())?;
    }
    let members = parse_group_members(&tables[1], engine)?;
    Ok((values, members))
}

/// The settings of the project configuration at `path`, nested as the
/// file nests them, as a Client sends them to a Daemon's `config.explain`;
/// `None` when there is no such file. Blocking.
///
/// # Errors
///
/// `setting_invalid` for a file that is no project configuration.
pub fn project_settings(path: &Path) -> Result<Option<Map<String, Value>>, SettingsError> {
    let layer = SettingsLayer::ProjectConfiguration;
    match read(path, layer)? {
        Some(text) => {
            let (mut tables, clear) =
                file_tables(layer, &text, &USER_CONFIGURATION, &["settings"], None)?;
            let mut settings = tables.remove(0);
            if let Some(clear) = clear {
                let cleared = parse_clear_keys(layer, &USER_CONFIGURATION, &clear)?;
                apply_clear_to_map(layer, &cleared, &mut settings)?;
            }
            Ok(Some(settings))
        }
        None => Ok(None),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads a machine settings file under the caller's blocking policy"
)]
fn read(path: &Path, layer: SettingsLayer) -> Result<Option<String>, SettingsError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(invalid_file(
            path.display().to_string(),
            layer,
            error.to_string(),
        )),
    }
}

fn invalid_file(file: String, layer: SettingsLayer, reason: String) -> SettingsError {
    SettingsError::Invalid {
        key: file,
        layer: Some(layer),
        reason,
    }
}

/// Reads a project configuration's text, which keeps ADR 0030's default
/// rule.
///
/// # Errors
///
/// `setting_invalid` for text that is no such file,
/// `format_version_unsupported` for one of a version this engine cannot
/// read, and the refusals of [`Values::read`] for its keys.
pub fn configuration(
    layer: SettingsLayer,
    text: &str,
    engine: Product,
) -> Result<Values, SettingsError> {
    let (tables, clear) = file_tables(layer, text, &USER_CONFIGURATION, &["settings"], None)?;
    let mut values = Values::read(layer, &tables[0], engine)?;
    if let Some(clear) = clear {
        let cleared = parse_clear_keys(layer, &USER_CONFIGURATION, &clear)?;
        values.apply_clear(layer, &cleared, engine, layer.is_configuration())?;
    }
    Ok(values)
}

/// Reads an Operator policy's text, whose version is its digest, on an
/// engine of `engine` at the Product version `version`.
///
/// # Errors
///
/// As [`user_configuration`], and `setting_invalid` for a cap on a key that
/// is no count or duration.
pub fn operator_policy(
    text: &str,
    engine: Product,
    version: &ProductVersion,
) -> Result<Policy, SettingsError> {
    let layer = SettingsLayer::OperatorPolicy;
    let (tables, clear) = file_tables(
        layer,
        text,
        &OPERATOR_POLICY,
        &["settings", "lock", "cap", "managed", "group_member"],
        Some(version),
    )?;
    let marked_managed = text
        .parse::<DocumentMut>()
        .is_ok_and(|document| document.contains_key("managed"));
    let managed = if marked_managed {
        Some(
            serde_json::from_value(Value::Object(tables[3].clone())).map_err(|error| {
                invalid_file(
                    OPERATOR_POLICY.name.to_owned(),
                    layer,
                    format!("`managed` does not read: {error}"),
                )
            })?,
        )
    } else {
        None
    };
    let mut settings = Values::read(layer, &tables[0], engine)?;
    if let Some(clear) = clear {
        let cleared = parse_clear_keys(layer, &OPERATOR_POLICY, &clear)?;
        settings.apply_clear(layer, &cleared, engine, layer.is_configuration())?;
    }
    let policy = Policy {
        settings,
        lock: Values::read(layer, &tables[1], engine)?,
        cap: Values::read(layer, &tables[2], engine)?,
        group_members: parse_group_members(&tables[4], engine)?,
        version: Some(policy_version(text)),
        managed,
    };
    policy.check_caps()?;
    Ok(policy)
}

/// Parses a `[group_member]` table mapping Group member names to their
/// machine-specific settings (ADRs 0028 and 0055; #1617).
fn parse_group_members(
    table: &Map<String, Value>,
    engine: Product,
) -> Result<BTreeMap<String, Values>, SettingsError> {
    let mut members = BTreeMap::new();
    for (member, entry) in table {
        if !goodfetch_protocol::group::is_group_member_name(member) {
            return Err(SettingsError::Invalid {
                key: format!("group_member.{member}"),
                layer: Some(SettingsLayer::GroupMember),
                reason: format!(
                    "`{member}` cannot name a Group member: use 1 to 63 lowercase letters, digits or hyphens, \
                     starting and ending with a letter or digit"
                ),
            });
        }
        let Some(nested) = entry.as_object() else {
            return Err(SettingsError::Invalid {
                key: format!("group_member.{member}"),
                layer: Some(SettingsLayer::GroupMember),
                reason: format!("`group_member.{member}` is not a table"),
            });
        };
        let values = Values::read(SettingsLayer::GroupMember, nested, engine)?;
        for key in values.every_key() {
            if !goodfetch_protocol::setting_scopes::group_member_sets(key) {
                return Err(SettingsError::NotApplicable {
                    key: key.to_owned(),
                    layer: SettingsLayer::GroupMember,
                    fix: format!(
                        "`{key}` is shared across the group: only machine-specific settings (local addresses, TLS files and browser paths) may be set at the group-member scope"
                    ),
                });
            }
        }
        members.insert(member.clone(), values);
    }
    Ok(members)
}

/// An Operator policy's version: `sha256:` and the first 16 hex digits of
/// its text's digest.
pub fn policy_version(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest
        .iter()
        .take(8)
        .fold("sha256:".to_owned(), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

type FileTables = (Vec<Map<String, Value>>, Option<Value>);

/// The file's `tables`, each empty when absent, plus any top-level `clear`
/// list, after checking its `version` and refusing any other top-level entry:
/// a shared file, read by an engine at the Product version `shared`, under
/// `format`'s rule and its lowest minor (ADR 0098), and a project's under
/// ADR 0030's default rule.
fn file_tables(
    layer: SettingsLayer,
    text: &str,
    format: &'static Format,
    tables: &[&str],
    shared: Option<&ProductVersion>,
) -> Result<FileTables, SettingsError> {
    let invalid = |reason: String| invalid_file(format.name.to_owned(), layer, reason);
    let document: DocumentMut = text
        .parse()
        .map_err(|error: toml_edit::TomlError| invalid(error.message().to_owned()))?;
    let Value::Object(mut top) = json_of_table(document.as_table()) else {
        return Err(invalid("expected a table".to_owned()));
    };
    let version = top
        .remove("version")
        .and_then(|version| version.as_str().map(str::to_owned))
        .ok_or_else(|| invalid("it names no `version`".to_owned()))?;
    let found: ProtocolVersion = version
        .parse()
        .map_err(|_| invalid(format!("`{version}` is no `major.minor` version")))?;
    let lowest_minor = match top.remove(LOWEST_MINOR_KEY) {
        None => 0,
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|number| u16::try_from(number).ok())
            .ok_or_else(|| invalid(format!("`{LOWEST_MINOR_KEY}` is no minor")))?,
        Some(_) => return Err(invalid(format!("`{LOWEST_MINOR_KEY}` is no minor"))),
    };
    let refusal = match shared {
        Some(version) => Opener::new(format, version.major_minor())
            .check(&Marker {
                version: found,
                lowest_minor,
            })
            .err()
            .map(|refusal| (refusal.compatibility, refusal.install)),
        None => match Rule::Default.compatibility(format.version, found) {
            Compatibility::Compatible => None,
            other => Some((other, None)),
        },
    };
    if let Some((compatibility, install)) = refusal {
        return Err(SettingsError::Format {
            layer,
            format: format.name,
            found: found.to_string(),
            supported: format.version.to_string(),
            compatibility,
            install,
        });
    }
    let clear = top.remove("clear");
    let mut found_tables = Vec::new();
    for table in tables {
        match top.remove(*table) {
            None => found_tables.push(Map::new()),
            Some(Value::Object(entries)) => found_tables.push(entries),
            Some(_) => return Err(invalid(format!("`{table}` is not a table"))),
        }
    }
    if let Some(other) = top.keys().next() {
        return Err(invalid(format!(
            "`{other}` is no part of this file; settings go in `[settings]`"
        )));
    }
    Ok((found_tables, clear))
}

/// Validates a top-level `clear = ["key.path", ...]` list into canonical
/// catalog [`Key`]s, rejecting non-lists, non-strings, malformed paths,
/// duplicate entries, unknown keys (with full dotted name), and non-clearable
/// settings.
fn parse_clear_keys(
    layer: SettingsLayer,
    format: &'static Format,
    clear: &Value,
) -> Result<Vec<Key>, SettingsError> {
    let invalid = |reason: String| invalid_file(format.name.to_owned(), layer, reason);
    let Some(entries) = clear.as_array() else {
        return Err(invalid("`clear` must be a list of setting keys".to_owned()));
    };
    let mut seen = BTreeSet::new();
    let mut resolved = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(key) = entry.as_str() else {
            return Err(invalid(
                "each entry of `clear` must be a setting key string".to_owned(),
            ));
        };
        if key.is_empty() || key.split('.').any(str::is_empty) {
            return Err(invalid(format!(
                "`clear` entry `{key}` is not a valid setting key"
            )));
        }
        if !seen.insert(key) {
            return Err(invalid(format!("duplicate entry `{key}` in `clear`")));
        }
        let Some(found) = keys::find(key) else {
            return Err(SettingsError::Unknown {
                closest: keys::closest(key).map(str::to_owned),
                key: key.to_owned(),
                layer: Some(layer),
            });
        };
        if !found.setting.clearable {
            return Err(SettingsError::Invalid {
                key: key.to_owned(),
                layer: Some(layer),
                reason: "expected a value; `null` does not clear this setting".to_owned(),
            });
        }
        resolved.push(found);
    }
    Ok(resolved)
}

/// Collects every flattened dotted key present in a parsed `[settings]` JSON
/// map (including literal quoted dotted keys like `"a.b"` and partially quoted
/// paths) so `project_settings` detects `[settings]` vs `clear` conflicts
/// identically to [`Values::apply_clear`].
fn collect_flattened_keys(prefix: &str, map: &Map<String, Value>, out: &mut BTreeSet<String>) {
    for (name, value) in map {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        if keys::find(&path).is_some() {
            out.insert(path);
        } else if let (true, Some(nested)) = (keys::is_prefix(&path), value.as_object()) {
            collect_flattened_keys(&path, nested, out);
        } else {
            out.insert(path);
        }
    }
}

/// Inserts validated `clear` keys as `Value::Null` into a raw `[settings]` map
/// (for [`project_settings`]), rejecting any key already set under any quoting
/// or nesting form.
fn apply_clear_to_map(
    layer: SettingsLayer,
    cleared: &[Key],
    settings: &mut Map<String, Value>,
) -> Result<(), SettingsError> {
    let mut existing = BTreeSet::new();
    collect_flattened_keys("", settings, &mut existing);
    for &key in cleared {
        let name = key.setting.name;
        if existing.contains(name)
            || existing
                .iter()
                .any(|present| clear_key_overlaps(present, name))
        {
            return Err(SettingsError::Invalid {
                key: name.to_owned(),
                layer: Some(layer),
                reason: format!(
                    "`{name}` cannot be both set in `[settings]` and listed in `clear`"
                ),
            });
        }
        let segments: Vec<&str> = name.split('.').collect();
        let mut current = &mut *settings;
        for (index, segment) in segments.iter().enumerate() {
            if index + 1 == segments.len() {
                current.insert((*segment).to_owned(), Value::Null);
            } else {
                let slot = current
                    .entry((*segment).to_owned())
                    .or_insert_with(|| Value::Object(Map::new()));
                let Some(next) = slot.as_object_mut() else {
                    return Err(SettingsError::Invalid {
                        key: name.to_owned(),
                        layer: Some(layer),
                        reason: format!("`{name}` conflicts with an entry in `[settings]`"),
                    });
                };
                current = next;
            }
        }
        existing.insert(name.to_owned());
    }
    Ok(())
}

/// A TOML table as the JSON value its readers check, its tables nested.
pub(crate) fn json_of_table(table: &toml_edit::Table) -> Value {
    Value::Object(
        table
            .iter()
            .filter_map(|(name, item)| json_of_item(item).map(|value| (name.to_owned(), value)))
            .collect(),
    )
}

fn json_of_item(item: &Item) -> Option<Value> {
    match item {
        Item::None => None,
        Item::Value(value) => Some(json_of_value(value)),
        Item::Table(table) => Some(json_of_table(table)),
        Item::ArrayOfTables(tables) => {
            Some(Value::Array(tables.iter().map(json_of_table).collect()))
        }
    }
}

fn json_of_value(value: &toml_edit::Value) -> Value {
    match value {
        toml_edit::Value::String(text) => Value::String(text.value().clone()),
        toml_edit::Value::Integer(number) => Value::Number(Number::from(*number.value())),
        toml_edit::Value::Float(number) => {
            Number::from_f64(*number.value()).map_or(Value::Null, Value::Number)
        }
        toml_edit::Value::Boolean(boolean) => Value::Bool(*boolean.value()),
        toml_edit::Value::Datetime(datetime) => Value::String(datetime.value().to_string()),
        toml_edit::Value::Array(array) => Value::Array(array.iter().map(json_of_value).collect()),
        toml_edit::Value::InlineTable(table) => Value::Object(
            table
                .iter()
                .map(|(name, value)| (name.to_owned(), json_of_value(value)))
                .collect(),
        ),
    }
}

/// The settings files' fuzz target's body (ADR 0067): reads `data` as an
/// Operator policy and as user configuration, on both Products' engines;
/// a configuration that reads, rewritten with each value it applies (including
/// `clear`-ed `Value::Null` entries), reads back the same. It panics only on
/// a bug.
pub fn fuzz_settings_file(data: &[u8]) {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION"))
        .expect("invariant: the crate's version is a Product version");
    for product in [Product::Collie, Product::Foxhound] {
        let _ = operator_policy(text, product, &version);
        if let Ok(read) =
            user_configuration(SettingsLayer::UserConfiguration, text, product, &version)
        {
            for (key, value) in read.applied() {
                let rewritten = rewrite(text, "settings", key, value)
                    .expect("invariant: a file that read rewrites");
                let again = user_configuration(
                    SettingsLayer::UserConfiguration,
                    &rewritten,
                    product,
                    &version,
                )
                .expect("invariant: a rewritten file reads");
                assert_eq!(
                    again.applied().collect::<BTreeMap<_, _>>(),
                    read.applied().collect::<BTreeMap<_, _>>(),
                    "a rewrite changed what the file sets"
                );
            }
        }
        let Ok(read) = configuration(SettingsLayer::UserConfiguration, text, product) else {
            continue;
        };
        for (key, value) in read.applied() {
            let rewritten = rewrite(text, "settings", key, value)
                .expect("invariant: a file that read rewrites");
            let again = configuration(SettingsLayer::UserConfiguration, &rewritten, product)
                .expect("invariant: a rewritten file reads");
            assert_eq!(
                again.applied().collect::<BTreeMap<_, _>>(),
                read.applied().collect::<BTreeMap<_, _>>(),
                "a rewrite changed what the file sets"
            );
        }
    }
}
