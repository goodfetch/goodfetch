//! The module check (ADR 0126): every crate's `modules.toml` lists each of
//! its top-level modules with the siblings it may import, and the check fails
//! on any other import, on a cycle among the allowed imports, on a name that
//! is no module and on a module the file does not list. An item the crate's
//! root re-exports from a module is that module's: importing it through the
//! root (`crate::Item`) imports the module, and since a glob names nothing
//! the check can read, a root may not re-export a module's items with one.
//! A module's `[submodules.<module>]` table holds its direct submodules to
//! the same rules among themselves, following both the module's and the
//! root's re-exports, and a `[submodules."<module>::<submodule>"]` table a
//! submodule's, however deep. A file past 1,000
//! lines must state why it is still one concern in a `Size:` line of its `//!`
//! header. A `[crates]` table names another crate with the top-level modules
//! that alone may name it (ADR 0146's boundary): any other module's file, or
//! the crate's root, that names it fails. The wall checks only the crate's
//! production `src/` tree (from `src/lib.rs`, `src/main.rs`, and `src/bin/*`) and exempts
//! `benches/`, `tests/`, `examples/`, and `#[cfg(test)]` items so benches and
//! test harnesses can drive a fake peer below production layers without adding
//! test-only seams to production code (#3959). Source is parsed with `syn`, so
//! nothing is built; a module's file is found as `rustc` finds it, through its
//! `#[path]` when it has one, `#[cfg(test)]` code is not checked, generated
//! code is checked for imports (not for the 1,000-line size alarm), and the
//! crate root only for its re-exports and the crates it names.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens as _;
use serde::Deserialize;
use syn::ext::IdentExt as _;

use crate::check::Finding;
use crate::metadata;
use crate::rust_source::{self, Folders, cfg_test_exactly, item_attributes};

const MODULES_FILE: &str = "modules.toml";

/// ADR 0126's size alarm.
const SIZE_ALARM_LINES: usize = 1000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModulesFile {
    #[serde(default)]
    modules: BTreeMap<String, Vec<String>>,
    /// A module's own submodules' rules, by the module's name.
    #[serde(default)]
    submodules: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    /// Each other crate that only some top-level modules may name, by the
    /// name code spells it with, with those modules.
    #[serde(default)]
    crates: BTreeMap<String, Vec<String>>,
}

/// One source file (or inline module body) of a module, parsed.
struct Source {
    path: PathBuf,
    syntax: syn::File,
    /// Where the modules this file declares find their files.
    folders: Folders,
    /// Inline module bodies share their declaring file and are skipped by the
    /// per-file size check.
    inline: bool,
}

pub(crate) fn check(cargo: &OsStr, root: &Path) -> Result<Vec<Finding>> {
    // cargo metadata reports canonical paths; findings name them from the root.
    let root = &root
        .canonicalize()
        .with_context(|| format!("reading {}", root.display()))?;
    let mut findings = Vec::new();
    for package in metadata::packages(cargo, root)? {
        let crate_folder = package
            .manifest_path
            .parent()
            .context("a manifest sits in a folder")?
            .to_path_buf();
        check_crate(root, &package, &crate_folder, &mut findings)?;
    }
    Ok(findings)
}

fn check_crate(
    root: &Path,
    package: &metadata::Package,
    crate_folder: &Path,
    findings: &mut Vec<Finding>,
) -> Result<()> {
    let name = &package.name;
    let modules_path = crate_folder.join(MODULES_FILE);
    if !modules_path.is_file() {
        findings.push(Finding::new(
            "missing-modules-file",
            name,
            format!("the crate has no {MODULES_FILE} (ADR 0126)"),
        ));
        return Ok(());
    }
    let text = std::fs::read_to_string(&modules_path)
        .with_context(|| format!("reading {}", modules_path.display()))?;
    let rules: ModulesFile =
        toml::from_str(&text).with_context(|| format!("parsing {}", modules_path.display()))?;

    let (top_level, roots) = top_level(root, package, crate_folder, findings)?;
    top_level.check_walled_crates(name, &rules.crates, &roots, findings);
    top_level.glob_re_exports(&format!("{name}/"), "the root", findings);
    top_level.check_oversized(root, findings);
    top_level.check_top_level_rules(name, &rules, findings);

    for (module, table) in &rules.submodules {
        let path: Vec<&str> = module.split("::").collect();
        if !top_level.check_nested_submodules(name, &path, table, findings)? {
            findings.push(Finding::new(
                "unknown-module",
                format!("{name}/{module}"),
                format!(
                    "{MODULES_FILE} has a submodule table for a module the crate does not have"
                ),
            ));
        }
    }
    Ok(())
}

/// A binding may come from different paths in the library and binary roots.
/// Keep every segment so a submodule table can find the child under its parent.
type ReExports = BTreeMap<String, BTreeSet<Vec<String>>>;

/// What a parent holds: the modules it declares and the names its `use`
/// items bring to it. The crate's roots, its `lib.rs`'s and its `main.rs`'s
/// together, are its top-level modules' parent; a module is its submodules'.
#[derive(Default)]
struct Level {
    /// Each module the parent declares, with the files that make it up.
    modules: BTreeMap<String, Vec<(Source, usize)>>,
    /// Each name a parent's `use` brings to it and its parent-relative paths.
    re_exports: ReExports,
    /// The first name of each path a parent's `use` takes everything from.
    globs: BTreeSet<String>,
}

impl Level {
    /// Adds the parsed files of a declared module at this level.
    fn record_module(&mut self, name: String, files: Vec<(Source, usize)>) {
        self.modules.entry(name).or_default().extend(files);
    }

    /// Records the names a parent's `use` item brings to it; `::name` is
    /// another crate, whatever the modules are called.
    fn record_use(&mut self, item: &syn::ItemUse, scope: Scope<'_>) {
        if item.leading_colon.is_none() {
            record_re_exports(&item.tree, &mut Vec::new(), scope, self);
        }
    }

    /// Checks every parsed file at this level against ADR 0126's size alarm.
    fn check_oversized(&self, root: &Path, findings: &mut Vec<Finding>) {
        for (source, _) in self.modules.values().flatten() {
            oversized(root, source, findings);
        }
    }

    /// ADR 0146's boundary: a crate `crates` names is named by the top-level
    /// modules it lists alone, never by another module's non-test code nor by a
    /// root's items other than its module declarations. Only production `src/`
    /// roots (`lib.rs`, `main.rs`, `src/bin/*`) and non-test items are scanned;
    /// `benches/`, `tests/`, `examples/`, and `#[cfg(test)]` items are exempt
    /// (#3959).
    fn check_walled_crates(
        &self,
        name: &str,
        crates: &BTreeMap<String, Vec<String>>,
        roots: &[Source],
        findings: &mut Vec<Finding>,
    ) {
        for (walled, allowed) in crates {
            let message = format!(
                "{MODULES_FILE}'s [crates] lets only {} name `{walled}`",
                allowed.join(", ")
            );
            for (module, files) in &self.modules {
                let names = files.iter().any(|(source, _)| {
                    non_test_items(&source.syntax.items).any(|item| names_crate(item, walled))
                });
                if names && !allowed.contains(module) {
                    findings.push(Finding::new(
                        "forbidden-crate",
                        format!("{name}/{module}->{walled}"),
                        message.clone(),
                    ));
                }
            }
            for source in roots {
                let names = non_test_items(&source.syntax.items)
                    .filter(|item| !matches!(item, syn::Item::Mod(_)))
                    .any(|item| names_crate(item, walled));
                if names {
                    let file = source
                        .path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy();
                    findings.push(Finding::new(
                        "forbidden-crate",
                        format!("{name}/{file}->{walled}"),
                        message.clone(),
                    ));
                }
            }
        }
    }

    /// Checks a crate's top-level modules against its `modules.toml` rules.
    fn check_top_level_rules(&self, name: &str, rules: &ModulesFile, findings: &mut Vec<Finding>) {
        for (module, files) in &self.modules {
            let Some(allowed) = rules.modules.get(module) else {
                findings.push(Finding::new(
                    "module-not-listed",
                    format!("{name}/{module}"),
                    format!("the module is missing from {MODULES_FILE}"),
                ));
                continue;
            };
            let mut imported = BTreeSet::new();
            for (source, depth) in files {
                for item in non_test_items(&source.syntax.items) {
                    scan_item(item, *depth, Scope::default(), &mut imported);
                }
            }
            let reached = self.modules_of(imported);
            for sibling in &reached {
                if sibling != module
                    && self.modules.contains_key(sibling)
                    && !allowed.contains(sibling)
                {
                    findings.push(Finding::new(
                        "forbidden-import",
                        format!("{name}/{module}->{sibling}"),
                        format!("{MODULES_FILE} does not allow `{module}` to import `{sibling}`"),
                    ));
                }
            }
            for edge in allowed.iter().collect::<BTreeSet<_>>() {
                if edge != module && self.modules.contains_key(edge) && !reached.contains(edge) {
                    findings.push(Finding::new(
                        "unused-import-edge",
                        format!("{name}/{module}->{edge}"),
                        format!(
                            "{MODULES_FILE} allows `{module}` to import `{edge}`, but `{module}` never imports it"
                        ),
                    ));
                }
            }
        }

        let named: BTreeSet<&String> = rules
            .modules
            .iter()
            .flat_map(|(module, allowed)| std::iter::once(module).chain(allowed))
            .chain(rules.crates.values().flatten())
            .collect();
        for unknown in named
            .into_iter()
            .filter(|name| !self.modules.contains_key(*name))
        {
            findings.push(Finding::new(
                "unknown-module",
                format!("{name}/{unknown}"),
                format!("{MODULES_FILE} names a module the crate does not have"),
            ));
        }

        if has_cycle(&rules.modules) {
            findings.push(Finding::new(
                "import-cycle",
                name,
                format!("the imports {MODULES_FILE} allows form a cycle"),
            ));
        }
    }

    /// Checks a module's direct submodules against its `[submodules.<module>]`
    /// table.
    fn check_submodule_rules(
        &self,
        name: &str,
        scope: Scope<'_>,
        module: &str,
        table: &BTreeMap<String, Vec<String>>,
        findings: &mut Vec<Finding>,
    ) {
        for (child, files) in &self.modules {
            let Some(allowed) = table.get(child) else {
                findings.push(Finding::new(
                    "module-not-listed",
                    format!("{name}/{module}::{child}"),
                    format!("the submodule is missing from {MODULES_FILE}'s [submodules.{module}]"),
                ));
                continue;
            };
            let mut imported = BTreeSet::new();
            for (file, depth) in files {
                for item in non_test_items(&file.syntax.items) {
                    scan_item(item, *depth, scope, &mut imported);
                }
            }
            let reached = self.modules_of(imported);
            for sibling in &reached {
                if sibling != child && !allowed.contains(sibling) {
                    findings.push(Finding::new(
                        "forbidden-import",
                        format!("{name}/{module}::{child}->{sibling}"),
                        format!("{MODULES_FILE}'s [submodules.{module}] does not allow `{child}` to import `{sibling}`"),
                    ));
                }
            }
            for edge in allowed.iter().collect::<BTreeSet<_>>() {
                if edge != child && self.modules.contains_key(edge) && !reached.contains(edge) {
                    findings.push(Finding::new(
                        "unused-import-edge",
                        format!("{name}/{module}::{child}->{edge}"),
                        format!(
                            "{MODULES_FILE}'s [submodules.{module}] allows `{child}` to import `{edge}`, but `{child}` never imports it"
                        ),
                    ));
                }
            }
        }
        let named: BTreeSet<&String> = table
            .iter()
            .flat_map(|(child, allowed)| std::iter::once(child).chain(allowed))
            .collect();
        for unknown in named
            .into_iter()
            .filter(|child| !self.modules.contains_key(*child))
        {
            findings.push(Finding::new(
                "unknown-module",
                format!("{name}/{module}::{unknown}"),
                format!(
                    "{MODULES_FILE}'s [submodules.{module}] names a submodule `{module}` does not have"
                ),
            ));
        }
        if has_cycle(table) {
            findings.push(Finding::new(
                "import-cycle",
                format!("{name}/{module}"),
                format!("the imports {MODULES_FILE}'s [submodules.{module}] allows form a cycle"),
            ));
        }
    }

    /// Finds the module `path` names from the crate's root and checks its
    /// direct submodules against `table`, returning `false` if the crate has
    /// no such module. Each step down keeps its parent's re-exports, so a path
    /// through the root or an ancestor leads to the module it comes from.
    fn check_nested_submodules(
        &self,
        name: &str,
        path: &[&str],
        table: &BTreeMap<String, Vec<String>>,
        findings: &mut Vec<Finding>,
    ) -> Result<bool> {
        let Some((first, rest)) = path.split_first() else {
            return Ok(false);
        };
        let Some((top, _)) = self.modules.get(*first).and_then(|files| files.first()) else {
            return Ok(false);
        };
        let mut ancestors = vec![Ancestor {
            child: (*first).to_owned(),
            re_exports: self.re_exports.clone(),
        }];
        let mut nested: Option<Source> = None;
        for child_name in rest {
            let source = nested.as_ref().unwrap_or(top);
            let mut level = Level::default();
            for item in non_test_items(&source.syntax.items) {
                if let syn::Item::Use(re_export) = item {
                    level.record_use(re_export, Scope(&ancestors));
                }
            }
            let child = non_test_items(&source.syntax.items).find_map(|item| match item {
                syn::Item::Mod(child) if child.ident.unraw() == child_name => Some(child),
                _ => None,
            });
            let Some(child) = child else {
                return Ok(false);
            };
            ancestors.push(Ancestor {
                child: (*child_name).to_owned(),
                re_exports: level.re_exports,
            });
            let files = module_files(child, source, ancestors.len())?;
            let Some((next, _)) = files.into_iter().next() else {
                return Ok(false);
            };
            nested = Some(next);
        }
        let source = nested.as_ref().unwrap_or(top);
        let scope = Scope(&ancestors);
        check_submodules(name, &path.join("::"), scope, source, table, findings)?;
        Ok(true)
    }

    /// A glob names nothing the check can read, so a parent may not take a
    /// module's items with one. `prefix` starts each finding's subject, and
    /// `parent` names the parent in its message.
    fn glob_re_exports(&self, prefix: &str, parent: &str, findings: &mut Vec<Finding>) {
        for module in self.modules_of(self.globs.clone()) {
            findings.push(Finding::new(
                "glob-re-export",
                format!("{prefix}{module}"),
                format!("{parent} re-exports `{module}`'s items with a glob, which hides who imports them: name each item"),
            ));
        }
    }

    /// The modules the names `imported` reach: a name that is a module, and
    /// the module the parent re-exports a name from, through as many `use`
    /// items as the parent chains.
    fn modules_of(&self, imported: BTreeSet<String>) -> BTreeSet<String> {
        let mut reached = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut pending: Vec<String> = imported.into_iter().collect();
        while let Some(named) = pending.pop() {
            if !seen.insert(named.clone()) {
                continue;
            }
            if let Some(paths) = self.re_exports.get(&named) {
                pending.extend(paths.iter().filter_map(|path| path.first()).cloned());
            }
            if self.modules.contains_key(&named) {
                reached.insert(named);
            }
        }
        reached
    }
}

/// The crate's top-level modules, and its roots, parsed.
fn top_level(
    root: &Path,
    package: &metadata::Package,
    crate_folder: &Path,
    findings: &mut Vec<Finding>,
) -> Result<(Level, Vec<Source>)> {
    let mut top_level = Level::default();
    let mut roots = Vec::new();
    for crate_root in crate_roots(package, crate_folder) {
        let source = Source {
            syntax: rust_source::parse(&crate_root)?,
            folders: Folders::root(&crate_root),
            path: crate_root,
            inline: false,
        };
        oversized(root, &source, findings);
        for item in non_test_items(&source.syntax.items) {
            match item {
                syn::Item::Mod(module) => {
                    let files = module_files(module, &source, 1)?;
                    top_level.record_module(module.ident.unraw().to_string(), files);
                }
                syn::Item::Use(re_export) => top_level.record_use(re_export, Scope::default()),
                _ => {}
            }
        }
        roots.push(source);
    }
    Ok((top_level, roots))
}

/// Whether an item's non-test code, macro invocations' included, names the
/// crate `walled`.
fn names_crate(item: &syn::Item, walled: &str) -> bool {
    if let syn::Item::Mod(syn::ItemMod {
        content: Some((_, items)),
        ..
    }) = item
    {
        return non_test_items(items).any(|inner| names_crate(inner, walled));
    }
    names_in_tokens(item.to_token_stream(), walled)
}

fn names_in_tokens(stream: TokenStream, walled: &str) -> bool {
    stream.into_iter().any(|token| match token {
        TokenTree::Ident(ident) => ident == walled,
        TokenTree::Group(group) => names_in_tokens(group.stream(), walled),
        TokenTree::Punct(_) | TokenTree::Literal(_) => false,
    })
}

/// The rules of one module's `[submodules.<module>]` table over its direct
/// submodules, the way the top-level rules hold the crate's modules. `path`
/// names the module from the crate's root, each name after the first a
/// submodule of the one before (`[submodules."<module>::<submodule>"]`).
fn check_submodules(
    name: &str,
    module: &str,
    scope: Scope<'_>,
    source: &Source,
    table: &BTreeMap<String, Vec<String>>,
    findings: &mut Vec<Finding>,
) -> Result<()> {
    let mut level = Level::default();
    for item in non_test_items(&source.syntax.items) {
        match item {
            syn::Item::Mod(child) => {
                level.record_module(
                    child.ident.unraw().to_string(),
                    module_files(child, source, scope.depth() + 1)?,
                );
            }
            syn::Item::Use(re_export) => level.record_use(re_export, scope),
            _ => {}
        }
    }
    level.glob_re_exports(
        &format!("{name}/{module}::"),
        &format!("`{module}`"),
        findings,
    );
    level.check_submodule_rules(name, scope, module, table, findings);
    Ok(())
}

/// Flatten grouped imports, retaining the module prefix for `{self as name}`.
fn record_re_exports(
    tree: &syn::UseTree,
    path: &mut Vec<String>,
    scope: Scope<'_>,
    level: &mut Level,
) {
    let (ident, rename) = match tree {
        syn::UseTree::Path(segment) => {
            path.push(segment.ident.unraw().to_string());
            record_re_exports(&segment.tree, path, scope, level);
            path.pop();
            return;
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                record_re_exports(item, path, scope, level);
            }
            return;
        }
        syn::UseTree::Glob(_) => {
            scope.resolve(scope.depth(), path, |origin| {
                if let Some(name) = origin.first() {
                    level.globs.insert(name.clone());
                }
            });
            return;
        }
        syn::UseTree::Name(name) => (&name.ident, None),
        syn::UseTree::Rename(alias) => (&alias.ident, Some(alias.rename.unraw().to_string())),
    };
    if ident != "self" {
        path.push(ident.unraw().to_string());
    }
    if let Some(name) = rename.or_else(|| path.last().cloned()) {
        scope.resolve(scope.depth(), path, |origin| {
            level
                .re_exports
                .entry(name.clone())
                .or_default()
                .insert(origin.to_vec());
        });
    }
    if ident != "self" {
        path.pop();
    }
}

/// The crate's `lib.rs`, `main.rs`, and `src/bin/*` roots, which only declare
/// modules (STYLE.md).
fn crate_roots(package: &metadata::Package, crate_folder: &Path) -> Vec<PathBuf> {
    let source = crate_folder.join("src");
    let bin = source.join("bin");
    package
        .targets
        .iter()
        .filter(|target| {
            target
                .kind
                .iter()
                .any(|kind| kind == "lib" || kind == "bin" || kind == "proc-macro")
        })
        .map(|target| target.src_path.clone())
        .filter(|path| {
            *path == source.join("lib.rs")
                || *path == source.join("main.rs")
                || path.starts_with(&bin)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The files (and inline module bodies) of a module declared in `declaring`,
/// with their depth below the crate root.
fn module_files(
    module: &syn::ItemMod,
    declaring: &Source,
    depth: usize,
) -> Result<Vec<(Source, usize)>> {
    let source = if let Some((_, items)) = &module.content {
        let mut stream = TokenStream::new();
        for item in items {
            item.to_tokens(&mut stream);
        }
        let syntax = syn::parse2(stream).with_context(|| {
            format!(
                "parsing inline module `{}` in {}",
                module.ident,
                declaring.path.display()
            )
        })?;
        Source {
            path: declaring.path.clone(),
            syntax,
            folders: declaring.folders.inline(&module.ident.to_string()),
            inline: true,
        }
    } else {
        let found = rust_source::module_file(module, &declaring.path, &declaring.folders)?;
        Source {
            syntax: rust_source::parse(&found.path)?,
            path: found.path,
            folders: found.folders,
            inline: false,
        }
    };
    let mut files = Vec::new();
    for item in non_test_items(&source.syntax.items) {
        if let syn::Item::Mod(child) = item {
            files.extend(module_files(child, &source, depth + 1)?);
        }
    }
    files.insert(0, (source, depth));
    Ok(files)
}

fn non_test_items(items: &[syn::Item]) -> impl Iterator<Item = &syn::Item> {
    items
        .iter()
        .filter(|item| !cfg_test_exactly(item_attributes(item)))
}

/// One step from the crate root to a module with submodule rules. A
/// module on that path can re-export its descendants even without a table.
struct Ancestor {
    child: String,
    re_exports: ReExports,
}

/// Empty at the crate root. Each step descends one level towards the
/// parent whose immediate children the current table governs.
#[derive(Clone, Copy, Default)]
struct Scope<'a>(&'a [Ancestor]);

impl Scope<'_> {
    fn depth(self) -> usize {
        self.0.len()
    }

    /// Convert a parent's imports or a descendant's qualified paths to the
    /// names the parent defines. A path reaching the root can use its aliases.
    fn resolve(self, depth: usize, path: &[String], mut visit: impl FnMut(&[String])) {
        let Some((head, tail)) = path.split_first() else {
            return;
        };
        let (from, path) = match head.as_str() {
            "crate" => (0, tail),
            "super" => {
                let up = path.iter().take_while(|name| *name == "super").count();
                let Some(from) = depth.checked_sub(up) else {
                    return;
                };
                (from, &path[up..])
            }
            "self" => (depth, tail),
            _ => (depth, path),
        };
        if let Some(steps) = self.0.get(from..) {
            follow(steps, path, &mut BTreeSet::new(), &mut visit);
        }
    }
}

/// Keep the suffix when expanding an alias and guard each chain against
/// cycles. A module and a value can share a name, as in `mod dispatch; pub
/// use dispatch::dispatch;`. Only the module can qualify another name.
fn follow(
    steps: &[Ancestor],
    path: &[String],
    expanding: &mut BTreeSet<(usize, String)>,
    visit: &mut impl FnMut(&[String]),
) {
    let Some((ancestor, rest)) = steps.split_first() else {
        visit(path);
        return;
    };
    let Some((name, suffix)) = path.split_first() else {
        return;
    };
    if *name == ancestor.child && !suffix.is_empty() {
        follow(rest, suffix, expanding, visit);
    } else if let Some(origins) = ancestor.re_exports.get(name) {
        let binding = (steps.len(), name.clone());
        if expanding.insert(binding.clone()) {
            for origin in origins {
                let expanded = [origin.as_slice(), suffix].concat();
                follow(steps, &expanded, expanding, visit);
            }
            expanding.remove(&binding);
        }
    }
}

/// Records the siblings in `scope` an item's paths reach. `depth` is the
/// item's module depth below the crate root (1 for a top-level module's file).
fn scan_item(item: &syn::Item, depth: usize, scope: Scope<'_>, imported: &mut BTreeSet<String>) {
    if let syn::Item::Mod(syn::ItemMod {
        content: Some((_, items)),
        ..
    }) = item
    {
        for inner in non_test_items(items) {
            scan_item(inner, depth + 1, scope, imported);
        }
        return;
    }
    scan_tokens(item.to_token_stream(), depth, scope, imported);
}

pub(crate) fn is_path_separator(tokens: &[TokenTree], index: usize) -> bool {
    matches!(
        (tokens.get(index), tokens.get(index + 1)),
        (Some(TokenTree::Punct(first)), Some(TokenTree::Punct(second)))
            if first.as_char() == ':' && second.as_char() == ':'
    )
}

pub(crate) fn is_ident(tokens: &[TokenTree], index: usize, word: &str) -> bool {
    matches!(tokens.get(index), Some(TokenTree::Ident(ident)) if ident == word)
}

/// Inspect qualified paths in all tokens, including macro invocations.
fn scan_tokens(
    stream: TokenStream,
    depth: usize,
    scope: Scope<'_>,
    imported: &mut BTreeSet<String>,
) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    for (index, token) in tokens.iter().enumerate() {
        if let TokenTree::Group(group) = token {
            scan_tokens(group.stream(), depth, scope, imported);
        }
        let after_separator = index > 1 && is_path_separator(&tokens, index - 2);
        if !after_separator
            && (is_ident(&tokens, index, "crate") || is_ident(&tokens, index, "super"))
            && is_path_separator(&tokens, index + 1)
        {
            record_targets(&tokens, index, &mut Vec::new(), &mut |path| {
                scope.resolve(depth, path, |relative| {
                    if let Some(name) = relative.first() {
                        imported.insert(name.clone());
                    }
                });
            });
        }
    }
}

/// Keep each group's prefix, including the parent in `crate::{parent::{child}}`.
fn record_targets(
    tokens: &[TokenTree],
    index: usize,
    path: &mut Vec<String>,
    visit: &mut impl FnMut(&[String]),
) {
    match tokens.get(index) {
        Some(TokenTree::Ident(ident)) if ident != "self" => {
            path.push(ident.unraw().to_string());
            if is_path_separator(tokens, index + 1) {
                record_targets(tokens, index + 3, path, visit);
            } else {
                visit(path);
            }
            path.pop();
        }
        Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Brace => {
            let inner: Vec<TokenTree> = group.stream().into_iter().collect();
            if inner.is_empty() {
                visit(path);
            }
            let mut at_segment_start = true;
            for (position, token) in inner.iter().enumerate() {
                if at_segment_start {
                    record_targets(&inner, position, path, visit);
                }
                at_segment_start =
                    matches!(token, TokenTree::Punct(punct) if punct.as_char() == ',');
            }
        }
        _ => visit(path),
    }
}

/// ADR 0126's size alarm: the file's lines, less its `#[cfg(test)]` items'.
/// Generated files are exempt from the hand-written `Size:` line requirement.
fn oversized(root: &Path, source: &Source, findings: &mut Vec<Finding>) {
    if source.inline {
        return;
    }
    if source
        .path
        .components()
        .any(|component| component.as_os_str() == "generated")
    {
        return;
    }
    let Ok(text) = std::fs::read_to_string(&source.path) else {
        return;
    };
    let total = text.lines().count();
    let test_lines: usize = source
        .syntax
        .items
        .iter()
        .filter(|item| cfg_test_exactly(item_attributes(item)))
        .map(item_lines)
        .sum();
    let counted = total.saturating_sub(test_lines);
    let states_why = source.syntax.attrs.iter().any(|attribute| {
        attribute.path().is_ident("doc")
            && attribute.meta.require_name_value().is_ok_and(|pair| {
                pair.value
                    .to_token_stream()
                    .to_string()
                    .trim_matches('"')
                    .trim_start()
                    .starts_with("Size:")
            })
    });
    if counted > SIZE_ALARM_LINES && !states_why {
        let relative = source.path.strip_prefix(root).unwrap_or(&source.path);
        findings.push(Finding::new(
            "oversized-file",
            relative.to_string_lossy().replace('\\', "/"),
            format!("{counted} lines past 1,000 need a `Size:` line in the `//!` header saying why it is one concern"),
        ));
    }
}

/// The lines an item spans in its file, its attributes included.
fn item_lines(item: &syn::Item) -> usize {
    let tokens: Vec<TokenTree> = item.to_token_stream().into_iter().collect();
    match (tokens.first(), tokens.last()) {
        (Some(first), Some(last)) => last.span().end().line + 1 - first.span().start().line,
        _ => 0,
    }
}

fn has_cycle(graph: &BTreeMap<String, Vec<String>>) -> bool {
    fn visit<'a>(
        node: &'a str,
        graph: &'a BTreeMap<String, Vec<String>>,
        visiting: &mut BTreeSet<&'a str>,
        done: &mut BTreeSet<&'a str>,
    ) -> bool {
        if done.contains(node) {
            return false;
        }
        if !visiting.insert(node) {
            return true;
        }
        let cyclic = graph
            .get(node)
            .is_some_and(|next| next.iter().any(|next| visit(next, graph, visiting, done)));
        visiting.remove(node);
        done.insert(node);
        cyclic
    }
    let mut done = BTreeSet::new();
    graph
        .keys()
        .any(|node| visit(node, graph, &mut BTreeSet::new(), &mut done))
}
