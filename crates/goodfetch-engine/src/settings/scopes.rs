//! What a scope's own `settings` take, and inherit from the scope opened
//! above it (ADR 0083): only the keys `setting_scopes` gives the scope, a
//! key another scope's code sets refused with `setting_not_applicable`
//! naming those scopes, over the Connection's own settings key by key, so
//! what a Run leaves out it inherits, its `null` clears and its value sets.
//! The Connection's own `settings` also take a Client's transport bounds
//! only from a Client that applies them (issue 2518).

use goodfetch_protocol::catalog::{Product, Setting, SettingScope};
use goodfetch_protocol::connection::{
    CONNECTION_MAX_LISTENER_QUEUE, CONNECTION_MAX_PENDING_CALLS, CONNECTION_MAX_QUEUED_WRITE_BYTES,
    Surface, applies_client_bound,
};
use goodfetch_protocol::setting_scopes;
use goodfetch_protocol::settings::SettingsLayer;
use serde_json::{Map, Value};

use super::error::SettingsError;
use super::values::{Values, over};
use super::{setting, setting_product};

/// The settings a Client applies to its own transport, of
/// `Authority::ConnectionAlone`, which the engine takes only from a Client
/// that applies them.
const CLIENT_BOUNDS: [&Setting; 3] = [
    &CONNECTION_MAX_PENDING_CALLS,
    &CONNECTION_MAX_QUEUED_WRITE_BYTES,
    &CONNECTION_MAX_LISTENER_QUEUE,
];

/// Refuses `own`, a scope's own `settings` as `engine` reads them, when
/// one sets a key that a program's code sets only at other scopes, as
/// `timeout.run`, which only the Connection takes. A key no program's code
/// sets at any scope, as `proxy.providers`, is left to
/// [`Settings::open`](super::Settings::open), which refuses it naming the
/// layer and the file that set it.
///
/// # Errors
///
/// `setting_not_applicable` for the first such key, its `fix` naming the
/// scopes that take it; as [`Values::read`] for values it cannot read.
pub fn check_scope(
    own: &Map<String, Value>,
    scope: SettingScope,
    engine: Product,
) -> Result<(), SettingsError> {
    let own = Values::read(SettingsLayer::Run, own, engine)?;
    for key in own.keys() {
        let Some(setting) = setting(key) else {
            continue;
        };
        let scopes = setting_scopes::of(setting);
        if scopes.is_empty() || scopes.contains(&scope) {
            continue;
        }
        return Err(SettingsError::NotApplicable {
            key: key.to_owned(),
            layer: SettingsLayer::Run,
            fix: set_in(scopes),
        });
    }
    Ok(())
}

/// Refuses `own`, a `hello`'s settings from `surface` as `engine` reads
/// them, when one sets a bound the Client of `surface` does not apply to
/// its transport, where the value could not take effect (issue 2518).
///
/// # Errors
///
/// `setting_not_applicable` for the first such key; as [`Values::read`]
/// for values it cannot read.
pub fn check_client_bounds(
    own: &Map<String, Value>,
    surface: Surface,
    engine: Product,
) -> Result<(), SettingsError> {
    let unapplied: Vec<&Setting> = CLIENT_BOUNDS
        .into_iter()
        .filter(|bound| !applies_client_bound(surface, bound))
        .collect();
    if unapplied.is_empty() {
        return Ok(());
    }
    let own = Values::read(SettingsLayer::Run, own, engine)?;
    let not_applied_by_the_client = own
        .keys()
        .find(|key| unapplied.iter().any(|bound| bound.name == *key));
    match not_applied_by_the_client {
        Some(key) => Err(SettingsError::NotApplicable {
            key: key.to_owned(),
            layer: SettingsLayer::Run,
            fix: format!(
                "remove `{key}`: this Client does not read it from `settings`; it takes it, where it has it, as an option of its own `connect`"
            ),
        }),
        None => Ok(()),
    }
}

/// The fix naming `scopes`, the ones whose own `settings` take a key.
fn set_in(scopes: &[SettingScope]) -> String {
    let names: Vec<&str> = scopes.iter().map(|scope| opener(*scope)).collect();
    format!(
        "set it in the `settings` of {}, which every scope opened beneath inherits",
        names.join(" or ")
    )
}

/// What opens `scope` in a program.
fn opener(scope: SettingScope) -> &'static str {
    match scope {
        SettingScope::Connection => "`connect()`",
        SettingScope::Run => "a Run's start",
        SettingScope::Label => "a crawl's Label",
        SettingScope::Session => "a Session's opening",
        SettingScope::Page => "a page's opening",
    }
}

/// The run layer of a Run started on a Connection: the Connection's own
/// settings `connection`, beneath the Run's own `own`, key by key, each
/// key written whole as one dotted key, so a value that is a table
/// replaces the Connection's whole, but for `secrets.placeholders`, whose
/// bindings the Run's take over the Connection's placeholder by
/// placeholder (ADR 0092). `own` as given when the Connection set none.
///
/// # Errors
///
/// As [`Values::read`], for either.
pub fn beneath_connection(
    connection: &Map<String, Value>,
    own: &Map<String, Value>,
    engine: Product,
) -> Result<Map<String, Value>, SettingsError> {
    if connection.is_empty() {
        return Ok(own.clone());
    }
    let connection = Values::read(SettingsLayer::Run, connection, engine)?;
    let own = Values::read(SettingsLayer::Run, own, engine)?;
    Ok(overlay_values(connection, own))
}

/// Overlays `own` on top of `connection` key by key, merging map settings such
/// as `secrets.placeholders` via [`over`].
fn overlay_values(connection: Values, own: Values) -> Map<String, Value> {
    let mut layer: Map<String, Value> = connection
        .into_applied()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    for (key, value) in own.into_applied() {
        let value = match (layer.get(key), setting(key)) {
            (Some(below), Some(setting)) => over(setting, below, &value),
            _ => value,
        };
        layer.insert(key.to_owned(), value);
    }
    layer
}

/// Settings inherited from a Connection that do not apply to a Run's Product
/// (e.g., `sinks` inherited onto a Collie Run), kept so `config.explain` lists
/// them as unapplied / inactive (ADR 0103).
pub type InheritedUnapplied = Vec<(&'static str, Value, Product)>;

/// Connection settings and call-own settings kept separate so trusted
/// Connection settings resolve beneath per-call restrictions (ADR 0092).
pub type SplitSettings = (Map<String, Value>, Map<String, Value>);

/// Connection settings, call-own settings, and Connection-only unapplied keys
/// for a Run of a given Product (ADRs 0092 and 0103).
pub(crate) type SplitRunSettings = (Map<String, Value>, Map<String, Value>, InheritedUnapplied);

/// Keeps the Connection's own settings separate from the Run's own `own` so
/// the resolver can apply trusted Connection settings beneath per-call model
/// restrictions (ADR 0092), while collecting Connection-only keys that
/// `run_product` does not honour (such as `sinks` inherited from a Foxhound
/// Connection into a Collie Run) into [`InheritedUnapplied`] (ADR 0103).
///
/// # Errors
///
/// As [`Values::read`], for either.
pub(crate) fn split_connection_for_run(
    connection: &Map<String, Value>,
    own: &Map<String, Value>,
    engine: Product,
    run_product: Product,
) -> Result<SplitRunSettings, SettingsError> {
    if connection.is_empty() {
        return Ok((Map::new(), own.clone(), Vec::new()));
    }
    let connection = Values::read(SettingsLayer::Run, connection, engine)?;
    let own_values = Values::read(SettingsLayer::Run, own, engine)?;
    let mut kept_connection = Map::new();
    let mut inherited_unapplied = Vec::new();
    for (key, value) in connection.into_applied() {
        let product = setting_product(key);
        if !run_product.contains(product) && own_values.get(key).is_none() {
            inherited_unapplied.push((key, value, product));
        } else {
            kept_connection.insert(key.to_owned(), value);
        }
    }
    Ok((kept_connection, own.clone(), inherited_unapplied))
}

/// Preliminary run-layer settings for staging a remote Checkpoint before its
/// recorded Recipe is read: validates all Collie-honoured keys in `connection`
/// and `own` (so unknown keys and malformed Collie values fail immediately),
/// keeps `connection` and `own` separate so trusted Connection settings survive
/// per-call model restrictions (ADR 0092), and retains only download-relevant
/// keys (`checkpoint.object_storage.*`, `egress.*`, `secrets.*`, `timeout.*`)
/// for the preliminary [`Opening`](super::Opening) so unrelated authority,
/// lock, or Foxhound `others_part` checks are left to the full post-staging
/// resolution (preserving ADR 0096 error parity between local and remote
/// resume).
///
/// # Errors
///
/// `setting_unknown` or `setting_invalid` for any Collie-honoured key in
/// `connection` or `own`.
pub(crate) fn split_connection_for_staging(
    connection: &Map<String, Value>,
    own: &Map<String, Value>,
) -> Result<SplitSettings, SettingsError> {
    let connection = Values::read_for_product(SettingsLayer::Run, connection, Product::Collie)?;
    let own = Values::read_for_product(SettingsLayer::Run, own, Product::Collie)?;
    let kept_connection = connection
        .into_applied()
        .filter(|(key, _)| is_staging_download_key(key))
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    let kept_own = own
        .into_applied()
        .filter(|(key, _)| is_staging_download_key(key))
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    Ok((kept_connection, kept_own))
}

/// Whether `key` affects downloading a remote object-storage Checkpoint before
/// its recorded Recipe is known.
fn is_staging_download_key(key: &str) -> bool {
    key.starts_with("checkpoint.object_storage.")
        || key.starts_with("egress.")
        || key.starts_with("secrets.")
        || key.starts_with("timeout.")
}
