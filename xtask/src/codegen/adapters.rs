//! Shared TypeScript and Python adapter helpers generated into
//! `adapters/shared/generated` and independently published `LangChain` and
//! `LlamaIndex` adapter packages.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result, ensure};
use goodfetch_protocol::catalog::{Authority, Reach};
use goodfetch_protocol::entries::MODULES;
use goodfetch_protocol::mcp_projection::KEPT_OFF_OPERATIONS;
use goodfetch_protocol::plugin::settings::PLUGINS;

/// The helper that bounds a finite Dataset read in Foxhound's Python adapters.
pub(super) const DATASET_PAGE: &str = "adapters/foxhound/shared/_dataset_page.py";

/// Both adapters that read finite Datasets ship the helper: they are published
/// apart and neither depends on the other.
const DATASET_PAGE_FOLDERS: [&str; 2] = [
    "adapters/foxhound/langchain/src/goodfetch_foxhound_langchain/generated",
    "adapters/foxhound/llamaindex/src/goodfetch_foxhound_llamaindex/generated",
];

/// Shared `LangChain` `BaseTool` machinery for both Products' Python adapters.
pub(super) const LANGCHAIN_TOOLS: &str = "adapters/shared/_langchain_tools.py";

/// Shared generated folder consumed by TypeScript adapters and the shared
/// Python `_langchain_tools.py` source module.
const SHARED_GENERATED_FOLDER: &str = "adapters/shared/generated";

/// Both `LangChain` Python adapters ship the shared helper independently.
const LANGCHAIN_TOOLS_FOLDERS: [&str; 2] = [
    "adapters/collie/langchain/src/goodfetch_collie_langchain/generated",
    "adapters/foxhound/langchain/src/goodfetch_foxhound_langchain/generated",
];

const SHARED_GUARD_IMPORT: &str = "from .generated._model_guard import (";
const GENERATED_GUARD_IMPORT: &str = "from ._model_guard import (";

/// Operation prefixes that require a person or model-caller approval on
/// unregistered custom Connections (ADR 0092).
const PRIVILEGED_OP_PREFIXES: &[&str] = &[
    "certs.",
    "effect.",
    "identity.",
    "live_view.",
    "needs_you.",
    "notification.",
    "notifications.",
    "plugin.",
];

/// Operations outside `Reach::PersonOnly` / `KEPT_OFF_OPERATIONS` that require
/// interactive approval when `acting_for_model` is true (saved identity mutations).
const EXTRA_PRIVILEGED_OPS: &[&str] = &[
    "identity.delete",
    "identity.export",
    "identity.import",
    "session.save_identity",
];

/// Authoritative unregistered-connection fail-closed guard tables derived
/// directly from `goodfetch-protocol` (ADR 0092).
struct ModelGuardTables {
    privileged_ops: BTreeSet<&'static str>,
    privileged_op_prefixes: &'static [&'static str],
    restricted_setting_keys: BTreeSet<&'static str>,
    restricted_namespaces: BTreeSet<String>,
}

fn model_guard_tables() -> ModelGuardTables {
    let mut privileged_ops: BTreeSet<&'static str> = BTreeSet::new();
    for entries in MODULES {
        for operation in entries.operations {
            if operation.reach == Reach::PersonOnly {
                privileged_ops.insert(operation.name);
            }
        }
    }
    privileged_ops.extend(KEPT_OFF_OPERATIONS.iter().copied());
    privileged_ops.extend(EXTRA_PRIVILEGED_OPS.iter().copied());

    let mut all_settings: BTreeSet<&'static str> = BTreeSet::new();
    let mut restricted_setting_keys: BTreeSet<&'static str> = BTreeSet::new();
    for entries in MODULES {
        for setting in entries.settings {
            all_settings.insert(setting.name);
            if !matches!(setting.authority, Authority::Every) {
                restricted_setting_keys.insert(setting.name);
            }
        }
    }
    // `plugins` carries `Authority::Every` in catalog metadata, yet
    // `resolve::authority` checks `check_plugin_entries` on non-OperatorPolicy
    // layers so custom connections must refuse it fail-closed.
    restricted_setting_keys.insert(PLUGINS.name);

    // Every dotted namespace whose catalog settings are ALL restricted (so
    // non-object payloads like `{ proxy: null }` fail closed while mixed
    // namespaces like `browser` still permit `browser.headless`).
    let mut prefix_has_restricted: BTreeSet<String> = BTreeSet::new();
    let mut prefix_has_unrestricted: BTreeSet<String> = BTreeSet::new();
    for name in &all_settings {
        let restricted = restricted_setting_keys.contains(name);
        let mut cursor = *name;
        while let Some((prefix, _)) = cursor.rsplit_once('.') {
            if restricted {
                prefix_has_restricted.insert(prefix.to_owned());
            } else {
                prefix_has_unrestricted.insert(prefix.to_owned());
            }
            cursor = prefix;
        }
    }
    let restricted_namespaces = prefix_has_restricted
        .into_iter()
        .filter(|prefix| {
            !prefix_has_unrestricted.contains(prefix)
                && !restricted_setting_keys.contains(prefix.as_str())
        })
        .collect();

    ModelGuardTables {
        privileged_ops,
        privileged_op_prefixes: PRIVILEGED_OP_PREFIXES,
        restricted_setting_keys,
        restricted_namespaces,
    }
}

fn render_ts_model_guard(tables: &ModelGuardTables) -> Vec<u8> {
    let mut out = String::from(
        "// Generated by `xtask codegen` from `goodfetch-protocol`; never edit by hand.\n\
         // Authoritative fail-closed unregistered-connection model guard tables (ADR 0092).\n\n",
    );
    out.push_str("export const UNREGISTERED_PRIVILEGED_OP_PREFIXES: readonly string[] = [\n");
    for prefix in tables.privileged_op_prefixes {
        let _ = writeln!(out, "  \"{prefix}\",");
    }
    out.push_str("] as const;\n\n");

    out.push_str("export const UNREGISTERED_PRIVILEGED_OPS: ReadonlySet<string> = new Set([\n");
    for op in &tables.privileged_ops {
        let _ = writeln!(out, "  \"{op}\",");
    }
    out.push_str("]);\n\n");

    out.push_str(
        "export const UNREGISTERED_RESTRICTED_SETTING_KEYS: ReadonlySet<string> = new Set([\n",
    );
    for key in &tables.restricted_setting_keys {
        let _ = writeln!(out, "  \"{key}\",");
    }
    out.push_str("]);\n\n");

    out.push_str(
        "export const UNREGISTERED_RESTRICTED_NAMESPACES: ReadonlySet<string> = new Set([\n",
    );
    for namespace in &tables.restricted_namespaces {
        let _ = writeln!(out, "  \"{namespace}\",");
    }
    out.push_str("]);\n");
    out.into_bytes()
}

fn render_py_model_guard(tables: &ModelGuardTables) -> Vec<u8> {
    let mut out = String::from(
        "# Generated by `xtask codegen` from `goodfetch-protocol`; never edit by hand.\n\
         \"\"\"Authoritative fail-closed unregistered-connection model guard tables (ADR 0092).\"\"\"\n\n\
         from __future__ import annotations\n\n",
    );
    out.push_str("UNREGISTERED_PRIVILEGED_OP_PREFIXES: tuple[str, ...] = (\n");
    for prefix in tables.privileged_op_prefixes {
        let _ = writeln!(out, "    \"{prefix}\",");
    }
    out.push_str(")\n\n");

    out.push_str("UNREGISTERED_PRIVILEGED_OPS: frozenset[str] = frozenset(\n    {\n");
    for op in &tables.privileged_ops {
        let _ = writeln!(out, "        \"{op}\",");
    }
    out.push_str("    }\n)\n\n");

    out.push_str("UNREGISTERED_RESTRICTED_SETTING_KEYS: frozenset[str] = frozenset(\n    {\n");
    for key in &tables.restricted_setting_keys {
        let _ = writeln!(out, "        \"{key}\",");
    }
    out.push_str("    }\n)\n\n");

    out.push_str("UNREGISTERED_RESTRICTED_NAMESPACES: frozenset[str] = frozenset(\n    {\n");
    for namespace in &tables.restricted_namespaces {
        let _ = writeln!(out, "        \"{namespace}\",");
    }
    out.push_str("    }\n)\n");
    out.into_bytes()
}

/// Every adapter generated folder owned by `xtask codegen`.
pub(super) fn folders() -> impl Iterator<Item = &'static str> {
    std::iter::once(SHARED_GENERATED_FOLDER)
        .chain(DATASET_PAGE_FOLDERS)
        .chain(LANGCHAIN_TOOLS_FOLDERS)
}

/// A workspace without the adapters can omit the helpers. Otherwise skipping
/// them would remove the copies that the adapters import.
pub(super) fn add_dataset_pages(root: &Path, files: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
    let adapter_exists = |folder: &str| root.join(folder).parent().is_some_and(Path::exists);
    let dataset_source = match std::fs::read_to_string(root.join(DATASET_PAGE)) {
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && !DATASET_PAGE_FOLDERS.into_iter().any(adapter_exists) =>
        {
            None
        }
        result => Some(result.with_context(|| format!("{DATASET_PAGE} is missing or unreadable"))?),
    };
    if let Some(source) = dataset_source {
        let text = format!(
            "# Generated by `xtask codegen` from `{DATASET_PAGE}`; never edit by hand.\n{source}"
        )
        .into_bytes();
        for folder in DATASET_PAGE_FOLDERS {
            files.insert(format!("{folder}/_dataset_page.py"), text.clone());
        }
    }

    let tables = model_guard_tables();
    let py_guard = render_py_model_guard(&tables);
    if root.join("adapters/shared").exists() {
        files.insert(
            format!("{SHARED_GENERATED_FOLDER}/model-guard.ts"),
            render_ts_model_guard(&tables),
        );
        files.insert(
            format!("{SHARED_GENERATED_FOLDER}/__init__.py"),
            b"# Generated by `xtask codegen`; never edit by hand.\n".to_vec(),
        );
        files.insert(
            format!("{SHARED_GENERATED_FOLDER}/_model_guard.py"),
            py_guard.clone(),
        );
    }

    let langchain_adapter_exists = |folder: &str| {
        let dir = root.join(folder);
        dir.join("_langchain_tools.py").exists()
            || dir
                .parent()
                .is_some_and(|parent| parent.join("tools.py").exists())
    };
    let tools_source = match std::fs::read_to_string(root.join(LANGCHAIN_TOOLS)) {
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && !LANGCHAIN_TOOLS_FOLDERS
                    .into_iter()
                    .any(langchain_adapter_exists) =>
        {
            return Ok(());
        }
        result => result.with_context(|| format!("{LANGCHAIN_TOOLS} is missing or unreadable"))?,
    };
    ensure!(
        tools_source.contains(SHARED_GUARD_IMPORT),
        "{LANGCHAIN_TOOLS} must import model-guard tables via `{SHARED_GUARD_IMPORT}`"
    );
    let rewritten_source = tools_source.replacen(SHARED_GUARD_IMPORT, GENERATED_GUARD_IMPORT, 1);
    let tools_text = format!(
        "# Generated by `xtask codegen` from `{LANGCHAIN_TOOLS}`; never edit by hand.\n{rewritten_source}"
    )
    .into_bytes();
    for folder in LANGCHAIN_TOOLS_FOLDERS {
        files.insert(format!("{folder}/_model_guard.py"), py_guard.clone());
        files.insert(format!("{folder}/_langchain_tools.py"), tools_text.clone());
    }
    Ok(())
}
