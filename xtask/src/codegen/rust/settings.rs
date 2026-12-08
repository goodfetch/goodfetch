//! The settings keys of Collie's Rust client crate (ADR 0083), generated
//! into `src/generated/settings.rs`, which the crate's hand-written
//! `settings` module includes: one `Setting<T>` constant a key some scope's
//! own `settings` set, in modules that mirror its dotted name
//! (`timeout::NAVIGATION` for `timeout.navigation`), with the scopes that
//! set it, which the crate checks at run time, since its one `Settings`
//! type serves every scope. Foxhound's crate gets those of its own keys,
//! a crawl's and a Label's among them, the same way, in modules that
//! re-export Collie's of the same path.
//!
//! `T` comes from the key's value schema: `Duration` for a duration, `u64`
//! for a whole number, `bool`, `String`, an enum of its own for a choice of
//! words (`fetch::Tier`, an array's items `…Item`, a map's values
//! `…Entry`, and a name Rust's prelude takes `…Choice`, as
//! `run_state::batch::SyncChoice`), the protocol's own type for a shape it
//! defines once (`session.page_check`'s `PageCheck`, `content.extractor`'s
//! `ExtractorName`), `Vec` and `BTreeMap`
//! of those, and `Option` for a nullable value. A key that can be cleared
//! takes an `Option`, whose `None` sends null. A schema none of these spell
//! fails the generation, naming its key, so no key takes untyped JSON.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result, bail, ensure};
use goodfetch_protocol::catalog::{ValueKind, ValueShape};
use goodfetch_protocol::egress::LOCAL_ADDRESSES_SHAPE;
use goodfetch_protocol::foxhound::continuous::{
    LASTMOD_TRUST_MIN_PRECISION_SHAPE, REVISIT_DOMAIN_SHARE_SHAPE, REVISIT_ORDER_SHAPE,
    REVISIT_POLICY_SHAPE,
};
use goodfetch_protocol::foxhound::dataset::DATASET_SETTINGS_SHAPE;
use goodfetch_protocol::foxhound::fetch::{KEPT_RESPONSE_URL_SHAPE, SAMPLE_REFRESH_SHAPE};
use goodfetch_protocol::foxhound::frontier::{LINK_PATTERN_SHAPE, PATH_BUDGET_SHAPE};
use goodfetch_protocol::foxhound::sink::SINK_SHAPE;
use goodfetch_protocol::model::DECLARED_MODEL_PROVIDER_SHAPE;
use goodfetch_protocol::page::EXTRACTOR_NAME_SHAPE;
use goodfetch_protocol::page::browser_host::BROWSER_HOST_SHAPE;
use goodfetch_protocol::page::emulation::{
    DEVICE_SCALE_FACTOR_SHAPE, GEOLOCATION_SHAPE, NETWORK_THROTTLE_SHAPE, VIEWPORT_SHAPE,
};
use goodfetch_protocol::plugin::hook::HOOK_ENTRY_SHAPE;
use goodfetch_protocol::plugin::settings::PLUGIN_ENTRY_SHAPE;
use goodfetch_protocol::run::durability::BATCH_THRESHOLD_SHAPE;
use goodfetch_protocol::schedule::{SCHEDULE_CATCH_UP_SHAPE, SCHEDULE_PAUSE_TIMEOUT_SHAPE};
use goodfetch_protocol::secrets::code_sources::CODE_SOURCE_SHAPE;
use goodfetch_protocol::secrets::placeholders::BOUND_PLACEHOLDER_SHAPE;
use goodfetch_protocol::settings::http_credentials::HTTP_CREDENTIALS_SHAPE;
use goodfetch_protocol::settings::page_check::PAGE_CHECK_SHAPE;
use goodfetch_protocol::settings::recovery::SESSION_RECOVERY_REFRESH_SHAPE;
use goodfetch_protocol::settings::session_source::SESSION_SOURCE_SHAPE;
use goodfetch_protocol::tls::CLIENT_CERTIFICATE_SHAPE;
use serde_json::Value;

use super::super::cdp::rustfmt;
use super::super::handles::Member;
use super::super::layer::{Layer, Setting};
use super::super::naming::{rust_snake, rust_type};
use super::super::settings_tree::{Node, SETTINGS, opened_scope, tree};
use super::{HEADER, Setter, comment};

/// The protocol's type of each shape a key of the crate takes (ADR 0028's
/// `ValueKind::Shape`), by the shape: rustc checks the path when the crate
/// builds, and the shape's own `check` reads that type. A new shape a key
/// takes fails the generation until it is listed here.
const SHAPES: [(&ValueShape, &str); 30] = [
    (
        &LINK_PATTERN_SHAPE,
        "::goodfetch_protocol::foxhound::frontier::LinkPattern",
    ),
    (
        &KEPT_RESPONSE_URL_SHAPE,
        "::goodfetch_protocol::foxhound::fetch::KeptResponseUrl",
    ),
    (
        &BROWSER_HOST_SHAPE,
        "::goodfetch_protocol::page::browser_host::BrowserHostSetting",
    ),
    (
        &EXTRACTOR_NAME_SHAPE,
        "::goodfetch_protocol::page::ExtractorName",
    ),
    (
        &VIEWPORT_SHAPE,
        "::goodfetch_protocol::page::emulation::Viewport",
    ),
    (
        &DEVICE_SCALE_FACTOR_SHAPE,
        "::goodfetch_protocol::page::emulation::DeviceScaleFactor",
    ),
    (
        &GEOLOCATION_SHAPE,
        "::goodfetch_protocol::page::emulation::Geolocation",
    ),
    (
        &NETWORK_THROTTLE_SHAPE,
        "::goodfetch_protocol::page::emulation::NetworkThrottle",
    ),
    (
        &LOCAL_ADDRESSES_SHAPE,
        "::goodfetch_protocol::egress::LocalAddresses",
    ),
    (
        &PATH_BUDGET_SHAPE,
        "::goodfetch_protocol::foxhound::frontier::PathBudget",
    ),
    (
        &SAMPLE_REFRESH_SHAPE,
        "::goodfetch_protocol::foxhound::fetch::SampleRefresh",
    ),
    (
        &REVISIT_POLICY_SHAPE,
        "::goodfetch_protocol::foxhound::continuous::RevisitPolicy",
    ),
    (
        &REVISIT_ORDER_SHAPE,
        "::goodfetch_protocol::foxhound::continuous::RevisitOrder",
    ),
    (
        &REVISIT_DOMAIN_SHARE_SHAPE,
        "::goodfetch_protocol::foxhound::continuous::RevisitDomainShare",
    ),
    (
        &LASTMOD_TRUST_MIN_PRECISION_SHAPE,
        "::goodfetch_protocol::foxhound::continuous::LastmodTrustMinPrecision",
    ),
    (
        &BATCH_THRESHOLD_SHAPE,
        "::goodfetch_protocol::run::durability::BatchThreshold",
    ),
    (
        &PAGE_CHECK_SHAPE,
        "::goodfetch_protocol::settings::page_check::PageCheck",
    ),
    (
        &SESSION_RECOVERY_REFRESH_SHAPE,
        "::goodfetch_protocol::settings::recovery::SessionRecoveryRefresh",
    ),
    (
        &SESSION_SOURCE_SHAPE,
        "::goodfetch_protocol::settings::session_source::SessionSource",
    ),
    (
        &SINK_SHAPE,
        "::goodfetch_protocol::foxhound::sink::SinkSettings",
    ),
    (
        &DATASET_SETTINGS_SHAPE,
        "::goodfetch_protocol::foxhound::dataset::DatasetSettings",
    ),
    (
        &CLIENT_CERTIFICATE_SHAPE,
        "::goodfetch_protocol::tls::ClientCertificateConfiguration",
    ),
    (
        &BOUND_PLACEHOLDER_SHAPE,
        "::goodfetch_protocol::secrets::placeholders::BoundPlaceholder",
    ),
    (
        &CODE_SOURCE_SHAPE,
        "::goodfetch_protocol::secrets::code_sources::CodeSource",
    ),
    (
        &HTTP_CREDENTIALS_SHAPE,
        "Vec<::goodfetch_protocol::settings::http_credentials::HttpCredential>",
    ),
    (
        &PLUGIN_ENTRY_SHAPE,
        "::goodfetch_protocol::plugin::settings::PluginEntry",
    ),
    (
        &HOOK_ENTRY_SHAPE,
        "::goodfetch_protocol::plugin::hook::HookEntry",
    ),
    (
        &SCHEDULE_CATCH_UP_SHAPE,
        "::goodfetch_protocol::schedule::ScheduleCatchUp",
    ),
    (
        &SCHEDULE_PAUSE_TIMEOUT_SHAPE,
        "::goodfetch_protocol::schedule::SchedulePauseTimeout",
    ),
    (
        &DECLARED_MODEL_PROVIDER_SHAPE,
        "::goodfetch_protocol::model::DeclaredModelProvider",
    ),
];

/// The names an enum of a choice does not take, which `…Choice` names
/// instead: the types and traits of Rust's prelude, which a public type of
/// the same name would make rustc spell in full in every message that
/// names them (`std::marker::Sync`), and the `settings` module's own.
const TAKEN: [&str; 31] = [
    "AsMut",
    "AsRef",
    "Box",
    "Clone",
    "Copy",
    "Default",
    "Drop",
    "Eq",
    "Extend",
    "Fn",
    "FnMut",
    "FnOnce",
    "From",
    "FromIterator",
    "Into",
    "IntoIterator",
    "IntoSettingValue",
    "Iterator",
    "Option",
    "Ord",
    "PartialEq",
    "PartialOrd",
    "Result",
    "Send",
    "Setting",
    "SettingValue",
    "Settings",
    "Sized",
    "String",
    "Sync",
    "Vec",
];

/// The setter of `member`'s parameter `name` when it is the `settings` of
/// a scope the member opens: it takes the crate's typed `Settings` and
/// fails the call, before it is sent, on a key the scope does not set (ADR
/// 0083). `None` for any other parameter.
pub(super) fn setter(
    member: &Member<'_>,
    name: &str,
    doc: &str,
    owner: &str,
) -> Result<Option<Setter>> {
    let Some(scope) = opened_scope(member).filter(|_| name == SETTINGS) else {
        return Ok(None);
    };
    // rustc checks the variant against the protocol crate's `SettingScope`.
    let variant = rust_type(scope)
        .with_context(|| format!("{owner}: it opens `{scope}`, which names no Rust variant"))?;
    Ok(Some(Setter {
        doc: comment(&format!(
            "{doc}\n\nA key of [`crate::settings`] this scope does not set fails the call before it is sent."
        )),
        declared: "crate::settings::Settings".to_owned(),
        set: SETTINGS.to_owned(),
        scope: Some(variant),
    }))
}

/// The module's constants and enums, `xtask codegen`'s header first: the
/// text the crate's `settings` module includes. The protocol's types of
/// [`SHAPES`] already give their JSON through its `SettingJson`.
pub(super) fn module(header: &str, settings: &[Setting]) -> Result<String> {
    let root = tree(settings, None)?;
    let mut text = format!("{header}\n");
    level(&mut text, &root, &Area::default(), None)?;
    Ok(text)
}

/// The folder of Foxhound's crate's generated settings keys.
pub(in super::super) const FOXHOUND_FOLDER: &str =
    "crates/foxhound/goodfetch-foxhound/src/generated";

/// Foxhound's crate's manifest: without it, the workspace has no Foxhound
/// crate to generate into.
pub(in super::super) const FOXHOUND_MANIFEST: &str =
    "crates/foxhound/goodfetch-foxhound/Cargo.toml";

/// The keys of Foxhound's own settings, `settings.rs` under
/// [`FOXHOUND_FOLDER`], beside the Collie ones of `collie`'s layer that
/// Foxhound's crate re-exports, or nothing when the workspace has no
/// Foxhound crate.
pub(in super::super) fn generate_foxhound(
    root: &Path,
    collie: &Layer,
    foxhound: &Layer,
) -> Result<BTreeMap<String, Vec<u8>>> {
    if !root.join(FOXHOUND_MANIFEST).is_file() {
        return Ok(BTreeMap::new());
    }
    let text = foxhound_module(HEADER, &foxhound.settings, &collie.settings)?;
    Ok(BTreeMap::from([(
        format!("{FOXHOUND_FOLDER}/settings.rs"),
        rustfmt(&text).context("formatting Foxhound's Rust settings' keys")?,
    )]))
}

/// The keys of Foxhound's catalog that Collie's lacks, the text Foxhound's
/// crate's `settings` module includes beside its re-export of Collie's
/// (ADR 0084): each area module Collie's crate has too re-exports that
/// one's items first, so `fetch::TIER` and `timeout::NAVIGATION` are both
/// reached from the one module. A key both catalogs list is Collie's
/// constant, and fails the generation unless both list it alike.
pub(super) fn foxhound_module(
    header: &str,
    settings: &[Setting],
    collie: &[Setting],
) -> Result<String> {
    let theirs: BTreeMap<&str, &Setting> = collie
        .iter()
        .map(|setting| (setting.name.as_str(), setting))
        .collect();
    let mut own = Vec::new();
    for setting in settings {
        match theirs.get(setting.name.as_str()) {
            Some(collies) => ensure!(
                collies.scopes == setting.scopes
                    && collies.value == setting.value
                    && collies.clearable == setting.clearable,
                "`{}` is a key of both Collie's and Foxhound's catalogs, with other scopes or values in each",
                setting.name
            ),
            None => own.push(setting.clone()),
        }
    }
    let collie_root = tree(collie, None)?;
    let root = tree(&own, None)?;
    let mut text = format!("{header}\n");
    level(&mut text, &root, &Area::default(), Some(&collie_root))?;
    Ok(text)
}

/// Where a level of the tree is: its dotted key prefix and its Rust module
/// path under `settings`, both empty at the root.
#[derive(Default)]
struct Area {
    dotted: String,
    module: String,
}

/// The items of one level of the tree at `area`: its settings' constants
/// and enums, then a module for each of its areas. `collie` is the same
/// level of Collie's tree, for Foxhound's module, whose area modules
/// re-export the Collie ones of their path.
fn level(
    text: &mut String,
    level: &BTreeMap<String, Node<'_>>,
    area: &Area,
    collie: Option<&BTreeMap<String, Node<'_>>>,
) -> Result<()> {
    let mut enums = Enums {
        names: BTreeSet::new(),
        text: String::new(),
    };
    for (segment, node) in level {
        if let Node::Setting(setting) = node {
            constant(text, &mut enums, segment, setting)
                .with_context(|| format!("the setting `{}`", setting.name))?;
        }
    }
    text.push_str(&enums.text);
    for (segment, node) in level {
        if let Node::Area(children) = node {
            let joined = |prefix: &str, separator: &str, last: &str| {
                if prefix.is_empty() {
                    last.to_owned()
                } else {
                    format!("{prefix}{separator}{last}")
                }
            };
            let dotted = joined(&area.dotted, ".", segment);
            let ident = rust_snake(segment)
                .filter(|ident| ident == segment || ident.strip_prefix("r#") == Some(segment))
                .with_context(|| format!("`{dotted}` has a segment Rust cannot name a module"))?;
            let inner = Area {
                module: joined(&area.module, "::", &ident),
                dotted,
            };
            let _ = write!(
                text,
                "\n{}pub mod {ident} {{\n",
                comment(&format!("The `{}.*` settings.", inner.dotted))
            );
            let collies = collie.and_then(|collie| match collie.get(segment) {
                Some(Node::Area(collies)) => Some(collies),
                _ => None,
            });
            if collies.is_some() {
                let _ = writeln!(
                    text,
                    "pub use ::goodfetch_collie_client::settings::{}::*;",
                    inner.module
                );
            }
            self::level(text, children, &inner, collies)?;
            text.push_str("}\n");
        }
    }
    Ok(())
}

/// The constant of `setting`, the last segment of its key `segment`, and
/// the enums its type names.
fn constant(text: &mut String, enums: &mut Enums, segment: &str, setting: &Setting) -> Result<()> {
    ensure!(
        segment
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_lowercase())
            && segment
                .chars()
                .all(|character| character.is_ascii_lowercase()
                    || character.is_ascii_digit()
                    || character == '_'),
        "`{segment}` is no segment Rust can name a constant"
    );
    let hint = rust_type(segment).with_context(|| format!("`{segment}` names no Rust type"))?;
    let mut ty = enums
        .value_type(&setting.value, &hint)?
        .with_context(|| format!("its values have no Rust type: {}", setting.value))?;
    if setting.clearable && !ty.starts_with("Option<") {
        ty = format!("Option<{ty}>");
    }
    let scopes: Vec<String> = setting
        .scopes
        .iter()
        .map(|scope| {
            rust_type(scope)
                .map(|variant| format!("::goodfetch_protocol::catalog::SettingScope::{variant}"))
                .with_context(|| format!("`{scope}` is no scope"))
        })
        .collect::<Result<_>>()?;
    let cleared = if setting.clearable {
        " `None` clears it."
    } else {
        ""
    };
    let described = if setting.description.is_empty() {
        format!("`{}`.{cleared}", setting.name)
    } else {
        format!(
            "{}\n\n`{}`.{cleared}",
            setting.description.trim(),
            setting.name
        )
    };
    let scopes = scopes.join(", ");
    let (marker, built) = match &setting.deprecated {
        None => (
            String::new(),
            format!("new({:?}, &[{scopes}])", setting.name),
        ),
        // `since` names the Product's minor, which Clippy wants as semver.
        Some(deprecated) => {
            let message = deprecated.message();
            (
                format!(
                    "///\n/// Deprecated. {message}\n#[deprecated(since = \"{}.0\", note = {message:?})]\n",
                    deprecated.since
                ),
                format!("deprecated({:?}, &[{scopes}], {message:?})", setting.name),
            )
        }
    };
    let _ = write!(
        text,
        "\n{}{marker}pub const {}: crate::settings::Setting<{ty}> = crate::settings::Setting::{built};\n",
        comment(&described),
        segment.to_uppercase(),
    );
    Ok(())
}

/// The enums of one module's choices, by name, and their text.
struct Enums {
    names: BTreeSet<String>,
    text: String,
}

impl Enums {
    /// The Rust type of the values `schema` accepts, `None` for a schema
    /// it has none for; a choice of words is the enum `hint`, which this
    /// module then defines.
    fn value_type(&mut self, schema: &Value, hint: &str) -> Result<Option<String>> {
        if *schema == ValueKind::Duration.schema() {
            return Ok(Some("::std::time::Duration".to_owned()));
        }
        if let Some((_, ty)) = SHAPES.iter().find(|(shape, _)| (shape.schema)() == *schema) {
            return Ok(Some((*ty).to_owned()));
        }
        if let Some(alternatives) = schema
            .get("anyOf")
            .or_else(|| schema.get("oneOf"))
            .and_then(Value::as_array)
        {
            return Ok(match nullable(alternatives) {
                Some(value) => self
                    .value_type(value, hint)?
                    .map(|ty| format!("Option<{ty}>")),
                None => None,
            });
        }
        if let Some(words) = schema.get("enum").and_then(Value::as_array) {
            return self.choice(words, hint);
        }
        let ty = match schema.get("type") {
            Some(Value::String(one)) => one.as_str(),
            Some(Value::Array(several)) => {
                let named: Vec<&str> = several.iter().filter_map(Value::as_str).collect();
                return Ok(match named.as_slice() {
                    [one, "null"] | ["null", one] => {
                        let mut alone = schema.clone();
                        alone["type"] = Value::from(*one);
                        self.value_type(&alone, hint)?
                            .map(|ty| format!("Option<{ty}>"))
                    }
                    _ => None,
                });
            }
            _ => return Ok(None),
        };
        Ok(match ty {
            "boolean" => Some("bool".to_owned()),
            "integer" => Some("u64".to_owned()),
            "string" => Some("String".to_owned()),
            "array" => match schema.get("items") {
                Some(items) => self
                    .value_type(items, &format!("{hint}Item"))?
                    .map(|ty| format!("Vec<{ty}>")),
                None => None,
            },
            "object" => match schema.get("additionalProperties") {
                Some(entry @ Value::Object(_)) if schema.get("properties").is_none() => self
                    .value_type(entry, &format!("{hint}Entry"))?
                    .map(|ty| format!("::std::collections::BTreeMap<String, {ty}>")),
                _ => None,
            },
            _ => None,
        })
    }

    /// The enum `name` of a choice of `words`, each a variant named after
    /// it, which turns into its word on the wire; `None` when a word is no
    /// text.
    fn choice(&mut self, words: &[Value], name: &str) -> Result<Option<String>> {
        let Some(words) = words
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<&str>>>()
        else {
            return Ok(None);
        };
        let name = if TAKEN.contains(&name) {
            format!("{name}Choice")
        } else {
            name.to_owned()
        };
        let name = name.as_str();
        ensure!(
            self.names.insert(name.to_owned()),
            "two choices of one module are both named `{name}`"
        );
        let mut variants = BTreeSet::new();
        let mut body = String::new();
        let mut arms = String::new();
        for word in words {
            let variant = rust_type(&word.replace(['-', '+'], "_"))
                .filter(|variant| {
                    variant
                        .chars()
                        .next()
                        .is_some_and(|first| first.is_ascii_uppercase())
                        && variant
                            .chars()
                            .all(|character| character.is_ascii_alphanumeric())
                })
                .with_context(|| format!("the word `{word}` names no Rust variant"))?;
            if !variants.insert(variant.clone()) {
                bail!("two words of `{name}` are both the variant `{variant}`");
            }
            let _ = writeln!(body, "{}{variant},", comment(&format!("`{word}`.")));
            let _ = writeln!(arms, "Self::{variant} => {word:?},");
        }
        let _ = write!(
            self.text,
            "\n{}#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]\npub enum {name} {{\n{body}}}\n\nimpl ::goodfetch_protocol::catalog::SettingWord for {name} {{\n    fn word(&self) -> &'static str {{\n        match self {{\n{arms}        }}\n    }}\n}}\n",
            comment("A word a setting of this module takes, as the catalog spells it."),
        );
        Ok(Some(name.to_owned()))
    }
}

/// The one alternative of `alternatives` besides null, when there are
/// exactly these two.
fn nullable(alternatives: &[Value]) -> Option<&Value> {
    let null = |schema: &Value| schema.get("type").and_then(Value::as_str) == Some("null");
    match alternatives {
        [value, other] | [other, value] if null(other) && !null(value) => Some(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
