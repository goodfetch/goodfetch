//! One layer's values, read from settings nested by key as every layer
//! writes them (a file's table, a Run's `settings`, a Recipe's manifest):
//! each path is walked until it names a key, a name may hold several
//! segments (`"crawl.retry"`), and a key's value is checked against its
//! kind, a Session source's `domains` against the Public Suffix List as
//! well (ADR 0056). The product check comes first (ADR 0087): a key only the other
//! Product honours, or the part of a key's value only it honours, such as a
//! channel's Foxhound events, is kept aside, unapplied, in a configuration
//! file, which both Products share, and refused with `not_in_product`
//! anywhere else.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_protocol::catalog::{Product, Setting, ValueKind};
use goodfetch_protocol::entries::others_part;
use goodfetch_protocol::page::LOCATOR_TEST_ID_ATTRIBUTE;
use goodfetch_protocol::plugin::hook::HOOKS;
use goodfetch_protocol::plugin::settings::{PLUGINS, PluginEntry};
use goodfetch_protocol::secrets::code_sources::CODE_SOURCES;
use goodfetch_protocol::secrets::placeholders::SECRETS_PLACEHOLDERS;
use goodfetch_protocol::settings::http_credentials::HttpCredential;
use goodfetch_protocol::settings::session_source::{SESSION_SOURCE_SHAPE, SessionSource};
use goodfetch_protocol::settings::{
    RunOrigin, SESSION_ALLOWED_SOURCES, SESSION_HTTP_CREDENTIALS, SESSION_SOURCE, SettingLimit,
    SettingsLayer,
};
use serde_json::{Map, Value, json};

use super::error::SettingsError;
use super::keys::{self, Key};
use crate::host_name;

/// Who gave a value: where a run-layer value came from, whether a Client
/// acting for a model gave it, and whether it has only the run layer's
/// authority wherever its layer ranks it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Given {
    pub(crate) origin: Option<RunOrigin>,
    pub(crate) for_model: bool,
    pub(crate) run_authority: bool,
}

/// A value a configuration file keeps aside, unapplied: a key, or the
/// part of a key's value, only another Product honours.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Aside {
    pub(crate) value: Value,
    /// The Product that honours it.
    pub(crate) product: Product,
}

/// What one layer sets.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Values {
    /// The keys the engine's Product honours. Seen by the settings
    /// module's own tests, which set one directly.
    pub(super) applied: BTreeMap<&'static str, Value>,
    /// The keys, or parts of a key's value, only the other Product
    /// honours, kept aside in a configuration file.
    others: BTreeMap<&'static str, Aside>,
    pub(crate) origin: Option<RunOrigin>,
    /// Whether a Client acting for a model gave them (ADR 0092).
    pub(crate) for_model: bool,
    /// Whether they have only the run layer's authority, as a project
    /// configuration sent to an Exposed Daemon (ADR 0083).
    pub(crate) run_authority: bool,
}

impl Values {
    /// Reads `nested`, the values `layer` gives, on an engine of `engine`.
    ///
    /// # Errors
    ///
    /// `setting_unknown` for a key no Product knows, `setting_invalid` for
    /// a value not of its key's kind or a Session source domain below its
    /// registrable domain, and, outside configuration,
    /// `not_in_product` for a key `engine` lacks.
    pub fn read(
        layer: SettingsLayer,
        nested: &Map<String, Value>,
        engine: Product,
    ) -> Result<Self, SettingsError> {
        let mut values = Self::default();
        walk(
            layer,
            "",
            nested,
            engine,
            layer.is_configuration(),
            &mut values,
        )?;
        Ok(values)
    }

    /// Applies validated top-level `clear` keys as explicit `Value::Null`
    /// entries after `[settings]` has been parsed, rejecting any key that is
    /// already set in `[settings]` under any quoting or nesting form.
    ///
    /// # Errors
    ///
    /// `setting_invalid` when a cleared key is already set in `[settings]` or
    /// is not clearable, and, outside configuration, `not_in_product` for a
    /// key `engine` lacks.
    pub(super) fn apply_clear(
        &mut self,
        layer: SettingsLayer,
        cleared: &[Key],
        engine: Product,
        skip_other_product: bool,
    ) -> Result<(), SettingsError> {
        for &key in cleared {
            let name = key.setting.name;
            if self.value(name).is_some() {
                return Err(SettingsError::Invalid {
                    key: name.to_owned(),
                    layer: Some(layer),
                    reason: format!(
                        "`{name}` cannot be both set in `[settings]` and listed in `clear`"
                    ),
                });
            }
            leaf(layer, key, &Value::Null, engine, skip_other_product, self)?;
        }
        Ok(())
    }

    /// Reads `nested` at `layer` for `product`, setting aside any key or
    /// value part that only a wider Product honours instead of refusing it
    /// with `not_in_product`, while keeping `layer` on any `setting_unknown`
    /// or `setting_invalid` refusal. Used to resolve preliminary remote
    /// Checkpoint download settings before the Checkpoint's recorded Recipe
    /// is read (ADR 0096).
    ///
    /// # Errors
    ///
    /// `setting_unknown` for a key no Product knows, and `setting_invalid`
    /// for a value not of its key's kind or a Session source domain below
    /// its registrable domain.
    pub fn read_for_product(
        layer: SettingsLayer,
        nested: &Map<String, Value>,
        product: Product,
    ) -> Result<Self, SettingsError> {
        let mut values = Self::default();
        walk(layer, "", nested, product, true, &mut values)?;
        Ok(values)
    }

    /// The same, from the run layer's `origin`.
    #[must_use]
    pub fn from_origin(mut self, origin: RunOrigin) -> Self {
        self.origin = Some(origin);
        self
    }

    /// The same, given by a Client acting for a model, which sets no key a
    /// model may not (ADR 0092).
    #[must_use]
    pub fn from_model(mut self) -> Self {
        self.for_model = true;
        self
    }

    /// The same, with only the run layer's authority while keeping its
    /// layer's rank, as a project configuration a Client sends to an
    /// Exposed Daemon: it widens nothing reserved to configuration (ADR
    /// 0083).
    #[must_use]
    pub fn with_run_authority(mut self) -> Self {
        self.run_authority = true;
        self
    }

    /// Who gave its values.
    pub(crate) fn given(&self) -> Given {
        Given {
            origin: self.origin,
            for_model: self.for_model,
            run_authority: self.run_authority,
        }
    }

    /// Whether it sets nothing, applied or not.
    pub fn is_empty(&self) -> bool {
        self.applied.is_empty() && self.others.is_empty()
    }

    /// The value it sets for `key`, if it applies it.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.applied.get(key)
    }

    /// The keys it sets and applies, in order.
    pub fn keys(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.applied.keys().copied()
    }

    /// The value it sets for `key`, applied or the other Product's: the
    /// applied one wins.
    pub(crate) fn value(&self, key: &str) -> Option<&Value> {
        self.applied
            .get(key)
            .or_else(|| self.others.get(key).map(|aside| &aside.value))
    }

    /// Every key it sets, applied or the other Product's, in key order.
    pub(crate) fn every_key(&self) -> Vec<&'static str> {
        let mut keys: Vec<&'static str> = self
            .applied
            .keys()
            .chain(self.others.keys())
            .copied()
            .collect();
        keys.sort_unstable();
        keys
    }

    /// The entries it sets and applies, in key order.
    pub fn applied(&self) -> impl Iterator<Item = (&'static str, &Value)> + '_ {
        self.applied.iter().map(|(key, value)| (*key, value))
    }

    /// The entries only the other Product honours, each with that
    /// Product, in key order.
    pub(crate) fn others(&self) -> impl Iterator<Item = (&'static str, &Aside)> + '_ {
        self.others.iter().map(|(key, aside)| (*key, aside))
    }

    /// The entries it sets and applies, owned, in key order.
    pub(crate) fn into_applied(self) -> impl Iterator<Item = (&'static str, Value)> {
        self.applied.into_iter()
    }

    /// Merges `other`'s entries over this layer's, combining each key's
    /// values under [`over`] so maps merge and scalars override.
    pub fn merge_from(&mut self, other: &Self) {
        for (name, value) in &other.applied {
            match self.applied.get(*name) {
                Some(existing) => {
                    let merged = keys::find(name)
                        .map_or_else(|| value.clone(), |key| over(key.setting, existing, value));
                    self.applied.insert(name, merged);
                }
                None => {
                    self.applied.insert(name, value.clone());
                }
            }
        }
        for (name, aside) in &other.others {
            self.others.insert(name, aside.clone());
        }
    }

    /// Combines `nearer` over `self`, key by key, merging `secrets.placeholders`
    /// placeholder by placeholder (ADR 0092) so a nearer scope (such as a
    /// Session over a Label) overrides only the placeholders it binds while
    /// preserving the rest.
    #[must_use]
    pub fn with_nearer(&self, nearer: &Self) -> Self {
        if self.is_empty() {
            return nearer.clone();
        }
        if nearer.is_empty() {
            return self.clone();
        }
        let mut combined = self.clone();
        for (name, value) in &nearer.applied {
            let merged = match (combined.applied.get(name), keys::find(name)) {
                (Some(below), Some(key)) => over(key.setting, below, value),
                _ => value.clone(),
            };
            combined.applied.insert(*name, merged);
        }
        combined.origin = nearer.origin.or(self.origin);
        combined.for_model = self.for_model || nearer.for_model;
        combined.run_authority = self.run_authority || nearer.run_authority;
        combined
    }
}

fn walk(
    layer: SettingsLayer,
    prefix: &str,
    table: &Map<String, Value>,
    engine: Product,
    skip_other_product: bool,
    values: &mut Values,
) -> Result<(), SettingsError> {
    for (name, value) in table {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        if let Some(key) = keys::find(&path) {
            leaf(layer, key, value, engine, skip_other_product, values)?;
        } else if let (true, Some(table)) = (keys::is_prefix(&path), value.as_object()) {
            walk(layer, &path, table, engine, skip_other_product, values)?;
        } else {
            return Err(SettingsError::Unknown {
                closest: keys::closest(&path).map(str::to_owned),
                key: path,
                layer: Some(layer),
            });
        }
    }
    Ok(())
}

fn leaf(
    layer: SettingsLayer,
    key: Key,
    value: &Value,
    engine: Product,
    skip_other_product: bool,
    values: &mut Values,
) -> Result<(), SettingsError> {
    let name = key.setting.name;
    if !engine.contains(key.product) {
        if skip_other_product {
            let aside = Aside {
                value: value.clone(),
                product: key.product,
            };
            values.others.insert(name, aside);
            return Ok(());
        }
        return Err(SettingsError::NotInProduct {
            key: name.to_owned(),
            needs: key.product,
        });
    }
    let checked = if value.is_null() {
        if key.setting.clearable {
            Ok(())
        } else {
            Err("expected a value; `null` does not clear this setting".to_owned())
        }
    } else {
        key.setting.kind.check(value)
    };
    checked.map_err(|reason| SettingsError::Invalid {
        key: name.to_owned(),
        layer: Some(layer),
        reason,
    })?;
    if name == SESSION_SOURCE.name
        && let Ok(source) = serde_json::from_value::<SessionSource>(value.clone())
    {
        check_session_source(&source, Some(layer))?;
    }
    if matches!(
        key.setting.kind,
        ValueKind::List(ValueKind::Shape(shape)) if shape.name == SESSION_SOURCE_SHAPE.name
    ) && let Some(items) = value.as_array()
    {
        let mut parsed = Vec::with_capacity(items.len());
        for item in items {
            if let Ok(source) = serde_json::from_value::<SessionSource>(item.clone()) {
                check_session_source_for_key(name, &source, Some(layer))?;
                parsed.push(source);
            }
        }
        if items.len() > 1
            && let Some(exempt) = parsed
                .iter()
                .find(|source| source.is_exempt_from_pool_rotation())
        {
            return Err(SettingsError::Invalid {
                key: name.to_owned(),
                layer: Some(layer),
                reason: format!(
                    "`{}` sources (`profile_directory`, `running_browser`, `cdp_url`) are never rotated and cannot be combined with other entries in `{name}`",
                    exempt.kind(),
                ),
            });
        }
    }
    if name == SESSION_HTTP_CREDENTIALS.name
        && let Ok(entries) = serde_json::from_value::<Vec<HttpCredential>>(value.clone())
    {
        check_http_credentials(&entries, Some(layer))?;
    }
    if name == LOCATOR_TEST_ID_ATTRIBUTE.name
        && let Some(attr) = value.as_str()
    {
        check_test_id_attribute(attr, Some(layer))?;
    }
    let Some(part) = others_part(key.setting, value, engine) else {
        values.applied.insert(name, value.clone());
        return Ok(());
    };
    if !skip_other_product {
        return Err(SettingsError::NotInProduct {
            key: part.first,
            needs: part.needs,
        });
    }
    values.others.insert(
        name,
        Aside {
            value: part.theirs,
            product: part.needs,
        },
    );
    values.applied.insert(name, part.kept);
    Ok(())
}

/// Whether `name` is a valid HTML attribute name for `locator.test_id_attribute`
/// (ADRs 0083 and 0085): non-empty and free of whitespace, control characters,
/// quotes, `/`, `=`, and `>`.
#[must_use]
pub fn is_valid_html_attribute(name: &str) -> bool {
    !name.is_empty()
        && !name.chars().any(|ch| {
            ch.is_whitespace() || ch.is_control() || matches!(ch, '"' | '\'' | '>' | '/' | '=')
        })
}

/// Checks that `locator.test_id_attribute` names a valid HTML attribute
/// (ADRs 0083 and 0085).
fn check_test_id_attribute(name: &str, layer: Option<SettingsLayer>) -> Result<(), SettingsError> {
    if is_valid_html_attribute(name) {
        return Ok(());
    }
    Err(SettingsError::Invalid {
        key: LOCATOR_TEST_ID_ATTRIBUTE.name.to_owned(),
        layer,
        reason: format!(
            "`{name}` is not a valid HTML attribute name: give a non-empty name without whitespace, quotes, `/`, `=`, `>`, or control characters"
        ),
    })
}

/// Checks that `source` satisfies ADR 0056's structural and domain rules:
/// `state_file` sets either `path` or `upload`, browser and Profile directory
/// sources list at least one domain, `*` is accepted only when written
/// explicitly, and every other domain is a registrable domain, address, or
/// host without a Public Suffix List registrable domain.
///
/// # Errors
///
/// [`SettingsError::Invalid`] when `source` violates the structural or
/// wildcard rules, or [`SettingsError::NotRegistrable`] for the first domain
/// that lies below its registrable domain, naming that registrable domain.
pub fn check_session_source(
    source: &SessionSource,
    layer: Option<SettingsLayer>,
) -> Result<(), SettingsError> {
    check_session_source_for_key(SESSION_SOURCE.name, source, layer)
}

/// Checks that `source` satisfies ADR 0056's structural and registrable-domain
/// rules, naming `key` in any [`SettingsError::Invalid`] or
/// [`SettingsError::NotRegistrable`] refusal.
///
/// # Errors
///
/// [`SettingsError::Invalid`] when `source` violates structural or wildcard
/// rules, or [`SettingsError::NotRegistrable`] for the first domain that lies
/// below its registrable domain, naming that registrable domain.
pub fn check_session_source_for_key(
    key: &str,
    source: &SessionSource,
    layer: Option<SettingsLayer>,
) -> Result<(), SettingsError> {
    source
        .validate_shape()
        .map_err(|reason| SettingsError::Invalid {
            key: key.to_owned(),
            layer,
            reason,
        })?;
    source.domains().iter().try_for_each(|domain| {
        if domain == "*" {
            return Ok(());
        }
        let Some(host_key) = host_name::key(domain) else {
            return Ok(());
        };
        match host_name::registrable(&host_key) {
            Some(registrable) if registrable != host_key => Err(SettingsError::NotRegistrable {
                key: key.to_owned(),
                layer,
                domain: domain.clone(),
                registrable: registrable.to_owned(),
            }),
            _ => Ok(()),
        }
    })
}

/// The runtime environment under which an engine judges a [`SessionSource`]
/// where a Run starts, a Session opens, or `identity.import` runs (ADR 0056).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionSourcePolicy {
    /// Whether this engine is a Daemon with accounts (including an Exposed
    /// Daemon with accounts and any member of a Daemon group).
    pub daemon_with_accounts: bool,
    /// Operator policy's `session.allowed_sources` allowlist, when set.
    pub allowed_sources: Option<Vec<String>>,
    /// Whether a Browser host (`browser.host`) serves the Run's Sessions.
    pub browser_host_served: bool,
    /// Whether `cdp_url` must name explicit `domains` (required for
    /// `identity.import`, a Client acting for a model, or a Recipe run).
    pub require_cdp_url_domains: bool,
}

/// Checks `source` (set in `layer`) against ADR 0056's rules for this engine's
/// [`SessionSourcePolicy`]:
///
/// - Structural and domain rules ([`check_session_source`]), plus `cdp_url`'s
///   `domains` requirement for imports, model Clients, and Recipe runs.
/// - Operator policy's `session.allowed_sources`, when set, locks which kinds
///   may be used on any engine.
/// - On a Daemon with accounts, `state_file` is accepted only as an uploaded
///   body (`upload`), never a server `path`.
/// - On a Daemon with accounts, the kinds read on the Daemon's own machine
///   (`profile_directory`, `installed_browser`, `running_browser`, `cdp_url`)
///   are refused unless Operator policy allows them in
///   `session.allowed_sources` or a Browser host serves the Run.
///
/// # Errors
///
/// [`SettingsError::Invalid`], [`SettingsError::NotRegistrable`],
/// [`SettingsError::NotApplicable`], or [`SettingsError::Locked`], each naming
/// its fix.
pub fn check_session_source_policy(
    source: &SessionSource,
    layer: SettingsLayer,
    policy: &SessionSourcePolicy,
) -> Result<(), SettingsError> {
    check_session_source(source, Some(layer))?;
    let kind = source.kind();
    if matches!(source, SessionSource::CdpUrl { domains: None, .. })
        && policy.require_cdp_url_domains
    {
        return Err(SettingsError::Invalid {
            key: SESSION_SOURCE.name.to_owned(),
            layer: Some(layer),
            reason: "`cdp_url` requires `domains` for an import, a model Client, or a Recipe run: list registrable domains or write `[\"*\"]` explicitly".to_owned(),
        });
    }
    if let Some(allowed) = &policy.allowed_sources
        && !allowed.iter().any(|entry| entry == kind)
    {
        return Err(SettingsError::Locked {
            key: SESSION_SOURCE.name.to_owned(),
            layer,
            limit: SettingLimit {
                key: SESSION_ALLOWED_SOURCES.name.to_owned(),
                layer: SettingsLayer::OperatorPolicy,
                value: json!(allowed),
                origin: None,
            },
            fix: format!(
                "use one of the allowed `session.source` kinds ({}), or ask an operator to add `{kind}` to `session.allowed_sources` in Operator policy",
                if allowed.is_empty() {
                    "none".to_owned()
                } else {
                    allowed.join(", ")
                }
            ),
        });
    }
    if policy.daemon_with_accounts {
        if matches!(source, SessionSource::StateFile { path: Some(_), .. }) {
            return Err(SettingsError::NotApplicable {
                key: SESSION_SOURCE.name.to_owned(),
                layer,
                fix: "on a Daemon with accounts, upload the state file's contents in `session.source.upload` instead of passing a server `path`".to_owned(),
            });
        }
        let allowed_by_policy = policy
            .allowed_sources
            .as_ref()
            .is_some_and(|allowed| allowed.iter().any(|entry| entry == kind));
        if source.reads_on_daemon_machine() && !allowed_by_policy && !policy.browser_host_served {
            return Err(SettingsError::Locked {
                key: SESSION_SOURCE.name.to_owned(),
                layer,
                limit: SettingLimit {
                    key: SESSION_ALLOWED_SOURCES.name.to_owned(),
                    layer: SettingsLayer::OperatorPolicy,
                    value: json!(["saved_identity", "state_file", "cookie_header"]),
                    origin: None,
                },
                fix: format!(
                    "`{kind}` reads from the Daemon's own machine, which is off by default on a Daemon with accounts: serve the Run through a Browser host (`browser.host`), use `saved_identity` or an uploaded `state_file`, or ask an operator to allow `{kind}` in `session.allowed_sources` in Operator policy"
                ),
            });
        }
    }
    Ok(())
}

/// What changed when a person's configuration edit widened a `session.source`'s
/// allowed `domains` (ADR 0056).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WidenedSourceDomains {
    /// The `session.source` kind after the edit.
    pub source_kind: &'static str,
    /// The normalized domains allowed before the edit (sorted).
    pub before: Vec<String>,
    /// The normalized domains allowed after the edit (sorted).
    pub after: Vec<String>,
    /// The newly added domains (or `"*"`), sorted.
    pub added: Vec<String>,
}

/// Returns [`Some`] when editing `session.source` from `before` to `after`
/// widens its allowed `domains` (adds a domain not previously allowed, adds
/// `"*"`, or removes an explicit `domains` filter on `cdp_url`/`state_file`).
#[must_use]
pub(crate) fn widened_source_domains(
    before: Option<&SessionSource>,
    after: Option<&SessionSource>,
) -> Option<WidenedSourceDomains> {
    let after = after?;
    let after_domains = effective_domains(after)?;
    let before_domains = before.and_then(effective_domains).unwrap_or_default();
    if before_domains.contains("*") {
        return None;
    }
    let added: Vec<String> = after_domains.difference(&before_domains).cloned().collect();
    if added.is_empty() {
        return None;
    }
    Some(WidenedSourceDomains {
        source_kind: after.kind(),
        before: before_domains.into_iter().collect(),
        after: after_domains.into_iter().collect(),
        added,
    })
}

fn effective_domains(source: &SessionSource) -> Option<BTreeSet<String>> {
    match source {
        SessionSource::ProfileDirectory { domains, .. }
        | SessionSource::InstalledBrowser { domains, .. }
        | SessionSource::RunningBrowser { domains, .. } => Some(normalize_domain_set(domains)),
        SessionSource::CdpUrl { domains, .. } | SessionSource::StateFile { domains, .. } => {
            match domains {
                Some(list) => Some(normalize_domain_set(list)),
                None => Some(BTreeSet::from(["*".to_owned()])),
            }
        }
        SessionSource::CookieHeader { domain, .. } => {
            Some(normalize_domain_set(std::slice::from_ref(domain)))
        }
        SessionSource::SavedIdentity { .. } => None,
    }
}

fn normalize_domain_set(domains: &[String]) -> BTreeSet<String> {
    domains
        .iter()
        .filter_map(|domain| {
            if domain == "*" {
                return Some("*".to_owned());
            }
            let key = host_name::key(domain)?;
            Some(host_name::registrable(&key).unwrap_or(&key).to_owned())
        })
        .collect()
}

/// Checks that each entry of `session.http_credentials` lists only registrable
/// domains (or `*`, an address, or a host the Public Suffix List gives none,
/// ADR 0092).
///
/// # Errors
///
/// [`SettingsError::NotRegistrable`] for the first domain that lies below its
/// registrable domain, naming that registrable domain.
pub(super) fn check_http_credentials(
    entries: &[HttpCredential],
    layer: Option<SettingsLayer>,
) -> Result<(), SettingsError> {
    entries
        .iter()
        .flat_map(|entry| entry.domains.iter())
        .try_for_each(|domain| {
            if domain == "*" {
                return Ok(());
            }
            let Some(key) = host_name::key(domain) else {
                return Ok(());
            };
            match host_name::registrable(&key) {
                Some(registrable) if registrable != key => Err(SettingsError::NotRegistrable {
                    key: SESSION_HTTP_CREDENTIALS.name.to_owned(),
                    layer,
                    domain: domain.clone(),
                    registrable: registrable.to_owned(),
                }),
                _ => Ok(()),
            }
        })
}

/// Refuses `plugins`' entries, given in `layer`, which is no Operator
/// policy, that set what only an Operator policy decides: whether a Plugin
/// loads, the digest it is pinned to, or the permissions approved for it
/// (ADR 0033, issue 900). Resolve checks it, not the reader: a file of
/// such a layer reads, and the layer refuses the field once resolved, as
/// it refuses any other key it has no authority over.
///
/// # Errors
///
/// [`SettingsError::NotApplicable`] naming the first such field.
pub(super) fn check_plugin_entries(
    value: &Value,
    layer: SettingsLayer,
) -> Result<(), SettingsError> {
    let Some(entries) = value.as_object() else {
        return Ok(());
    };
    for (plugin, entry) in entries {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        if let Some(field) = PluginEntry::POLICY_FIELDS
            .into_iter()
            .find(|field| entry.contains_key(*field))
        {
            let key = format!("{}.{plugin}.{field}", PLUGINS.name);
            return Err(SettingsError::NotApplicable {
                fix: format!(
                    "set `{key}` in an Operator policy, or run `goodfetch plugin add` as a person to approve the Plugin"
                ),
                key,
                layer,
            });
        }
    }
    Ok(())
}

/// `value`, given for `setting` by a nearer layer or scope, over `below`,
/// the value beneath it: `value` whole, but for `secrets.placeholders`,
/// which binds each placeholder on its own, nearest winning (ADR 0092),
/// so a placeholder `value` leaves out keeps `below`'s binding, and for
/// `plugins`, whose entry for each Plugin wins on its own the same way and
/// keeps the Operator policy's decision on it: the `allow`, `digest` and
/// `approved` of `below`'s entry that the nearer one leaves out.
pub(crate) fn over(setting: &Setting, below: &Value, value: &Value) -> Value {
    match (below, value) {
        (Value::Array(below), Value::Array(nearer)) if setting.name == HOOKS.name => {
            let mut combined = below.clone();
            combined.extend(nearer.iter().cloned());
            Value::Array(combined)
        }
        (Value::Object(below), Value::Object(nearer)) if by_entry(setting) => {
            let mut bound = below.clone();
            for (name, entry) in nearer {
                let mut entry = entry.clone();
                if setting.name == PLUGINS.name
                    && let (Some(kept), Some(fields)) = (
                        below.get(name).and_then(Value::as_object),
                        entry.as_object_mut(),
                    )
                {
                    for field in PluginEntry::POLICY_FIELDS {
                        if let (false, Some(decided)) =
                            (fields.contains_key(field), kept.get(field))
                        {
                            fields.insert(field.to_owned(), decided.clone());
                        }
                    }
                }
                bound.insert(name.clone(), entry);
            }
            Value::Object(bound)
        }
        _ => value.clone(),
    }
}

/// Whether a nearer layer's object for `setting` sets each of its entries
/// on its own, over the entries beneath it: `secrets.placeholders`,
/// `code_sources`, and `plugins` ([`over`]).
pub(crate) fn by_entry(setting: &Setting) -> bool {
    setting.name == SECRETS_PLACEHOLDERS.name
        || setting.name == CODE_SOURCES.name
        || setting.name == PLUGINS.name
}

/// The catalog's setting named `name`, for a name read from a layer's
/// values or a request; code that knows its key names the constant.
pub fn setting(name: &str) -> Option<&'static Setting> {
    keys::find(name).map(|found| found.setting)
}

/// The smallest Product that honours the setting named `name`.
pub(super) fn setting_product(name: &str) -> Product {
    keys::find(name).map_or(Product::Collie, |found| found.product)
}
