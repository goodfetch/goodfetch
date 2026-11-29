//! Lent page CDP command table check and documentation generator (ADR 0089;
//! ticket #750).
//!
//! Reads the pinned Chromium CDP protocol (`crates/goodfetch-cdp/protocol.json`)
//! and the Lent page's command classification data table
//! (`crates/goodfetch-page/src/lending/command_table.json`), proves that:
//! 1. Every CDP method of the pinned revision is classed in the table (none is
//!    unclassed).
//! 2. Every CDP method that takes a `browserContextId` parameter is classed as
//!    `rescope_context`, `handle_targets`, `no_op`, or `refuse`.
//! 3. Every method and domain named in the table exists in the pinned protocol.
//!
//! Then generates `docs/lent-page-commands.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use super::cdp::PROTOCOL;

pub(super) const TABLE: &str = "crates/goodfetch-page/src/lending/command_table.json";
const DOC: &str = "docs/lent-page-commands.md";

#[derive(Deserialize)]
struct Protocol {
    domains: Vec<Domain>,
}

#[derive(Deserialize)]
struct Domain {
    #[serde(rename = "domain")]
    name: String,
    #[serde(default)]
    commands: Vec<Method>,
}

#[derive(Deserialize)]
struct Method {
    name: String,
    #[serde(default)]
    parameters: Vec<Parameter>,
}

#[derive(Deserialize)]
struct Parameter {
    name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RuleClass {
    PassTarget,
    PassBrowser,
    RescopeContext,
    EndAttach,
    NoOp,
    HandleTargets,
    Refuse,
    SharedHostRestricted,
}

impl RuleClass {
    fn label(self) -> &'static str {
        match self {
            Self::PassTarget => "Passed (visible targets)",
            Self::PassBrowser => "Passed (browser level)",
            Self::RescopeContext => "Rescoped to Session context",
            Self::HandleTargets => "Handled against visible target tree",
            Self::EndAttach => "Ends the attach (never closes the browser)",
            Self::NoOp => "Answered without effect",
            Self::SharedHostRestricted => "Passed locally; refused on shared hosts",
            Self::Refuse => "Refused (`cdp_command_refused`)",
        }
    }
}

#[derive(Deserialize)]
struct RuleEntry {
    class: RuleClass,
    #[serde(default)]
    note: String,
}

#[derive(Deserialize)]
struct CommandTable {
    domains: BTreeMap<String, RuleEntry>,
    methods: BTreeMap<String, RuleEntry>,
}

/// Validates every CDP method in `protocol.json` against `command_table.json`
/// and generates `docs/lent-page-commands.md`.
pub(super) fn generate(root: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let protocol_path = root.join(PROTOCOL);
    let table_path = root.join(TABLE);
    if !protocol_path.exists() || !table_path.exists() {
        return Ok(BTreeMap::new());
    }

    let protocol_text = std::fs::read_to_string(&protocol_path)
        .with_context(|| format!("reading {}", protocol_path.display()))?;
    let protocol: Protocol =
        serde_json::from_str(&protocol_text).with_context(|| format!("parsing {PROTOCOL}"))?;

    let table_text = std::fs::read_to_string(&table_path)
        .with_context(|| format!("reading {}", table_path.display()))?;
    let table: CommandTable =
        serde_json::from_str(&table_text).with_context(|| format!("parsing {TABLE}"))?;

    let mut all_domains = BTreeSet::new();
    let mut all_methods = BTreeSet::new();
    let mut unclassed = Vec::new();
    let mut unrescoped_context = Vec::new();
    let mut total_methods = 0usize;

    for domain in &protocol.domains {
        all_domains.insert(domain.name.clone());
        for command in &domain.commands {
            total_methods += 1;
            let full = format!("{}.{}", domain.name, command.name);
            all_methods.insert(full.clone());

            let entry = table
                .methods
                .get(&full)
                .or_else(|| table.domains.get(&domain.name));
            let Some(entry) = entry else {
                unclassed.push(full);
                continue;
            };

            let has_context_param = command
                .parameters
                .iter()
                .any(|p| p.name == "browserContextId");
            if has_context_param
                && !matches!(
                    entry.class,
                    RuleClass::RescopeContext
                        | RuleClass::HandleTargets
                        | RuleClass::NoOp
                        | RuleClass::Refuse
                )
            {
                unrescoped_context.push(format!("{full} ({:?})", entry.class));
            }
        }
    }

    if !unclassed.is_empty() {
        bail!(
            "{TABLE} leaves {} CDP method(s) unclassed: {}",
            unclassed.len(),
            unclassed.join(", ")
        );
    }
    if !unrescoped_context.is_empty() {
        bail!(
            "{TABLE} does not rescope/refuse CDP method(s) taking browserContextId: {}",
            unrescoped_context.join(", ")
        );
    }

    let unknown_domains: Vec<&str> = table
        .domains
        .keys()
        .filter(|d| !all_domains.contains(d.as_str()))
        .map(String::as_str)
        .collect();
    if !unknown_domains.is_empty() {
        bail!(
            "{TABLE} names unknown CDP domain(s): {}",
            unknown_domains.join(", ")
        );
    }

    let unknown_methods: Vec<&str> = table
        .methods
        .keys()
        .filter(|m| !all_methods.contains(m.as_str()))
        .map(String::as_str)
        .collect();
    if !unknown_methods.is_empty() {
        bail!(
            "{TABLE} names unknown CDP method(s): {}",
            unknown_methods.join(", ")
        );
    }

    let doc = render_doc(&protocol, &table, total_methods);
    let mut files = BTreeMap::new();
    files.insert(DOC.to_owned(), doc.into_bytes());
    Ok(files)
}

fn render_doc(protocol: &Protocol, table: &CommandTable, total_methods: usize) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "<!-- Generated by `xtask codegen` from `{TABLE}` and `{PROTOCOL}` (ADR 0089). Do not edit by hand. -->\n"
    );
    let _ = writeln!(out, "# Lent page CDP command table\n");
    let _ = writeln!(
        out,
        "Every CDP command of the pinned Chromium revision ({} domains, {total_methods} methods) is classed below (ADR 0089). Any unlisted browser-level command fails closed with `cdp_command_refused`.\n",
        protocol.domains.len()
    );

    let _ = writeln!(out, "## Method rules\n");
    let _ = writeln!(out, "| Method | Class | Note |");
    let _ = writeln!(out, "| --- | --- | --- |");
    for (method, entry) in &table.methods {
        let _ = writeln!(
            out,
            "| `{method}` | {} | {} |",
            entry.class.label(),
            entry.note
        );
    }

    let _ = writeln!(out, "\n## Domain defaults\n");
    let _ = writeln!(out, "| Domain | Default class | Note |");
    let _ = writeln!(out, "| --- | --- | --- |");
    for (domain, entry) in &table.domains {
        let _ = writeln!(
            out,
            "| `{domain}` | {} | {} |",
            entry.class.label(),
            entry.note
        );
    }
    out
}
