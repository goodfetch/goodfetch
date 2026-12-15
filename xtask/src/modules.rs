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
use syn::visit::{self, Visit};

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

    let mut top_level = Level::default();
    for path in crate_roots(package, crate_folder) {
        let source = Source {
            syntax: rust_source::parse(&path)?,
            folders: Folders::root(&path),
            path,
            inline: false,
        };
        oversized(root, &source, findings);
        top_level.record_source(source)?;
    }
    top_level.check_walled_crates(name, &rules.crates, findings);
    let mut scope = Scope::root(&top_level);
    scope.glob_re_exports(&format!("{name}/"), "the root", findings);
    for module in top_level.modules.values() {
        module.check_oversized(root, findings);
    }
    top_level.check_top_level_rules(name, &rules, &mut scope, findings);

    for (module, table) in &rules.submodules {
        let mut scope = Scope::root(&top_level);
        if let Some(level) = scope.descend(module) {
            scope.glob_re_exports(
                &format!("{name}/{module}::"),
                &format!("`{module}`"),
                findings,
            );
            level.check_submodule_rules(name, &mut scope, module, table, findings);
        } else {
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

/// Keep the module tree intact. Each use resolves where it was written, even
/// when reached via a re-export or from a file under a different directory.
#[derive(Default)]
struct Level {
    modules: BTreeMap<String, Level>,
    sources: Vec<Source>,
    bindings: Bindings,
}

impl Level {
    fn record_source(&mut self, source: Source) -> Result<()> {
        for item in non_test_items(&source.syntax.items) {
            self.bindings.record(item);
            if let syn::Item::Mod(child) = item {
                self.modules
                    .entry(child.ident.unraw().to_string())
                    .or_default()
                    .record_source(module_source(child, &source)?)?;
            }
        }
        self.sources.push(source);
        Ok(())
    }

    fn check_oversized(&self, root: &Path, findings: &mut Vec<Finding>) {
        for source in &self.sources {
            oversized(root, source, findings);
        }
        for module in self.modules.values() {
            module.check_oversized(root, findings);
        }
    }

    fn names_crate(&self, walled: &str) -> bool {
        self.sources.iter().any(|source| {
            non_test_items(&source.syntax.items).any(|item| names_crate(item, walled))
        }) || self.modules.values().any(|child| child.names_crate(walled))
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
        findings: &mut Vec<Finding>,
    ) {
        for (walled, allowed) in crates {
            let message = format!(
                "{MODULES_FILE}'s [crates] lets only {} name `{walled}`",
                allowed.join(", ")
            );
            for (module, child) in &self.modules {
                if child.names_crate(walled) && !allowed.contains(module) {
                    findings.push(Finding::new(
                        "forbidden-crate",
                        format!("{name}/{module}->{walled}"),
                        message.clone(),
                    ));
                }
            }
            for source in &self.sources {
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
    fn check_top_level_rules<'a>(
        &'a self,
        name: &str,
        rules: &ModulesFile,
        scope: &mut Scope<'a>,
        findings: &mut Vec<Finding>,
    ) {
        scope.check_imports(name, &rules.modules, findings);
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
    fn check_submodule_rules<'a>(
        &'a self,
        name: &str,
        scope: &mut Scope<'a>,
        module: &str,
        table: &BTreeMap<String, Vec<String>>,
        findings: &mut Vec<Finding>,
    ) {
        scope.check_imports(name, table, findings);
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

/// A qualifier uses the type namespace. A `use` can bind both namespaces.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Namespace {
    Type,
    Value,
    Both,
}

impl Namespace {
    fn for_head(self, suffix: &[String]) -> Self {
        if suffix.is_empty() { self } else { Self::Type }
    }

    fn includes(self, other: Self) -> bool {
        self == Self::Both || self == other
    }
}

/// Names introduced by a module or block. Import paths stay relative to
/// their declaring scope until lookup so order and chains of aliases work.
#[derive(Default)]
struct Bindings {
    aliases: BTreeMap<String, BTreeSet<Vec<String>>>,
    globs: BTreeSet<Vec<String>>,
    declared: BTreeMap<String, Namespace>,
}

impl Bindings {
    fn parameters(signature: &syn::Signature) -> Self {
        let mut bindings = Self::default();
        bindings.visit_signature(signature);
        bindings
    }

    fn record(&mut self, item: &syn::Item) {
        let (ident, namespace) = match item {
            syn::Item::Use(item) => {
                self.record_use(&item.tree, &mut Vec::new(), item.leading_colon.is_some());
                return;
            }
            syn::Item::Fn(item) => (&item.sig.ident, Namespace::Value),
            syn::Item::Const(item) => (&item.ident, Namespace::Value),
            syn::Item::Static(item) => (&item.ident, Namespace::Value),
            syn::Item::Mod(item) => (&item.ident, Namespace::Type),
            syn::Item::Type(item) => (&item.ident, Namespace::Type),
            syn::Item::Enum(item) => (&item.ident, Namespace::Type),
            syn::Item::Struct(item) => (&item.ident, Namespace::Both),
            syn::Item::Trait(item) => (&item.ident, Namespace::Type),
            syn::Item::Union(item) => (&item.ident, Namespace::Type),
            _ => return,
        };
        self.declare(ident, namespace);
    }

    fn declare(&mut self, ident: &syn::Ident, namespace: Namespace) {
        self.declared
            .entry(ident.unraw().to_string())
            .and_modify(|previous| {
                if *previous != namespace {
                    *previous = Namespace::Both;
                }
            })
            .or_insert(namespace);
    }

    /// Retain the module prefix for `{self as name}`. A leading `::`
    /// binds the local name but cannot reach a module in this crate.
    fn record_use(&mut self, tree: &syn::UseTree, path: &mut Vec<String>, external: bool) {
        let (ident, rename) = match tree {
            syn::UseTree::Path(segment) => {
                path.push(segment.ident.unraw().to_string());
                self.record_use(&segment.tree, path, external);
                path.pop();
                return;
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.record_use(item, path, external);
                }
                return;
            }
            syn::UseTree::Glob(_) => {
                if !external {
                    self.globs.insert(path.clone());
                }
                return;
            }
            syn::UseTree::Name(name) => (&name.ident, None),
            syn::UseTree::Rename(alias) => (&alias.ident, Some(alias.rename.unraw().to_string())),
        };
        if ident != "self" {
            path.push(ident.unraw().to_string());
        }
        if let Some(name) = rename.or_else(|| path.last().cloned()) {
            let origins = self.aliases.entry(name).or_default();
            if !external {
                origins.insert(path.clone());
            }
        }
        if ident != "self" {
            path.pop();
        }
    }
}

impl Visit<'_> for Bindings {
    fn visit_pat_ident(&mut self, pattern: &syn::PatIdent) {
        self.declare(&pattern.ident, Namespace::Value);
        visit::visit_pat_ident(self, pattern);
    }

    fn visit_type_param(&mut self, parameter: &syn::TypeParam) {
        self.declare(&parameter.ident, Namespace::Type);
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

/// Read each inline or out-of-line module at its declaration.
fn module_source(module: &syn::ItemMod, declaring: &Source) -> Result<Source> {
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
    Ok(source)
}

fn non_test_items(items: &[syn::Item]) -> impl Iterator<Item = &syn::Item> {
    items
        .iter()
        .filter(|item| !cfg_test_exactly(item_attributes(item)))
}

/// The path from the root to the table being checked, followed by the
/// caller's modules and lexical blocks. Only modules count towards `super`.
struct Scope<'a> {
    table: Vec<&'a str>,
    levels: Vec<&'a Level>,
    blocks: Vec<Bindings>,
    reached: BTreeSet<String>,
}

impl<'a> Scope<'a> {
    fn root(root: &'a Level) -> Self {
        Self {
            table: Vec::new(),
            levels: vec![root],
            blocks: Vec::new(),
            reached: BTreeSet::new(),
        }
    }

    fn descend(&mut self, module: &str) -> Option<&'a Level> {
        let mut level = self.levels[0];
        for name in module.split("::") {
            let (name, child) = level.modules.get_key_value(name)?;
            self.table.push(name);
            self.levels.push(child);
            level = child;
        }
        Some(level)
    }

    fn glob_re_exports(&mut self, prefix: &str, parent: &str, findings: &mut Vec<Finding>) {
        for path in &self.levels[self.table.len()].bindings.globs {
            self.resolve(path, Namespace::Type);
        }
        for module in std::mem::take(&mut self.reached) {
            findings.push(Finding::new(
                "glob-re-export",
                format!("{prefix}{module}"),
                format!("{parent} re-exports `{module}`'s items with a glob, which hides who imports them: name each item"),
            ));
        }
    }

    /// A table owns the edges between its immediate children, including
    /// references made by their descendants.
    fn check_imports(
        &mut self,
        name: &str,
        table: &BTreeMap<String, Vec<String>>,
        findings: &mut Vec<Finding>,
    ) {
        let mut prefix = format!("{name}/");
        let mut rule = MODULES_FILE.to_owned();
        let mut kind = "module";
        if !self.table.is_empty() {
            let path = self.table.join("::");
            prefix = format!("{name}/{path}::");
            rule = format!("{MODULES_FILE}'s [submodules.{path}]");
            kind = "submodule";
        }
        let modules = &self.levels[self.table.len()].modules;
        for (module, child) in modules {
            let Some(allowed) = table.get(module) else {
                findings.push(Finding::new(
                    "module-not-listed",
                    format!("{prefix}{module}"),
                    format!("the {kind} is missing from {rule}"),
                ));
                continue;
            };
            self.scan(child);
            let reached = std::mem::take(&mut self.reached);
            for sibling in &reached {
                if sibling != module && !allowed.contains(sibling) {
                    findings.push(Finding::new(
                        "forbidden-import",
                        format!("{prefix}{module}->{sibling}"),
                        format!("{rule} does not allow `{module}` to import `{sibling}`"),
                    ));
                }
            }
            for edge in allowed.iter().collect::<BTreeSet<_>>() {
                if edge != module && modules.contains_key(edge) && !reached.contains(edge) {
                    findings.push(Finding::new(
                        "unused-import-edge",
                        format!("{prefix}{module}->{edge}"),
                        format!(
                            "{rule} allows `{module}` to import `{edge}`, but `{module}` never imports it"
                        ),
                    ));
                }
            }
        }
    }

    fn scan(&mut self, module: &'a Level) {
        self.levels.push(module);
        self.scan_uses();
        for source in &module.sources {
            for item in non_test_items(&source.syntax.items) {
                self.visit_item(item);
            }
        }
        for child in module.modules.values() {
            self.scan(child);
        }
        self.levels.pop();
    }

    fn bindings(&self, depth: usize) -> &Bindings {
        match self.levels.get(depth) {
            Some(level) => &level.bindings,
            None => &self.blocks[depth - self.levels.len()],
        }
    }

    fn scan_uses(&mut self) {
        let from = self.levels.len() + self.blocks.len() - 1;
        let bindings = self.bindings(from);
        let mut reached = BTreeSet::new();
        for path in bindings.aliases.values().flatten().chain(&bindings.globs) {
            self.follow(
                from,
                path,
                Namespace::Both,
                &mut BTreeSet::new(),
                &mut reached,
            );
        }
        self.reached.extend(reached);
    }

    fn resolve(&mut self, path: &[String], namespace: Namespace) {
        let from = self.levels.len() + self.blocks.len() - 1;
        let mut reached = BTreeSet::new();
        self.follow(from, path, namespace, &mut BTreeSet::new(), &mut reached);
        self.reached.extend(reached);
    }

    fn scan_path(&mut self, path: &syn::Path, namespace: Namespace) {
        // Named imports already count at the use site. Only a glob can
        // introduce another unqualified name from outside the module.
        if path.leading_colon.is_none()
            && (path.segments.len() > 1
                || !self.levels[self.levels.len() - 1].bindings.globs.is_empty()
                || self.blocks.iter().any(|block| !block.globs.is_empty()))
        {
            let names: Vec<_> = path
                .segments
                .iter()
                .map(|segment| segment.ident.unraw().to_string())
                .collect();
            self.resolve(&names, namespace);
        }
        visit::visit_path(self, path);
    }

    /// Expand each binding in the scope that introduced it. Keep the suffix
    /// so even an alias of the crate itself can lead to a sibling.
    fn follow(
        &self,
        from: usize,
        path: &[String],
        namespace: Namespace,
        expanding: &mut BTreeSet<(usize, String)>,
        reached: &mut BTreeSet<String>,
    ) {
        let module = from.min(self.levels.len() - 1);
        let (from, path) = match path.first().map(String::as_str) {
            Some("crate") => (0, &path[1..]),
            Some("self") => (module, &path[1..]),
            Some("super") => {
                let up = path.iter().take_while(|name| *name == "super").count();
                let Some(parent) = module.checked_sub(up) else {
                    return;
                };
                (parent, &path[up..])
            }
            _ => (from, path),
        };
        let Some((name, suffix)) = path.split_first() else {
            return;
        };
        let bindings = self.bindings(from);
        if from == self.table.len()
            && let Some(child) = self.levels[from].modules.get(name)
            && child.accepts(suffix, namespace)
        {
            reached.insert(name.clone());
        }
        if self.table.get(from).is_some_and(|child| name == child) {
            self.follow(from + 1, suffix, namespace, expanding, reached);
        }
        if bindings
            .declared
            .get(name)
            .is_some_and(|declared| declared.includes(namespace.for_head(suffix)))
        {
            return;
        }
        let binding = (from, name.clone());
        if !expanding.insert(binding.clone()) {
            return;
        }
        if let Some(origins) = bindings.aliases.get(name) {
            for origin in origins {
                self.follow(
                    from,
                    &[origin.as_slice(), suffix].concat(),
                    namespace,
                    expanding,
                    reached,
                );
            }
        } else {
            for glob in &bindings.globs {
                self.follow(
                    from,
                    &[glob.as_slice(), path].concat(),
                    namespace,
                    expanding,
                    reached,
                );
            }
            if from >= self.levels.len() {
                self.follow(from - 1, path, namespace, expanding, reached);
            }
        }
        expanding.remove(&binding);
    }
}

impl Level {
    /// A function can share a module's spelling, including via re-exports.
    /// A value-only item cannot qualify another path segment.
    fn accepts(&self, path: &[String], namespace: Namespace) -> bool {
        let Some((name, suffix)) = path.split_first() else {
            return namespace != Namespace::Value;
        };
        if !suffix.is_empty()
            && let Some(child) = self.modules.get(name)
        {
            return child.accepts(suffix, namespace);
        }
        let wanted = namespace.for_head(suffix);
        wanted == Namespace::Both
            || self.bindings.aliases.contains_key(name)
            || self
                .bindings
                .declared
                .get(name)
                .is_none_or(|declared| declared.includes(wanted))
    }
}

impl<'ast> Visit<'ast> for Scope<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if !matches!(item, syn::Item::Mod(_) | syn::Item::Use(_))
            && !cfg_test_exactly(item_attributes(item))
        {
            visit::visit_item(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.blocks.push(Bindings::parameters(&item.sig));
        visit::visit_item_fn(self, item);
        self.blocks.pop();
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if !cfg_test_exactly(rust_source::impl_item_attributes(item)) {
            visit::visit_impl_item(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.blocks.push(Bindings::parameters(&item.sig));
        visit::visit_impl_item_fn(self, item);
        self.blocks.pop();
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        // The binding shadows a glob only after its initializer.
        visit::visit_local(self, local);
        if let Some(bindings) = self.blocks.last_mut() {
            bindings.visit_pat(&local.pat);
        }
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        let mut bindings = Bindings::default();
        for statement in &block.stmts {
            if let syn::Stmt::Item(item) = statement
                && !cfg_test_exactly(item_attributes(item))
            {
                bindings.record(item);
            }
        }
        self.blocks.push(bindings);
        self.scan_uses();
        visit::visit_block(self, block);
        self.blocks.pop();
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        self.scan_path(path, Namespace::Type);
    }

    fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
        for attribute in &expr.attrs {
            self.visit_attribute(attribute);
        }
        if let Some(qualifier) = &expr.qself {
            self.visit_qself(qualifier);
        }
        self.scan_path(&expr.path, Namespace::Value);
    }

    fn visit_token_stream(&mut self, stream: &'ast TokenStream) {
        scan_tokens(stream.clone(), self);
    }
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

/// Inspect unparsed paths inside macros too.
fn scan_tokens(stream: TokenStream, scope: &mut Scope<'_>) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    for (index, token) in tokens.iter().enumerate() {
        if let TokenTree::Group(group) = token {
            scan_tokens(group.stream(), scope);
        }
        let after_separator = index > 1 && is_path_separator(&tokens, index - 2);
        if !after_separator
            && matches!(token, TokenTree::Ident(_))
            && is_path_separator(&tokens, index + 1)
        {
            record_targets(&tokens, index, &mut Vec::new(), &mut |path| {
                scope.resolve(path, Namespace::Both);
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
