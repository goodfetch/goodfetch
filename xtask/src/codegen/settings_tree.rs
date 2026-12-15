//! The settings tree each SDK's settings types nest by (ADR 0083): the
//! catalog's settings a scope sets, by their wire segments, and the scope a
//! member's `settings` option opens. Each language's generator spells the
//! tree its own way (ADR 0099).

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, bail, ensure};
use goodfetch_protocol::catalog::SettingScope;
use serde_json::Value;

use super::handles::{Form, Member};
use super::layer::Setting;

/// The `LinkPattern` and `KeptResponseUrl` shapes also accept the SDK language's
/// regular expressions (ADRs 0081 and 0120).
pub(super) fn is_link_pattern_schema(schema: &Value) -> bool {
    let link = (goodfetch_protocol::foxhound::frontier::LINK_PATTERN_SHAPE.schema)();
    let kept = (goodfetch_protocol::foxhound::fetch::KEPT_RESPONSE_URL_SHAPE.schema)();
    let same_any_of =
        |other: &Value| schema.get("anyOf").is_some() && schema.get("anyOf") == other.get("anyOf");
    same_any_of(&link) || same_any_of(&kept)
}

/// The optional parameter that takes a scope's own settings (ADR 0083).
pub(super) const SETTINGS: &str = "settings";

/// A segment of the settings tree: a setting, or an area of more segments.
pub(super) enum Node<'a> {
    Setting(&'a Setting),
    Area(BTreeMap<String, Node<'a>>),
}

/// The settings tree of those `settings` that `scope` sets, by wire
/// segment; with no scope, of every setting some scope sets.
pub(super) fn tree(
    settings: &[Setting],
    scope: Option<SettingScope>,
) -> Result<BTreeMap<String, Node<'_>>> {
    tree_where(settings, |setting| match scope {
        Some(scope) => setting.scopes.iter().any(|named| named == scope.as_str()),
        None => !setting.scopes.is_empty(),
    })
}

/// The settings tree of every one of `settings`, those no scope sets
/// included: what spells a key a program passes in code although only a
/// file sets it, so that the engine names that file (ADR 0083).
pub(super) fn every(settings: &[Setting]) -> Result<BTreeMap<String, Node<'_>>> {
    tree_where(settings, |_| true)
}

/// The settings tree of those `settings` that `applies` keeps.
fn tree_where(
    settings: &[Setting],
    applies: impl Fn(&Setting) -> bool,
) -> Result<BTreeMap<String, Node<'_>>> {
    let mut root = BTreeMap::new();
    for setting in settings {
        if !applies(setting) {
            continue;
        }
        let segments: Vec<&str> = setting.name.split('.').collect();
        let (last, areas) = segments
            .split_last()
            .with_context(|| format!("the setting `{}` has no segment", setting.name))?;
        let mut level = &mut root;
        for area in areas {
            let node = level
                .entry((*area).to_owned())
                .or_insert_with(|| Node::Area(BTreeMap::new()));
            level = match node {
                Node::Area(children) => children,
                Node::Setting(other) => bail!(
                    "the setting `{}` is inside the setting `{}`",
                    setting.name,
                    other.name
                ),
            };
        }
        ensure!(
            level
                .insert((*last).to_owned(), Node::Setting(setting))
                .is_none(),
            "the setting `{}` holds other settings",
            setting.name
        );
    }
    Ok(root)
}

/// A scope's settings type: the scope, its type's name, the prefix of its
/// areas' classes and its docstring's summary.
pub(super) struct ScopeType {
    pub(super) scope: SettingScope,
    pub(super) name: &'static str,
    pub(super) areas: &'static str,
    pub(super) ts_doc: Option<&'static str>,
    pub(super) doc: &'static str,
}

/// The scopes a Collie program's code opens with its own `settings`,
/// outermost first, which Collie's client package types.
pub(super) const COLLIE_SCOPES: [ScopeType; 4] = [
    ScopeType {
        scope: SettingScope::Connection,
        name: "Settings",
        areas: "Connection",
        ts_doc: Some(
            "The settings `connect()` takes, which every Run it starts inherits (ADR 0083).",
        ),
        doc: "The settings of a Connection, which every Run it starts inherits (ADR 0083).",
    },
    ScopeType {
        scope: SettingScope::Run,
        name: "RunSettings",
        areas: "Run",
        ts_doc: None,
        doc: "The settings starting a Run takes, which its Sessions and pages inherit (ADR 0083).",
    },
    ScopeType {
        scope: SettingScope::Session,
        name: "SessionSettings",
        areas: "Session",
        ts_doc: None,
        doc: "The settings opening a Session takes, over its Run's, which its pages inherit (ADR 0083).",
    },
    ScopeType {
        scope: SettingScope::Page,
        name: "PageSettings",
        areas: "Page",
        ts_doc: None,
        doc: "The settings opening a page takes, over its Session's and its Run's (ADR 0083).",
    },
];

/// The scopes a Foxhound program's code opens with its own `settings`,
/// outermost first, which Foxhound's package types: its Connection's and
/// its crawl's Run's, Collie's and Foxhound's keys, and each Label's (ADR
/// 0093).
pub(super) const FOXHOUND_SCOPES: [ScopeType; 3] = [
    ScopeType {
        scope: SettingScope::Connection,
        name: "FoxhoundSettings",
        areas: "Connection",
        ts_doc: Some(
            "The settings `Foxhound.connect()` takes, Collie's and Foxhound's, which every Run it starts inherits (ADR 0083).",
        ),
        doc: "The settings of a Foxhound Connection, Collie's and Foxhound's, which every Run it starts inherits (ADR 0083).",
    },
    ScopeType {
        scope: SettingScope::Run,
        name: "CrawlSettings",
        areas: "Run",
        ts_doc: None,
        doc: "The settings starting a crawl takes, Collie's and Foxhound's, which its Labels and requests inherit (ADRs 0083 and 0093).",
    },
    ScopeType {
        scope: SettingScope::Label,
        name: "LabelSettings",
        areas: "Label",
        ts_doc: None,
        doc: "The settings a crawl's Label takes, over its Run's, which its requests inherit (ADR 0093); a Label is refused every other key.",
    },
];

/// The type name of the settings `opened`'s option takes.
pub(super) fn scope_type(opened: &str) -> Result<&'static str> {
    COLLIE_SCOPES
        .iter()
        .find(|scope| scope.scope.as_str() == opened)
        .map(|scope| scope.name)
        .with_context(|| format!("`{opened}` opens no scope that takes settings"))
}

/// The settings type of the scope `member` opens, when it takes `settings`;
/// an error when the scope it opens takes none.
pub(super) fn scope_settings(member: &Member<'_>) -> Result<Option<&'static str>> {
    opened_scope(member).map(scope_type).transpose()
}

/// The scope `member` opens, when it takes `settings`.
pub(super) fn opened_scope<'m>(member: &'m Member<'_>) -> Option<&'m str> {
    match &member.form {
        Form::Opens(opened)
            if member
                .parameters
                .optional
                .iter()
                .any(|name| name == SETTINGS) =>
        {
            Some(opened.as_str())
        }
        _ => None,
    }
}
