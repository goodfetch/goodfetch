//! Area ownership resolution for generated Features (ADR 0072, OD-08).
//!
//! Resolution uses two tiers so `features/areas.toml` carries only genuine
//! non-derivable overrides rather than repeating every protocol entry:
//!
//! 1. **Explicit overrides (`features/areas.toml`)**: any matching `[[area]]`
//!    entries take precedence over derived defaults. Two matching explicit
//!    entries still return both areas so `xtask features check` fails with
//!    `two-areas`.
//! 2. **Structural derivation**: when no explicit entry matches, ownership is
//!    derived from Feature kind, CLI command group, dotted domain namespace,
//!    and the `crates/goodfetch-protocol/src/` module that defines each
//!    catalog `Operation`, `ErrorCodeDefinition`, `Event`, or `Setting`.
//!    Unknown kinds, modules, namespaces, or command groups yield no owner so
//!    `xtask features check` still fails closed with `no-area`.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context as _, Result};
use syn::visit::{self, Visit};

use super::files::{AreasFile, Kind};
use crate::rust_source::cfg_test_exactly;

/// Where `goodfetch-protocol` defines its catalog entries.
const PROTOCOL_SRC: &str = "crates/goodfetch-protocol/src";

/// Catch-all settings files whose `Setting` entries span multiple areas and
/// therefore fall back to dotted-namespace derivation.
const CATCH_ALL_SETTINGS_MODULES: [&str; 2] = ["settings", "foxhound/settings"];

/// Pure dotted namespaces shared consistently across `operation:`, `event:`,
/// and `setting:` Features.
const PURE_NAMESPACE_AREAS: [(&str, u32); 82] = [
    ("accounts", 12),
    ("action", 5),
    ("admission", 3),
    ("audit", 4),
    ("browser", 5),
    ("browser_cache", 3),
    ("cache", 6),
    ("catalog_run", 11),
    ("cdp_endpoint", 5),
    ("cdp_session", 5),
    ("certs", 4),
    ("challenge", 7),
    ("checkpoint", 3),
    ("clean_up", 5),
    ("code_sources", 5),
    ("config", 3),
    ("consent", 5),
    ("content", 6),
    ("crawl_request", 6),
    ("daemon", 3),
    ("datasets", 4),
    ("delivery", 6),
    ("dialog", 5),
    ("download", 6),
    ("effect", 3),
    ("egress", 4),
    ("engine", 3),
    ("escalation", 8),
    ("events", 3),
    ("export", 6),
    ("extraction", 6),
    ("filter_lists", 5),
    ("frontier", 6),
    ("governor", 3),
    ("group", 3),
    ("hooks", 7),
    ("http_listener", 11),
    ("identified", 8),
    ("identity", 5),
    ("key_value_store", 6),
    ("locator", 5),
    ("log", 3),
    ("mcp", 11),
    ("needs_you", 12),
    ("notification", 11),
    ("notifications", 11),
    ("ops", 3),
    ("otlp", 3),
    ("paid_fetch", 5),
    ("plugin", 7),
    ("plugins", 7),
    ("politeness", 3),
    ("provenance", 6),
    ("proxy", 5),
    ("recipe", 11),
    ("record", 12),
    ("recording", 6),
    ("resolver", 3),
    ("response", 5),
    ("revisit", 3),
    ("route", 5),
    ("run_state", 3),
    ("saved_identity", 5),
    ("schedule", 10),
    ("search", 7),
    ("secret_providers", 4),
    ("secrets", 4),
    ("security", 4),
    ("signing_key", 8),
    ("sink", 6),
    ("sinks", 6),
    ("stealth", 8),
    ("storage", 3),
    ("timeout", 3),
    ("tls", 4),
    ("trace", 3),
    ("usage", 3),
    ("version", 3),
    ("wall", 5),
    ("warc", 6),
    ("web_socket", 5),
    ("webhook", 6),
];

/// Fallback areas for cross-cutting dotted namespaces whose entries are
/// macro-generated or live in catch-all settings files.
const MIXED_NAMESPACE_FALLBACKS: [(&str, u32); 9] = [
    ("crawl", 3),
    ("dataset", 12),
    ("fetch", 5),
    ("live_view", 12),
    ("network", 4),
    ("page", 5),
    ("run", 3),
    ("session", 5),
    ("site_preferences", 6),
];

/// Specific protocol submodules whose owning area differs from their parent
/// module folder.
const PROTOCOL_SUBMODULE_AREAS: [(&str, u32); 8] = [
    ("connection/bounds", 11),
    ("page/access_mode", 8),
    ("page/ai_work", 11),
    ("page/read", 6),
    ("page/selectors", 6),
    ("page/signing_key", 8),
    ("plugin/secret", 4),
    ("secrets/code_sources", 5),
];

/// Owning ADR 0037 area for each top-level module of
/// `crates/goodfetch-protocol/src/` (`foxhound/<child>` under `foxhound/`).
const PROTOCOL_MODULE_AREAS: [(&str, u32); 54] = [
    ("browser_cache", 3),
    ("checkpoint", 3),
    ("connection", 3),
    ("daemon", 3),
    ("dns", 3),
    ("effect", 3),
    ("egress", 4),
    ("events", 11),
    ("executables", 3),
    ("foxhound/continuous", 3),
    ("foxhound/crawl", 3),
    ("foxhound/dataset", 6),
    ("foxhound/dataset_view", 12),
    ("foxhound/erase", 4),
    ("foxhound/export", 6),
    ("foxhound/fetch", 5),
    ("foxhound/frontier", 6),
    ("foxhound/hook", 7),
    ("foxhound/outcomes", 3),
    ("foxhound/rejections", 6),
    ("foxhound/report", 3),
    ("foxhound/run_handler", 11),
    ("foxhound/run_hook", 11),
    ("foxhound/search", 12),
    ("foxhound/session_pool", 6),
    ("foxhound/settings", 6),
    ("foxhound/sink", 6),
    ("foxhound/sql_tab", 12),
    ("governor", 3),
    ("group", 3),
    ("hook", 7),
    ("hostile_input", 4),
    ("key_value_store", 6),
    ("live_view", 12),
    ("log", 3),
    ("model", 9),
    ("notifications", 11),
    ("page", 5),
    ("plugin", 7),
    ("recipe", 11),
    ("response_cache", 6),
    ("response_limits", 4),
    ("run", 3),
    ("run_trace", 3),
    ("schedule", 10),
    ("schema_validator", 11),
    ("secrets", 4),
    ("security", 4),
    ("settings", 3),
    ("site_preferences", 6),
    ("skills", 11),
    ("tls", 4),
    ("usage", 3),
    ("versions", 3),
];

/// Owning ADR 0037 area for each top-level CLI command group (`command:<top>`
/// or `command:<top>.*`).
const COMMAND_GROUP_AREAS: [(&str, u32); 39] = [
    ("attached-engine", 3),
    ("audit", 4),
    ("auth", 11),
    ("browser", 3),
    ("browser-host", 5),
    ("cache", 6),
    ("catalog-run", 11),
    ("certs", 4),
    ("config", 3),
    ("crawl", 11),
    ("crawl-request", 5),
    ("daemon", 3),
    ("dataset", 11),
    ("doctor", 11),
    ("engine", 11),
    ("events", 11),
    ("group", 3),
    ("identity", 5),
    ("init", 11),
    ("key-value-store", 11),
    ("locator", 11),
    ("mcp", 11),
    ("needs-you", 12),
    ("notification", 11),
    ("page", 11),
    ("plugin", 7),
    ("recipe", 11),
    ("record", 11),
    ("response", 11),
    ("run", 11),
    ("runs", 3),
    ("sample", 11),
    ("schedule", 10),
    ("session", 11),
    ("signing-key", 8),
    ("sink", 6),
    ("skill", 11),
    ("upgrade-files", 3),
    ("usage", 3),
];

/// Resolves the owning area(s) of generated Features from explicit
/// `features/areas.toml` overrides plus structural derivation.
pub(super) struct AreaResolver<'a> {
    explicit: &'a AreasFile,
    protocol_modules: BTreeMap<(Kind, String), String>,
}

impl<'a> AreaResolver<'a> {
    /// Loads the protocol-module definition index under `root` alongside the
    /// explicit overrides in `explicit`.
    pub(super) fn load(root: &Path, explicit: &'a AreasFile) -> Result<Self> {
        let protocol_modules = index_protocol_modules(&root.join(PROTOCOL_SRC))?;
        Ok(Self {
            explicit,
            protocol_modules,
        })
    }

    /// The owning areas for the generated Feature `(kind, name)`.
    ///
    /// Explicit entries in `features/areas.toml` take precedence over derived
    /// defaults; multiple matching explicit entries are all returned so
    /// overlapping overrides still fail with `two-areas`.
    pub(super) fn owners(&self, kind: Kind, name: &str) -> Vec<u32> {
        let explicit = self.explicit.owners(kind, name);
        if !explicit.is_empty() {
            return explicit;
        }
        self.derive(kind, name).into_iter().collect()
    }

    fn derive(&self, kind: Kind, name: &str) -> Option<u32> {
        match kind {
            Kind::Adapter | Kind::Exit | Kind::Integration | Kind::McpProfile | Kind::Skill => {
                Some(11)
            }
            Kind::BlockCause => Some(8),
            Kind::PluginKind => Some(7),
            Kind::Sink => Some(6),
            Kind::Command => lookup(&COMMAND_GROUP_AREAS, name.split('.').next().unwrap_or(name)),
            Kind::Format => derive_format(name),
            Kind::Operation | Kind::Event | Kind::Setting => {
                let namespace = name.split('.').next().unwrap_or(name);
                if namespace == "sample" {
                    return None;
                }
                if let Some(area) = lookup(&PURE_NAMESPACE_AREAS, namespace) {
                    return Some(area);
                }
                if let Some(module) = self.protocol_modules.get(&(kind, name.to_owned())) {
                    let skip_catch_all = kind == Kind::Setting
                        && CATCH_ALL_SETTINGS_MODULES.contains(&module.as_str());
                    if !skip_catch_all && let Some(area) = protocol_module_area(module) {
                        return Some(area);
                    }
                }
                lookup(&MIXED_NAMESPACE_FALLBACKS, namespace)
            }
            Kind::Error => self
                .protocol_modules
                .get(&(Kind::Error, name.to_owned()))
                .and_then(|module| protocol_module_area(module)),
            Kind::Row | Kind::Story => None,
        }
    }
}

fn lookup(table: &[(&str, u32)], key: &str) -> Option<u32> {
    table
        .binary_search_by_key(&key, |&(entry, _)| entry)
        .ok()
        .map(|index| table[index].1)
}

fn protocol_module_area(module: &str) -> Option<u32> {
    if let Some(area) = lookup(&PROTOCOL_SUBMODULE_AREAS, module) {
        return Some(area);
    }
    let key = top_module_key(module);
    lookup(&PROTOCOL_MODULE_AREAS, key)
}

fn top_module_key(module: &str) -> &str {
    if let Some(rest) = module.strip_prefix("foxhound/") {
        match rest.find('/') {
            Some(slash) => &module[.."foxhound/".len() + slash],
            None => module,
        }
    } else {
        module.split('/').next().unwrap_or(module)
    }
}

fn derive_format(name: &str) -> Option<u32> {
    let slug = name.replace('-', "_");
    if let Some(area) = lookup(&PURE_NAMESPACE_AREAS, &slug) {
        return Some(area);
    }
    if let Some(area) = lookup(&PROTOCOL_MODULE_AREAS, &slug) {
        return Some(area);
    }
    if let Some((_, area)) = PURE_NAMESPACE_AREAS
        .iter()
        .filter(|&&(namespace, _)| {
            slug.strip_prefix(namespace)
                .is_some_and(|rest| rest.starts_with('_'))
        })
        .max_by_key(|&&(namespace, _)| namespace.len())
    {
        return Some(*area);
    }
    if slug.starts_with("run_") {
        return Some(3);
    }
    None
}

/// Scans `crates/goodfetch-protocol/src/` (when present) and records the
/// relative module path (without `.rs`) defining each catalog entry.
fn index_protocol_modules(protocol_src: &Path) -> Result<BTreeMap<(Kind, String), String>> {
    let mut index = BTreeMap::new();
    if !protocol_src.is_dir() {
        return Ok(index);
    }
    walk_protocol_dir(protocol_src, protocol_src, &mut index)?;
    Ok(index)
}

fn walk_protocol_dir(
    root: &Path,
    folder: &Path,
    index: &mut BTreeMap<(Kind, String), String>,
) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(folder)
        .with_context(|| format!("reading {}", folder.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("reading {}", folder.display()))?;
    entries.sort_by_key(std::fs::DirEntry::file_name);

    for entry in entries {
        let path = entry.path();
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat {}", path.display()))?;
        if file_type.is_dir() {
            if name != "tests" {
                walk_protocol_dir(root, &path, index)?;
            }
            continue;
        }
        if !file_type.is_file() || !name.ends_with(".rs") || name == "tests.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        if !might_define_catalog_entry(&text) {
            continue;
        }
        let parsed =
            syn::parse_file(&text).with_context(|| format!("parsing {}", path.display()))?;
        let module = relative_module(root, &path);
        let mut collector = EntryCollector {
            module: &module,
            index,
        };
        collector.visit_file(&parsed);
    }
    Ok(())
}

fn might_define_catalog_entry(text: &str) -> bool {
    text.contains("ErrorCodeDefinition")
        || text.contains("Operation")
        || text.contains("Event")
        || text.contains("Setting")
}

fn relative_module(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let normalized = relative.to_string_lossy().replace('\\', "/");
    normalized
        .strip_suffix(".rs")
        .unwrap_or(&normalized)
        .to_owned()
}

struct EntryCollector<'a> {
    module: &'a str,
    index: &'a mut BTreeMap<(Kind, String), String>,
}

impl<'ast> Visit<'ast> for EntryCollector<'_> {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !cfg_test_exactly(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !cfg_test_exactly(&item.attrs) {
            visit::visit_item_fn(self, item);
        }
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        if !cfg_test_exactly(&item.attrs) {
            visit::visit_item_const(self, item);
        }
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        if !cfg_test_exactly(&item.attrs) {
            visit::visit_item_static(self, item);
        }
    }

    fn visit_expr_struct(&mut self, expr: &'ast syn::ExprStruct) {
        if let Some(kind) =
            expr.path
                .segments
                .last()
                .and_then(|segment| match segment.ident.to_string().as_str() {
                    "Operation" => Some(Kind::Operation),
                    "ErrorCodeDefinition" => Some(Kind::Error),
                    "Event" => Some(Kind::Event),
                    "Setting" => Some(Kind::Setting),
                    _ => None,
                })
            && let Some(name) = literal_name_field(expr)
        {
            self.index
                .entry((kind, name))
                .or_insert_with(|| self.module.to_owned());
        }
        visit::visit_expr_struct(self, expr);
    }
}

fn literal_name_field(expr: &syn::ExprStruct) -> Option<String> {
    expr.fields.iter().find_map(|field| {
        let syn::Member::Named(ident) = &field.member else {
            return None;
        };
        if ident != "name" {
            return None;
        }
        let syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(value),
            ..
        }) = &field.expr
        else {
            return None;
        };
        Some(value.value())
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::files::Area;
    use super::*;

    #[rstest]
    #[case::pure_namespace("PURE_NAMESPACE_AREAS", PURE_NAMESPACE_AREAS.as_slice())]
    #[case::mixed_fallback("MIXED_NAMESPACE_FALLBACKS", MIXED_NAMESPACE_FALLBACKS.as_slice())]
    #[case::protocol_submodule("PROTOCOL_SUBMODULE_AREAS", PROTOCOL_SUBMODULE_AREAS.as_slice())]
    #[case::protocol_module("PROTOCOL_MODULE_AREAS", PROTOCOL_MODULE_AREAS.as_slice())]
    #[case::command_group("COMMAND_GROUP_AREAS", COMMAND_GROUP_AREAS.as_slice())]
    fn lookup_tables_are_sorted_for_binary_search(
        #[case] name: &str,
        #[case] table: &[(&str, u32)],
    ) {
        for pair in table.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "{name} is not strictly sorted at `{}` >= `{}`",
                pair[0].0,
                pair[1].0
            );
        }
    }

    #[test]
    fn resolver_derives_kind_namespace_command_and_protocol_module_areas() {
        let root = tempfile::tempdir().unwrap();
        let protocol_src = root.path().join(PROTOCOL_SRC);
        std::fs::create_dir_all(protocol_src.join("tests")).unwrap();
        std::fs::write(
            protocol_src.join("schedule.rs"),
            r#"
const PAUSED: ErrorCodeDefinition = ErrorCodeDefinition { name: "schedule_paused" };

#[cfg(test)]
mod tests {
    const IGNORED: ErrorCodeDefinition = ErrorCodeDefinition { name: "schedule_test_only" };
}
"#,
        )
        .unwrap();
        std::fs::write(
            protocol_src.join("tests/ignored.rs"),
            r#"const IGNORED: ErrorCodeDefinition = ErrorCodeDefinition { name: "schedule_dir_test_only" };"#,
        )
        .unwrap();

        let explicit = AreasFile::default();
        let resolver = AreaResolver::load(root.path(), &explicit).unwrap();

        assert_eq!(resolver.owners(Kind::Sink, "jsonl"), vec![6]);
        assert_eq!(resolver.owners(Kind::PluginKind, "browser"), vec![7]);
        assert_eq!(
            resolver.owners(Kind::Operation, "schedule.create"),
            vec![10]
        );
        assert_eq!(resolver.owners(Kind::Command, "schedule.list"), vec![10]);
        assert_eq!(resolver.owners(Kind::Error, "schedule_paused"), vec![10]);
        assert_eq!(
            resolver.owners(Kind::Error, "schedule_test_only"),
            Vec::<u32>::new()
        );
        assert_eq!(
            resolver.owners(Kind::Error, "schedule_dir_test_only"),
            Vec::<u32>::new()
        );
        assert_eq!(
            resolver.owners(Kind::Operation, "mystery.ping"),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn explicit_override_replaces_derived_area_and_overlap_still_reports_both() {
        let root = tempfile::tempdir().unwrap();
        let single_override = AreasFile {
            area: vec![Area {
                number: 12,
                kind: Kind::Sink,
                prefix: "jsonl".to_owned(),
            }],
        };
        let resolver = AreaResolver::load(root.path(), &single_override).unwrap();
        assert_eq!(resolver.owners(Kind::Sink, "jsonl"), vec![12]);
        assert_eq!(resolver.owners(Kind::Sink, "parquet"), vec![6]);

        let overlapping = AreasFile {
            area: vec![
                Area {
                    number: 12,
                    kind: Kind::Sink,
                    prefix: "jsonl".to_owned(),
                },
                Area {
                    number: 11,
                    kind: Kind::Sink,
                    prefix: "json".to_owned(),
                },
            ],
        };
        let overlapping_resolver = AreaResolver::load(root.path(), &overlapping).unwrap();
        assert_eq!(
            overlapping_resolver.owners(Kind::Sink, "jsonl"),
            vec![12, 11]
        );
    }
}
