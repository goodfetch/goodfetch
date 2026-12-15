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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail};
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
const NON_PRODUCTION_PATHS: [&str; 19] = [
    "/tests/",
    "/benches/",
    "/examples/",
    "/fuzz/",
    "/build/",
    "/generated/",
    "-compile-fail/",
    "crates/goodfetch-test-support/",
    "crates/goodfetch-test-client/",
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

/// Whether `attributes` hold a `#[cfg]` only a test build meets, as
/// `cfg(test)` or `cfg(all(test, …))`: the items no build a user links
/// compiles.
pub(crate) fn test_builds_only(attributes: &[syn::Attribute]) -> bool {
    attributes.iter().any(|attribute| {
        attribute.path().is_ident("cfg")
            && attribute
                .parse_args::<syn::Meta>()
                .is_ok_and(|predicate| needs_test(&predicate))
    })
}

/// Whether the `cfg` predicate holds only when `test` does.
pub(crate) fn needs_test(predicate: &syn::Meta) -> bool {
    match predicate {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::List(list) => {
            let Ok(nested) =
                list.parse_args_with(Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
            else {
                return false;
            };
            if list.path.is_ident("all") {
                nested.iter().any(needs_test)
            } else if list.path.is_ident("any") {
                !nested.is_empty() && nested.iter().all(needs_test)
            } else {
                false
            }
        }
        syn::Meta::NameValue(_) => false,
    }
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
}
