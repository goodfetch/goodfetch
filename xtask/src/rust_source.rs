//! How `xtask` reads a crate's Rust source the way `rustc` does: the file a
//! `mod x;` names (`x.rs`, `x/mod.rs` or the file of its `#[path]`), the
//! read-and-parse of a source file, and which items are test code, by two
//! rules: the module check skips exactly `#[cfg(test)]`, the SDK manifests'
//! exports reader every `#[cfg]` only a test build meets. The module check,
//! the exports reader and the code generator's index read the crates through
//! it.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

mod scan;

pub(crate) use scan::{parse_production_files, skip_cfg_test_visit_methods};

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use quote::ToTokens as _;
use syn::ext::IdentExt as _;
use syn::punctuated::Punctuated;

/// Where the modules a file or an inline module declares find their files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Folders {
    /// The folder `x.rs` and `x/mod.rs` sit in.
    pub(crate) children: PathBuf,
    /// The folder a `#[path]` is relative to.
    pub(crate) path_base: PathBuf,
}

impl Folders {
    /// A crate root's: `lib.rs` and `main.rs` hold their modules' files
    /// beside them.
    pub(crate) fn root(file: &Path) -> Self {
        let beside = beside(file);
        Self {
            children: beside.clone(),
            path_base: beside,
        }
    }

    /// The inline module `name`'s, declared where these are.
    pub(crate) fn inline(&self, name: &str) -> Self {
        let folder = self.children.join(name);
        Self {
            children: folder.clone(),
            path_base: folder,
        }
    }
}

/// The file a `mod x;` names, and where the modules it declares find theirs.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ModuleFile {
    pub(crate) path: PathBuf,
    pub(crate) folders: Folders,
}

/// The file of `module`, declared without a body in the file `declaring`,
/// whose modules find their files in `at`. A `#[path]` is relative to `at`'s
/// path base, and the file it names holds its own modules' files beside it,
/// as a `mod.rs` does; a flat `x.rs` holds them in the folder `x`.
pub(crate) fn module_file(
    module: &syn::ItemMod,
    declaring: &Path,
    at: &Folders,
) -> Result<ModuleFile> {
    let name = module.ident.to_string();
    let beside_it = |path: PathBuf| {
        let folder = beside(&path);
        ModuleFile {
            path,
            folders: Folders {
                children: folder.clone(),
                path_base: folder,
            },
        }
    };
    if let Some(named) = path_attribute(&module.attrs) {
        let path = at.path_base.join(named);
        if !path.is_file() {
            bail!(
                "{}: module `{name}`'s #[path] names no file: {}",
                declaring.display(),
                path.display()
            );
        }
        return Ok(beside_it(path));
    }
    let flat = at.children.join(format!("{name}.rs"));
    if flat.is_file() {
        return Ok(ModuleFile {
            folders: Folders {
                children: at.children.join(&name),
                path_base: at.children.clone(),
            },
            path: flat,
        });
    }
    let nested = at.children.join(&name).join("mod.rs");
    if nested.is_file() {
        return Ok(beside_it(nested));
    }
    bail!(
        "{}: module `{name}` has no file at {}",
        declaring.display(),
        flat.display()
    )
}

/// The source file at `path`, parsed.
pub(crate) fn parse(path: &Path) -> Result<syn::File> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    syn::parse_file(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Whether `attributes` hold exactly `#[cfg(test)]`: the items `STYLE.md`
/// leaves out of the module check's import rules and line count. An item
/// behind `cfg(all(test, …))` is still checked.
pub(crate) fn cfg_test_exactly(attributes: &[syn::Attribute]) -> bool {
    attributes.iter().any(|attribute| {
        attribute.path().is_ident("cfg")
            && attribute
                .meta
                .require_list()
                .is_ok_and(|list| list.tokens.to_string() == "test")
    })
}

/// Path fragments that hold no production Rust code.
const NON_PRODUCTION_PATHS: [&str; 20] = [
    "/tests/",
    "/benches/",
    "/examples/",
    "/fuzz/",
    "/build/",
    "/generated/",
    "-compile-fail/",
    "crates/goodfetch-test-support/",
    "crates/goodfetch-test-client/",
    "crates/goodfetch-test-lazyfs/",
    "crates/goodfetch-conformance/",
    "crates/goodfetch-stub-gateway/",
    "crates/goodfetch-simulation/",
    "crates/goodfetch-scripted-model/",
    "crates/goodfetch-recording-gate/",
    "/goodfetch-memory-site/",
    "goodfetch-scripted-engine",
    "goodfetch-toy-plugin",
    "goodfetch-scripted-plugin",
    "goodfetch-mcp-fixture-server",
];

/// Whether `path`, relative to the workspace root, is production Rust code.
pub(crate) fn is_production_rust(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension == "rs")
        && path.contains("/src/")
        && !path.ends_with("tests.rs")
        && !path.ends_with("/build.rs")
        && !NON_PRODUCTION_PATHS.iter().any(|part| path.contains(part))
}

/// The attributes of `item`, of any kind that carries them.
pub(crate) fn item_attributes(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(item) => &item.attrs,
        syn::Item::Enum(item) => &item.attrs,
        syn::Item::ExternCrate(item) => &item.attrs,
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::ForeignMod(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Macro(item) => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Static(item) => &item.attrs,
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::TraitAlias(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Union(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        _ => &[],
    }
}

/// The attributes of `item` inside an `impl` block.
pub(crate) fn impl_item_attributes(item: &syn::ImplItem) -> &[syn::Attribute] {
    match item {
        syn::ImplItem::Const(item) => &item.attrs,
        syn::ImplItem::Fn(item) => &item.attrs,
        syn::ImplItem::Type(item) => &item.attrs,
        syn::ImplItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

/// The attributes of `item` inside a `trait` block.
pub(crate) fn trait_item_attributes(item: &syn::TraitItem) -> &[syn::Attribute] {
    match item {
        syn::TraitItem::Const(item) => &item.attrs,
        syn::TraitItem::Fn(item) => &item.attrs,
        syn::TraitItem::Type(item) => &item.attrs,
        syn::TraitItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

/// The outer attributes of `expr`, for every `syn::Expr` variant that carries them.
pub(crate) fn expr_attributes(expr: &syn::Expr) -> &[syn::Attribute] {
    match expr {
        syn::Expr::Array(e) => &e.attrs,
        syn::Expr::Assign(e) => &e.attrs,
        syn::Expr::Async(e) => &e.attrs,
        syn::Expr::Await(e) => &e.attrs,
        syn::Expr::Binary(e) => &e.attrs,
        syn::Expr::Block(e) => &e.attrs,
        syn::Expr::Break(e) => &e.attrs,
        syn::Expr::Call(e) => &e.attrs,
        syn::Expr::Cast(e) => &e.attrs,
        syn::Expr::Closure(e) => &e.attrs,
        syn::Expr::Const(e) => &e.attrs,
        syn::Expr::Continue(e) => &e.attrs,
        syn::Expr::Field(e) => &e.attrs,
        syn::Expr::ForLoop(e) => &e.attrs,
        syn::Expr::Group(e) => &e.attrs,
        syn::Expr::If(e) => &e.attrs,
        syn::Expr::Index(e) => &e.attrs,
        syn::Expr::Infer(e) => &e.attrs,
        syn::Expr::Let(e) => &e.attrs,
        syn::Expr::Lit(e) => &e.attrs,
        syn::Expr::Loop(e) => &e.attrs,
        syn::Expr::Macro(e) => &e.attrs,
        syn::Expr::Match(e) => &e.attrs,
        syn::Expr::MethodCall(e) => &e.attrs,
        syn::Expr::Paren(e) => &e.attrs,
        syn::Expr::Path(e) => &e.attrs,
        syn::Expr::Range(e) => &e.attrs,
        syn::Expr::RawAddr(e) => &e.attrs,
        syn::Expr::Reference(e) => &e.attrs,
        syn::Expr::Repeat(e) => &e.attrs,
        syn::Expr::Return(e) => &e.attrs,
        syn::Expr::Struct(e) => &e.attrs,
        syn::Expr::Try(e) => &e.attrs,
        syn::Expr::TryBlock(e) => &e.attrs,
        syn::Expr::Tuple(e) => &e.attrs,
        syn::Expr::Unary(e) => &e.attrs,
        syn::Expr::Unsafe(e) => &e.attrs,
        syn::Expr::While(e) => &e.attrs,
        syn::Expr::Yield(e) => &e.attrs,
        _ => &[],
    }
}

/// Lexical stack of non-`#[cfg(test)]` `use` bindings (`local_ident -> canonical_segments`)
/// and glob prefixes (`use foo::bar::*;`) for resolving imported and aliased Rust paths.
#[derive(Default)]
pub(crate) struct UseAliases {
    scopes: Vec<UseScope>,
}

#[derive(Default)]
struct UseScope {
    bindings: BTreeMap<String, Vec<String>>,
    globs: Vec<Vec<String>>,
}

impl UseAliases {
    pub(crate) fn push_items(&mut self, items: &[syn::Item]) {
        let mut scope = UseScope::default();
        for item in items {
            if let syn::Item::Use(item_use) = item
                && !has_cfg_test(&item_use.attrs)
            {
                let mut prefix = Vec::new();
                collect_use_tree(&mut prefix, &item_use.tree, &mut scope);
            }
        }
        self.scopes.push(scope);
    }

    pub(crate) fn push_stmts(&mut self, stmts: &[syn::Stmt]) {
        let mut scope = UseScope::default();
        for stmt in stmts {
            if let syn::Stmt::Item(syn::Item::Use(item_use)) = stmt
                && !has_cfg_test(&item_use.attrs)
            {
                let mut prefix = Vec::new();
                collect_use_tree(&mut prefix, &item_use.tree, &mut scope);
            }
        }
        self.scopes.push(scope);
    }

    pub(crate) fn pop(&mut self) {
        self.scopes.pop();
    }

    /// Resolves `segments` through active `use` aliases (up to 4 hops), returning
    /// the expanded segment list plus any glob-expanded candidates for a bare
    /// unaliased single segment.
    pub(crate) fn resolve_candidates(&self, segments: &[String]) -> Vec<Vec<String>> {
        let Some(first) = segments.first() else {
            return Vec::new();
        };

        let mut current = segments.to_vec();
        let mut resolved_alias = false;
        for _ in 0..4 {
            let Some(head) = current.first() else {
                break;
            };
            let Some(prefix) = self.lookup_binding(head) else {
                break;
            };
            if prefix.first() == Some(head) && prefix.len() == 1 {
                break;
            }
            let mut next = prefix.clone();
            next.extend_from_slice(&current[1..]);
            current = next;
            resolved_alias = true;
        }

        let mut out = vec![current];
        if !resolved_alias && segments.len() == 1 {
            for scope in self.scopes.iter().rev() {
                for glob_prefix in &scope.globs {
                    let mut candidate = glob_prefix.clone();
                    candidate.push(first.clone());
                    out.push(candidate);
                }
            }
        }
        out
    }

    pub(crate) fn resolve_path_candidates(&self, path: &syn::Path) -> Vec<Vec<String>> {
        let segments: Vec<String> = path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        self.resolve_candidates(&segments)
    }

    pub(crate) fn resolve_qself_candidates(
        &self,
        qself: Option<&syn::QSelf>,
        path: &syn::Path,
    ) -> Vec<Vec<String>> {
        if let Some(qself) = qself
            && let syn::Type::Path(ty_path) = &*qself.ty
        {
            let tail: Vec<String> = path
                .segments
                .iter()
                .skip(qself.position)
                .map(|segment| segment.ident.to_string())
                .collect();
            let mut out = Vec::new();
            for mut base in self.resolve_path_candidates(&ty_path.path) {
                base.extend(tail.iter().cloned());
                out.push(base);
            }
            return out;
        }
        self.resolve_path_candidates(path)
    }

    fn lookup_binding(&self, ident: &str) -> Option<&Vec<String>> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.bindings.get(ident))
    }
}

fn collect_use_tree(prefix: &mut Vec<String>, tree: &syn::UseTree, scope: &mut UseScope) {
    match tree {
        syn::UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            collect_use_tree(prefix, &path.tree, scope);
            prefix.pop();
        }
        syn::UseTree::Name(name) => {
            let ident = name.ident.to_string();
            if ident == "self" {
                if let Some(last) = prefix.last() {
                    scope.bindings.insert(last.clone(), prefix.clone());
                }
            } else {
                let mut full = prefix.clone();
                full.push(ident.clone());
                scope.bindings.insert(ident, full);
            }
        }
        syn::UseTree::Rename(rename) => {
            let alias = rename.rename.to_string();
            let ident = rename.ident.to_string();
            if ident == "self" {
                if !prefix.is_empty() {
                    scope.bindings.insert(alias, prefix.clone());
                }
            } else {
                let mut full = prefix.clone();
                full.push(ident);
                scope.bindings.insert(alias, full);
            }
        }
        syn::UseTree::Glob(_) => {
            if !prefix.is_empty() {
                scope.globs.push(prefix.clone());
            }
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                collect_use_tree(prefix, item, scope);
            }
        }
    }
}

/// Whether `attributes` hold a `#[cfg(...)]` only a test build meets, such as
/// `#[cfg(test)]` or `#[cfg(all(test, ...))]`.
pub(crate) fn has_cfg_test(attributes: &[syn::Attribute]) -> bool {
    test_builds_only(attributes)
}

/// Tracks files and directories declared via out-of-line `#[cfg(test)] mod name;`
/// (or `#[cfg(all(test, ...))] mod name;`) items so production-only AST checks
/// skip test-only submodules living under `src/`.
#[derive(Default)]
pub(crate) struct OutOfLineTestMods {
    files: BTreeSet<String>,
    dirs: BTreeSet<String>,
}

impl OutOfLineTestMods {
    /// Records any out-of-line test-only module declarations inside `file`,
    /// including those inside inline `mod foo { ... }` blocks or with
    /// `#[path = "..."]`.
    pub(crate) fn collect(&mut self, parent_path: &str, file: &syn::File) {
        let Some(base_dir) = child_module_dir(parent_path) else {
            return;
        };
        let path_base = beside(Path::new(parent_path))
            .to_string_lossy()
            .into_owned();
        self.collect_items(&base_dir, &path_base, &file.items);
    }

    fn collect_items(&mut self, base_dir: &str, path_base: &str, items: &[syn::Item]) {
        for item in items {
            let syn::Item::Mod(module) = item else {
                continue;
            };
            let name = module.ident.to_string();
            if let Some((_, inner)) = &module.content {
                if !has_cfg_test(&module.attrs) {
                    let child = format!("{base_dir}/{name}");
                    self.collect_items(&child, &child, inner);
                }
                continue;
            }
            if !has_cfg_test(&module.attrs) {
                continue;
            }
            if let Some(explicit) = path_attribute(&module.attrs) {
                let resolved = normalize_relative(path_base, &explicit);
                if let Some(dir) = child_module_dir(&resolved) {
                    self.dirs.insert(format!("{dir}/"));
                }
                self.files.insert(resolved);
            } else {
                self.files.insert(format!("{base_dir}/{name}.rs"));
                self.dirs.insert(format!("{base_dir}/{name}/"));
            }
        }
    }

    /// Whether `path` (workspace-relative) belongs to an out-of-line test-only
    /// module recorded by [`Self::collect`].
    pub(crate) fn contains(&self, path: &str) -> bool {
        self.files.contains(path) || self.dirs.iter().any(|dir| path.starts_with(dir))
    }
}

fn child_module_dir(parent_path: &str) -> Option<String> {
    if let Some(dir) = parent_path
        .strip_suffix("/lib.rs")
        .or_else(|| parent_path.strip_suffix("/main.rs"))
        .or_else(|| parent_path.strip_suffix("/mod.rs"))
    {
        return Some(dir.to_owned());
    }
    if let Some((prefix, rest)) = parent_path.rsplit_once("/src/bin/")
        && !rest.contains('/')
    {
        return Some(format!("{prefix}/src/bin"));
    }
    parent_path.strip_suffix(".rs").map(ToOwned::to_owned)
}

fn normalize_relative(base: &str, rel: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for component in Path::new(base).join(rel).components() {
        match component {
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    parts.join("/")
}

/// Whether `path` is a single unparameterized identifier matching `expected`
/// after stripping any raw-identifier `r#` prefix.
pub(crate) fn path_is_unraw_ident(path: &syn::Path, expected: &str) -> bool {
    path.get_ident()
        .is_some_and(|ident| ident.unraw() == expected)
}

/// Splits `tokens` at the first top-level `,` into `(before, after)`.
/// Returns `None` when `tokens` contains no top-level comma.
pub(crate) fn split_first_top_level_comma(
    tokens: &proc_macro2::TokenStream,
) -> Option<(proc_macro2::TokenStream, proc_macro2::TokenStream)> {
    let mut before = Vec::new();
    let mut iter = tokens.clone().into_iter();
    for tree in iter.by_ref() {
        if let proc_macro2::TokenTree::Punct(punct) = &tree
            && punct.as_char() == ','
        {
            return Some((before.into_iter().collect(), iter.collect()));
        }
        before.push(tree);
    }
    None
}

/// Splits `tokens` into non-empty top-level comma-separated slices.
fn split_top_level_commas(tokens: &proc_macro2::TokenStream) -> Vec<proc_macro2::TokenStream> {
    let mut parts = Vec::new();
    let mut current = Vec::new();
    for tree in tokens.clone() {
        if let proc_macro2::TokenTree::Punct(punct) = &tree
            && punct.as_char() == ','
        {
            if !current.is_empty() {
                parts.push(current.into_iter().collect());
                current = Vec::new();
            }
            continue;
        }
        current.push(tree);
    }
    if !current.is_empty() {
        parts.push(current.into_iter().collect());
    }
    parts
}

/// Three-valued evaluation of a `cfg` predicate under a fixed `test` flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CfgTruth {
    False,
    True,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CfgAtom {
    Path(String),
    NameValue(String, String),
    Other(String),
}

/// Maximum number of distinct unconstrained `cfg` atoms evaluated via an exact
/// truth table before falling back to Kleene three-valued logic.
const MAX_EXACT_ATOMS: usize = 8;

/// Parsed Rust `cfg(...)` predicate, including Rust 1.88+ boolean literals
/// (`true` / `false`), recursive `all`/`any`/`not`, and raw identifiers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CfgPredicate(CfgExpr);

#[derive(Clone, Debug, PartialEq, Eq)]
enum CfgExpr {
    Bool(bool),
    Test,
    Atom(CfgAtom),
    All(Vec<Self>),
    Any(Vec<Self>),
    Not(Box<Self>),
}

impl syn::parse::Parse for CfgPredicate {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        Ok(Self(input.parse::<CfgExpr>()?))
    }
}

impl syn::parse::Parse for CfgExpr {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        if input.peek(syn::LitBool) {
            let lit: syn::LitBool = input.parse()?;
            return Ok(Self::Bool(lit.value));
        }
        let meta: syn::Meta = input.parse()?;
        Self::from_meta(&meta)
    }
}

impl CfgPredicate {
    pub(crate) const fn always_true() -> Self {
        Self(CfgExpr::Bool(true))
    }

    pub(crate) fn and(&self, other: Self) -> Self {
        Self(CfgExpr::All(vec![self.0.clone(), other.0]))
    }

    pub(crate) fn from_meta(meta: &syn::Meta) -> syn::Result<Self> {
        Ok(Self(CfgExpr::from_meta(meta)?))
    }

    /// Whether this predicate is always false in production builds
    /// (`test = false`) and satisfiable in test builds (`test = true`).
    pub(crate) fn needs_test(&self) -> bool {
        self.0.eval(false) == CfgTruth::False && self.0.eval(true) != CfgTruth::False
    }

    /// Whether this predicate is always false in production builds
    /// (`test = false`), regardless of whether it holds in test builds.
    pub(crate) fn is_inactive_in_prod(&self) -> bool {
        self.0.eval(false) == CfgTruth::False
    }
}

impl CfgExpr {
    fn from_meta(meta: &syn::Meta) -> syn::Result<Self> {
        match meta {
            syn::Meta::Path(path) => {
                if path_is_unraw_ident(path, "test") {
                    Ok(Self::Test)
                } else {
                    Ok(Self::Atom(CfgAtom::Path(canonical_cfg_path(path))))
                }
            }
            syn::Meta::NameValue(pair) => Ok(Self::Atom(CfgAtom::NameValue(
                canonical_cfg_path(&pair.path),
                canonical_cfg_value(&pair.value),
            ))),
            syn::Meta::List(list) => {
                if path_is_unraw_ident(&list.path, "all") {
                    let args =
                        list.parse_args_with(Punctuated::<Self, syn::Token![,]>::parse_terminated)?;
                    Ok(Self::All(args.into_iter().collect()))
                } else if path_is_unraw_ident(&list.path, "any") {
                    let args =
                        list.parse_args_with(Punctuated::<Self, syn::Token![,]>::parse_terminated)?;
                    Ok(Self::Any(args.into_iter().collect()))
                } else if path_is_unraw_ident(&list.path, "not") {
                    let args =
                        list.parse_args_with(Punctuated::<Self, syn::Token![,]>::parse_terminated)?;
                    let mut iter = args.into_iter();
                    match (iter.next(), iter.next()) {
                        (Some(inner), None) => Ok(Self::Not(Box::new(inner))),
                        _ => Err(syn::Error::new_spanned(
                            list,
                            "expected a single predicate inside `not(...)`",
                        )),
                    }
                } else {
                    Ok(Self::Atom(CfgAtom::Other(
                        list.to_token_stream().to_string(),
                    )))
                }
            }
        }
    }

    fn eval(&self, test_flag: bool) -> CfgTruth {
        let mut atoms = BTreeSet::new();
        self.collect_atoms(&mut atoms);
        if atoms.len() > MAX_EXACT_ATOMS {
            return self.eval_kleene(test_flag);
        }
        let atom_list: Vec<&CfgAtom> = atoms.into_iter().collect();
        let combinations = 1usize << atom_list.len();
        let mut saw_true = false;
        let mut saw_false = false;
        for mask in 0..combinations {
            if self.eval_assignment(test_flag, &atom_list, mask) {
                saw_true = true;
            } else {
                saw_false = true;
            }
            if saw_true && saw_false {
                return CfgTruth::Unknown;
            }
        }
        if saw_true {
            CfgTruth::True
        } else {
            CfgTruth::False
        }
    }

    fn collect_atoms<'a>(&'a self, out: &mut BTreeSet<&'a CfgAtom>) {
        match self {
            Self::Bool(_) | Self::Test => {}
            Self::Atom(atom) => {
                out.insert(atom);
            }
            Self::All(items) | Self::Any(items) => {
                for item in items {
                    item.collect_atoms(out);
                }
            }
            Self::Not(inner) => inner.collect_atoms(out),
        }
    }

    fn eval_assignment(&self, test_flag: bool, atoms: &[&CfgAtom], mask: usize) -> bool {
        match self {
            Self::Bool(value) => *value,
            Self::Test => test_flag,
            Self::Atom(atom) => atoms
                .binary_search(&atom)
                .is_ok_and(|idx| (mask & (1usize << idx)) != 0),
            Self::All(items) => items
                .iter()
                .all(|item| item.eval_assignment(test_flag, atoms, mask)),
            Self::Any(items) => items
                .iter()
                .any(|item| item.eval_assignment(test_flag, atoms, mask)),
            Self::Not(inner) => !inner.eval_assignment(test_flag, atoms, mask),
        }
    }

    fn eval_kleene(&self, test_flag: bool) -> CfgTruth {
        match self {
            Self::Bool(true) => CfgTruth::True,
            Self::Bool(false) => CfgTruth::False,
            Self::Test => {
                if test_flag {
                    CfgTruth::True
                } else {
                    CfgTruth::False
                }
            }
            Self::Atom(_) => CfgTruth::Unknown,
            Self::All(items) => {
                let mut result = CfgTruth::True;
                for item in items {
                    match item.eval_kleene(test_flag) {
                        CfgTruth::False => return CfgTruth::False,
                        CfgTruth::Unknown => result = CfgTruth::Unknown,
                        CfgTruth::True => {}
                    }
                }
                result
            }
            Self::Any(items) => {
                let mut result = CfgTruth::False;
                for item in items {
                    match item.eval_kleene(test_flag) {
                        CfgTruth::True => return CfgTruth::True,
                        CfgTruth::Unknown => result = CfgTruth::Unknown,
                        CfgTruth::False => {}
                    }
                }
                result
            }
            Self::Not(inner) => match inner.eval_kleene(test_flag) {
                CfgTruth::True => CfgTruth::False,
                CfgTruth::False => CfgTruth::True,
                CfgTruth::Unknown => CfgTruth::Unknown,
            },
        }
    }
}

fn canonical_cfg_path(path: &syn::Path) -> String {
    path.segments
        .iter()
        .map(|segment| segment.ident.unraw().to_string())
        .collect::<Vec<_>>()
        .join("::")
}

fn canonical_cfg_value(expr: &syn::Expr) -> String {
    if let syn::Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(lit),
        ..
    }) = expr
    {
        return lit.value();
    }
    expr.to_token_stream().to_string()
}

fn extract_cfg_predicates_from_meta(meta: &syn::Meta, out: &mut Vec<CfgExpr>) {
    let syn::Meta::List(list) = meta else {
        return;
    };
    if path_is_unraw_ident(&list.path, "cfg") {
        if let Ok(predicate) = syn::parse2::<CfgExpr>(list.tokens.clone()) {
            out.push(predicate);
        }
        return;
    }
    if path_is_unraw_ident(&list.path, "cfg_attr") {
        let Some((cond_tokens, rest_tokens)) = split_first_top_level_comma(&list.tokens) else {
            return;
        };
        let Ok(cond) = syn::parse2::<CfgExpr>(cond_tokens) else {
            return;
        };
        for item_tokens in split_top_level_commas(&rest_tokens) {
            if let Ok(nested_meta) = syn::parse2::<syn::Meta>(item_tokens) {
                let mut inner = Vec::new();
                extract_cfg_predicates_from_meta(&nested_meta, &mut inner);
                for predicate in inner {
                    out.push(CfgExpr::Any(vec![
                        CfgExpr::Not(Box::new(cond.clone())),
                        predicate,
                    ]));
                }
            }
        }
    }
}

/// If `attributes` restrict the item to test builds only (through `#[cfg(...)]`
/// or active `#[cfg_attr(..., cfg(...))]`), returns the 1-based line number of
/// the first attribute that gates it to tests.
pub(crate) fn test_builds_only_line(attributes: &[syn::Attribute]) -> Option<usize> {
    let mut per_attr = Vec::new();
    let mut all_predicates = Vec::new();
    for attr in attributes {
        let mut attr_predicates = Vec::new();
        extract_cfg_predicates_from_meta(&attr.meta, &mut attr_predicates);
        if !attr_predicates.is_empty() {
            let line = attr.pound_token.span.start().line;
            all_predicates.extend(attr_predicates.iter().cloned());
            per_attr.push((line, attr_predicates));
        }
    }
    if all_predicates.is_empty() {
        return None;
    }
    if !CfgPredicate(CfgExpr::All(all_predicates)).needs_test() {
        return None;
    }
    per_attr
        .iter()
        .find_map(|(line, predicates)| {
            CfgPredicate(CfgExpr::All(predicates.clone()))
                .needs_test()
                .then_some(*line)
        })
        .or_else(|| per_attr.first().map(|(line, _)| *line))
}

/// Whether `attributes` hold `#[cfg]` / `#[cfg_attr(..., cfg(...))]`
/// predicates only a test build meets, as `cfg(test)` or `cfg(all(test, …))`:
/// the items no build a user links compiles.
pub(crate) fn test_builds_only(attributes: &[syn::Attribute]) -> bool {
    test_builds_only_line(attributes).is_some()
}

/// Whether the `cfg` predicate holds only when `test` does.
pub(crate) fn needs_test(predicate: &syn::Meta) -> bool {
    CfgPredicate::from_meta(predicate).is_ok_and(|parsed| parsed.needs_test())
}

/// The path a `#[path = "…"]` attribute names.
fn path_attribute(attributes: &[syn::Attribute]) -> Option<String> {
    attributes.iter().find_map(|attribute| {
        let syn::Meta::NameValue(pair) = &attribute.meta else {
            return None;
        };
        if !pair.path.is_ident("path") {
            return None;
        }
        match &pair.value {
            syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(path),
                ..
            }) => Some(path.value()),
            _ => None,
        }
    })
}

/// The `fn` items of a `prop_state_machine!` or `proptest!` invocation, each
/// as the test function it expands to in the invoking module: its attributes,
/// its name and its body (empty for a state machine's `fn name(...);`).
pub(crate) fn parse_proptest_functions(
    tokens: proc_macro2::TokenStream,
) -> syn::Result<Vec<syn::ItemFn>> {
    struct PropertyTests(Vec<syn::ItemFn>);

    impl syn::parse::Parse for PropertyTests {
        fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
            // The `#![proptest_config(…)]` both macros take first.
            input.call(syn::Attribute::parse_inner)?;
            let mut functions = Vec::new();
            while !input.is_empty() {
                let attributes = input.call(syn::Attribute::parse_outer)?;
                input.parse::<syn::Token![fn]>()?;
                let name: syn::Ident = input.parse()?;
                let arguments: proc_macro2::Group = input.parse()?;
                if arguments.delimiter() != proc_macro2::Delimiter::Parenthesis {
                    return Err(syn::Error::new(
                        arguments.span(),
                        "expected the test's arguments",
                    ));
                }
                // A state machine's test ends at `;`, a property test's body is
                // a block.
                let body: syn::Block = if input.peek(syn::Token![;]) {
                    input.parse::<syn::Token![;]>()?;
                    syn::parse_quote!({})
                } else {
                    input.parse()?
                };
                functions.push(syn::parse_quote! {
                    #(#attributes)*
                    fn #name() #body
                });
            }
            Ok(Self(functions))
        }
    }

    syn::parse2::<PropertyTests>(tokens).map(|PropertyTests(functions)| functions)
}

/// The folder `file` sits in.
fn beside(file: &Path) -> PathBuf {
    file.parent().map(Path::to_path_buf).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A crate whose root declares `mod route;` through a `#[path]` to a
    /// file outside `src`, which itself declares `mod hop;`.
    fn crate_with_a_path_attribute() -> tempfile::TempDir {
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("src");
        let shared = folder.path().join("shared");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(
            source.join("lib.rs"),
            "#[path = \"../shared/route.rs\"]\nmod route;\n",
        )
        .unwrap();
        std::fs::write(shared.join("route.rs"), "mod hop;\n").unwrap();
        std::fs::write(shared.join("hop.rs"), "").unwrap();
        folder
    }

    fn first_module(file: &Path) -> syn::ItemMod {
        parse(file)
            .unwrap()
            .items
            .into_iter()
            .find_map(|item| match item {
                syn::Item::Mod(module) => Some(module),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn module_with_a_path_attribute_is_the_file_it_names_holding_its_modules_beside_it() {
        let folder = crate_with_a_path_attribute();
        let lib = folder.path().join("src/lib.rs");
        let shared = folder.path().join("src/../shared");

        let found = module_file(&first_module(&lib), &lib, &Folders::root(&lib)).unwrap();

        assert_eq!(
            found,
            ModuleFile {
                path: shared.join("route.rs"),
                folders: Folders {
                    children: shared.clone(),
                    path_base: shared,
                },
            }
        );
    }

    #[test]
    fn module_a_path_attributes_file_declares_is_found_beside_that_file() {
        let folder = crate_with_a_path_attribute();
        let lib = folder.path().join("src/lib.rs");
        let route = module_file(&first_module(&lib), &lib, &Folders::root(&lib)).unwrap();

        let hop = module_file(&first_module(&route.path), &route.path, &route.folders).unwrap();

        assert_eq!(hop.path, folder.path().join("src/../shared/hop.rs"));
    }

    #[test]
    fn a_cfg_that_also_needs_another_flag_is_test_build_only_but_not_cfg_test_exactly() {
        let item: syn::ItemFn = syn::parse_quote! {
            #[cfg(all(test, unix))]
            fn helper() {}
        };

        assert!(test_builds_only(&item.attrs));
        assert!(!cfg_test_exactly(&item.attrs));
    }

    #[test]
    fn module_without_a_path_attribute_is_its_flat_file_holding_its_modules_in_its_folder() {
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("lib.rs"), "mod route;\n").unwrap();
        std::fs::write(source.join("route.rs"), "").unwrap();
        let lib = source.join("lib.rs");

        let found = module_file(&first_module(&lib), &lib, &Folders::root(&lib)).unwrap();

        assert_eq!(
            found,
            ModuleFile {
                path: source.join("route.rs"),
                folders: Folders {
                    children: source.join("route"),
                    path_base: source,
                },
            }
        );
    }

    #[test]
    fn is_production_rust_excludes_test_and_support_crates() {
        assert!(is_production_rust("crates/goodfetch-engine/src/lib.rs"));
        assert!(is_production_rust(
            "crates/foxhound/goodfetch-frontier/src/queue.rs"
        ));
        assert!(is_production_rust("proving-ground/src/sync.rs"));
        assert!(!is_production_rust("crates/goodfetch-engine/tests/it.rs"));
        assert!(!is_production_rust(
            "crates/goodfetch-engine/src/foo/tests.rs"
        ));
        assert!(!is_production_rust("crates/goodfetch-engine/build.rs"));
        assert!(!is_production_rust(
            "crates/goodfetch-test-support/src/lib.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-test-client/src/journey_steps/j009.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-conformance/src/lib.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-stub-gateway/src/lib.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-simulation/src/lib.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-scripted-model/src/lib.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-recording-gate/src/lib.rs"
        ));
        assert!(!is_production_rust(
            "crates/foxhound/goodfetch-memory-site/src/lib.rs"
        ));
        assert!(!is_production_rust(
            "crates/foxhound/goodfetch-foxhound-compile-fail/src/lib.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-engine/src/generated/types.rs"
        ));
    }

    #[test]
    fn out_of_line_test_mods_tracks_cfg_test_and_cfg_all_test_modules() {
        let lib_file = syn::parse_file(
            r"
            mod prod;
            #[cfg(test)]
            mod metamorphic;
            mod inner {
                #[cfg(all(test, unix))]
                mod nested_test;
            }
            ",
        )
        .unwrap();
        let bridge_file = syn::parse_file(
            r#"
            #[cfg(all(test, target_os = "linux"))]
            mod bridge_sink;
            #[cfg(test)]
            #[path = "custom_tests.rs"]
            mod custom;
            "#,
        )
        .unwrap();

        let mut mods = OutOfLineTestMods::default();
        mods.collect("crates/example/src/lib.rs", &lib_file);
        mods.collect("crates/example/src/bridge.rs", &bridge_file);

        assert!(mods.contains("crates/example/src/metamorphic.rs"));
        assert!(mods.contains("crates/example/src/metamorphic/helper.rs"));
        assert!(mods.contains("crates/example/src/inner/nested_test.rs"));
        assert!(mods.contains("crates/example/src/bridge/bridge_sink.rs"));
        assert!(mods.contains("crates/example/src/bridge/bridge_sink/sub.rs"));
        assert!(mods.contains("crates/example/src/custom_tests.rs"));
        assert!(!mods.contains("crates/example/src/prod.rs"));
    }

    #[rstest::rstest]
    #[case::bare_test("#[cfg(test)] fn f() {}", true)]
    #[case::all_test_true("#[cfg(all(test, true))] fn f() {}", true)]
    #[case::all_true_test("#[cfg(all(true, test))] fn f() {}", true)]
    #[case::all_test_not_miri("#[cfg(all(test, not(miri)))] fn f() {}", true)]
    #[case::any_false_test("#[cfg(any(false, test))] fn f() {}", true)]
    #[case::double_not_test("#[cfg(not(not(test)))] fn f() {}", true)]
    #[case::raw_ident_cfg_test("#[r#cfg(r#all(true, r#test))] fn f() {}", true)]
    #[case::cfg_attr_true_cfg_test("#[cfg_attr(true, cfg(test))] fn f() {}", true)]
    #[case::cfg_attr_all_empty_cfg_test("#[cfg_attr(all(), cfg(test))] fn f() {}", true)]
    #[case::cfg_attr_nested_cfg_test(
        "#[cfg_attr(not(false), cfg_attr(true, cfg(test)))] fn f() {}",
        true
    )]
    #[case::cfg_attr_not_test_cfg_false("#[cfg_attr(not(test), cfg(false))] fn f() {}", true)]
    #[case::cfg_attr_not_test_cfg_any_empty("#[cfg_attr(not(test), cfg(any()))] fn f() {}", true)]
    #[case::cfg_attr_not_test_cfg_not_true(
        "#[cfg_attr(not(test), cfg(not(true)))] fn f() {}",
        true
    )]
    #[case::cfg_attr_tautology_cfg_test(
        "#[cfg_attr(any(unix, not(unix)), cfg(test))] fn f() {}",
        true
    )]
    #[case::split_cfg_attr_partition(
        "#[cfg_attr(unix, cfg(test))] #[cfg_attr(not(unix), cfg(test))] fn f() {}",
        true
    )]
    #[case::not_test("#[cfg(not(test))] fn f() {}", false)]
    #[case::any_unix_test("#[cfg(any(unix, test))] fn f() {}", false)]
    #[case::doctest("#[cfg(doctest)] fn f() {}", false)]
    #[case::feature_test_util("#[cfg(feature = \"test-util\")] fn f() {}", false)]
    #[case::literal_false("#[cfg(false)] fn f() {}", false)]
    #[case::any_empty("#[cfg(any())] fn f() {}", false)]
    #[case::not_true("#[cfg(not(true))] fn f() {}", false)]
    #[case::all_test_false("#[cfg(all(test, false))] fn f() {}", false)]
    #[case::literal_true("#[cfg(true)] fn f() {}", false)]
    #[case::cfg_attr_unix_cfg_test("#[cfg_attr(unix, cfg(test))] fn f() {}", false)]
    #[case::cfg_attr_false_cfg_test("#[cfg_attr(false, cfg(test))] fn f() {}", false)]
    #[case::cfg_attr_test_cfg_false("#[cfg_attr(test, cfg(false))] fn f() {}", false)]
    fn has_cfg_test_handles_bool_literals_negation_and_cfg_attr(
        #[case] source: &str,
        #[case] expected: bool,
    ) {
        let item: syn::ItemFn = syn::parse_str(source).unwrap();
        assert_eq!(has_cfg_test(&item.attrs), expected, "source: {source}");
    }

    #[test]
    fn out_of_line_test_mods_tracks_bool_and_cfg_attr_test_modules() {
        let lib_file = syn::parse_file(
            r"
            #[cfg(all(test, true))]
            mod bool_tests;
            #[cfg_attr(true, cfg(test))]
            mod wrapped_tests;
            #[cfg_attr(not(test), cfg(false))]
            mod negated_tests;
            #[cfg_attr(unix, cfg(test))]
            mod prod_on_windows;
            ",
        )
        .unwrap();

        let mut mods = OutOfLineTestMods::default();
        mods.collect("crates/example/src/lib.rs", &lib_file);

        assert!(mods.contains("crates/example/src/bool_tests.rs"));
        assert!(mods.contains("crates/example/src/wrapped_tests.rs"));
        assert!(mods.contains("crates/example/src/negated_tests.rs"));
        assert!(!mods.contains("crates/example/src/prod_on_windows.rs"));
    }

    #[rstest::rstest]
    #[case::bare_test("test", true)]
    #[case::all_true_test("all(true, test)", true)]
    #[case::any_false_test("any(false, test)", true)]
    #[case::double_not_test("not(not(test))", true)]
    #[case::literal_false("false", true)]
    #[case::any_empty("any()", true)]
    #[case::not_true("not(true)", true)]
    #[case::literal_true("true", false)]
    #[case::all_empty("all()", false)]
    #[case::not_false("not(false)", false)]
    #[case::not_test("not(test)", false)]
    #[case::unix("unix", false)]
    #[case::any_unix_test("any(unix, test)", false)]
    #[case::all_true_unix("all(true, unix)", false)]
    fn cfg_predicate_is_inactive_in_prod_matches_prod_build_semantics(
        #[case] expr: &str,
        #[case] expected: bool,
    ) {
        let predicate: CfgPredicate = syn::parse_str(expr).unwrap();
        assert_eq!(predicate.is_inactive_in_prod(), expected, "expr: {expr}");
    }
}
