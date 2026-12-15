//! Resolve paths in a module's source to the children of the level being checked.
//! Each alias expands in its declaring scope, including through re-exports.
//! The parent applies the import rules to the resulting sets of names.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::ext::IdentExt as _;
use syn::visit::{self, Visit};

use super::{Level, is_path_separator, non_test_items};
use crate::rust_source::{self, cfg_test_exactly, item_attributes};

/// A qualifier uses the type namespace. A `use` can bind both namespaces.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Namespace {
    Type,
    Value,
    Both,
}

/// A binding can shadow a glob without reaching a child of the checked table.
/// Only a known namespace mismatch lets an explicit import yield to a glob.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lookup {
    Unknown,
    WrongNamespace,
    Bound,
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
pub(super) struct Bindings {
    aliases: BTreeMap<String, BTreeSet<Vec<String>>>,
    globs: BTreeSet<Vec<String>>,
    self_crates: BTreeSet<String>,
    declared: BTreeMap<String, Namespace>,
}

impl Bindings {
    fn parameters(signature: &syn::Signature) -> Self {
        let mut bindings = Self::default();
        bindings.visit_signature(signature);
        bindings
    }

    fn patterns<'a>(patterns: impl IntoIterator<Item = &'a syn::Pat>) -> Self {
        let mut bindings = Self::default();
        for pattern in patterns {
            bindings.visit_pat(pattern);
        }
        bindings
    }

    pub(super) fn record(&mut self, item: &syn::Item) {
        let (ident, namespace) = match item {
            syn::Item::Use(item) => {
                let mut path = Vec::new();
                if item.leading_colon.is_some() {
                    path.push("::".to_owned());
                }
                self.record_use(&item.tree, &mut path);
                return;
            }
            syn::Item::ExternCrate(item) if item.ident == "self" => {
                if let Some((_, name)) = &item.rename {
                    self.self_crates.insert(name.unraw().to_string());
                }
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

    /// Retain the module prefix for `{self as name}` and the absolute prefix
    /// for names from the extern prelude.
    fn record_use(&mut self, tree: &syn::UseTree, path: &mut Vec<String>) {
        let (ident, rename) = match tree {
            syn::UseTree::Path(segment) => {
                path.push(segment.ident.unraw().to_string());
                self.record_use(&segment.tree, path);
                path.pop();
                return;
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.record_use(item, path);
                }
                return;
            }
            syn::UseTree::Glob(_) => {
                self.globs.insert(path.clone());
                return;
            }
            syn::UseTree::Name(name) => (&name.ident, None),
            syn::UseTree::Rename(alias) => (&alias.ident, Some(alias.rename.unraw().to_string())),
        };
        if ident != "self" {
            path.push(ident.unraw().to_string());
        }
        if let Some(name) = rename.or_else(|| path.last().cloned()) {
            self.aliases.entry(name).or_default().insert(path.clone());
        }
        if ident != "self" {
            path.pop();
        }
    }
}

impl Visit<'_> for Bindings {
    // Bindings inside a guard expression belong to its own scopes.
    fn visit_expr(&mut self, _: &syn::Expr) {}

    fn visit_pat_ident(&mut self, pattern: &syn::PatIdent) {
        self.declare(&pattern.ident, Namespace::Value);
        visit::visit_pat_ident(self, pattern);
    }

    fn visit_type_param(&mut self, parameter: &syn::TypeParam) {
        self.declare(&parameter.ident, Namespace::Type);
    }
}

/// The path from the root to the table being checked, followed by the
/// caller's modules and lexical blocks. Only modules count towards `super`.
pub(super) struct Scope<'a> {
    table: Vec<&'a str>,
    levels: Vec<&'a Level>,
    blocks: Vec<Bindings>,
    reached: BTreeSet<String>,
}

impl<'a> Scope<'a> {
    pub(super) fn root(root: &'a Level) -> Self {
        Self {
            table: Vec::new(),
            levels: vec![root],
            blocks: Vec::new(),
            reached: BTreeSet::new(),
        }
    }

    pub(super) fn descend(&mut self, module: &str) -> Option<&'a Level> {
        let mut level = self.levels[0];
        for name in module.split("::") {
            let (name, child) = level.modules.get_key_value(name)?;
            self.table.push(name);
            self.levels.push(child);
            level = child;
        }
        Some(level)
    }

    pub(super) fn table(&self) -> (&[&str], &'a Level) {
        (&self.table, self.levels[self.table.len()])
    }

    pub(super) fn glob_targets(&mut self) -> BTreeSet<String> {
        for path in &self.levels[self.table.len()].bindings.globs {
            self.resolve(path, Namespace::Type);
        }
        std::mem::take(&mut self.reached)
    }

    pub(super) fn imports(&mut self, module: &'a Level) -> BTreeSet<String> {
        self.scan(module);
        std::mem::take(&mut self.reached)
    }

    fn scan(&mut self, module: &'a Level) {
        self.levels.push(module);
        self.scan_uses();
        for source in &module.sources {
            for item in non_test_items(&source.syntax.items) {
                // Permanent children already have a Level and are scanned below.
                if !matches!(item, syn::Item::Mod(_)) {
                    self.visit_item(item);
                }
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

    fn with_bindings(&mut self, bindings: Bindings, visit: impl FnOnce(&mut Self)) {
        self.blocks.push(bindings);
        visit(self);
        self.blocks.pop();
    }

    fn bind_pattern(&mut self, pattern: &syn::Pat) {
        if let Some(bindings) = self.blocks.last_mut() {
            bindings.visit_pat(pattern);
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

    fn has_glob(&self) -> bool {
        !self.levels[self.levels.len() - 1].bindings.globs.is_empty()
            || self.blocks.iter().any(|block| !block.globs.is_empty())
    }

    fn scan_path(&mut self, path: &syn::Path, namespace: Namespace) {
        // Named imports already count at the use site. Only a glob can
        // introduce another unqualified name from outside the module.
        if path.segments.len() > 1 || self.has_glob() {
            let mut names: Vec<_> = path
                .segments
                .iter()
                .map(|segment| segment.ident.unraw().to_string())
                .collect();
            if path.leading_colon.is_some() {
                names.insert(0, "::".to_owned());
            }
            self.resolve(&names, namespace);
        }
        visit::visit_path(self, path);
    }

    fn origin<'p>(&self, from: usize, path: &'p [String]) -> Option<(usize, &'p [String])> {
        let module = from.min(self.levels.len() - 1);
        match path.first().map(String::as_str) {
            Some("::") => {
                let aliases = &self.levels[0].bindings.self_crates;
                aliases.contains(path.get(1)?).then(|| (0, &path[2..]))
            }
            Some("crate") => Some((0, &path[1..])),
            Some("self") => Some((module, &path[1..])),
            Some("super") => {
                let up = path.iter().take_while(|name| *name == "super").count();
                Some((module.checked_sub(up)?, &path[up..]))
            }
            _ => Some((from, path)),
        }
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
    ) -> Lookup {
        let Some((from, path)) = self.origin(from, path) else {
            return Lookup::Unknown;
        };
        let Some((name, suffix)) = path.split_first() else {
            return Lookup::Bound;
        };
        let bindings = self.bindings(from);
        if let Some(child) = self
            .levels
            .get(from)
            .and_then(|level| level.modules.get(name))
        {
            if !suffix.is_empty() && self.table.get(from).is_some_and(|child| name == child) {
                return self.follow(from + 1, suffix, namespace, expanding, reached);
            }
            if !suffix.is_empty() {
                let member = self.member(from, child, suffix, namespace, expanding);
                if from == self.table.len() && member != Lookup::WrongNamespace {
                    reached.insert(name.clone());
                }
                return member;
            }
            if from == self.table.len() && namespace != Namespace::Value {
                reached.insert(name.clone());
            }
        }
        let wanted = namespace.for_head(suffix);
        let mut result = match bindings.declared.get(name) {
            Some(declared) if declared.includes(wanted) => return Lookup::Bound,
            Some(_) if wanted == Namespace::Both => Lookup::Bound,
            Some(_) => Lookup::WrongNamespace,
            None => Lookup::Unknown,
        };
        if bindings.self_crates.contains(name) && wanted == Namespace::Type {
            return self.follow(0, suffix, namespace, expanding, reached);
        }
        let binding = (from, name.clone());
        if !expanding.insert(binding.clone()) {
            return Lookup::Unknown;
        }
        if let Some(origins) = bindings.aliases.get(name) {
            if result != Lookup::Bound {
                result = Lookup::WrongNamespace;
            }
            for origin in origins {
                let resolved = self.follow(
                    from,
                    &[origin.as_slice(), suffix].concat(),
                    namespace,
                    expanding,
                    reached,
                );
                // An external declaration's namespace is opaque without a build.
                if resolved != Lookup::WrongNamespace {
                    result = Lookup::Bound;
                }
            }
        }
        if result != Lookup::Bound {
            for glob in &bindings.globs {
                let resolved = self.follow(
                    from,
                    &[glob.as_slice(), path].concat(),
                    namespace,
                    expanding,
                    reached,
                );
                if resolved == Lookup::Bound {
                    result = Lookup::Bound;
                }
            }
        }
        if result != Lookup::Bound {
            if from >= self.levels.len() {
                let outer = self.follow(from - 1, path, namespace, expanding, reached);
                if outer != Lookup::Unknown {
                    result = outer;
                }
            } else if self.levels[0].bindings.self_crates.contains(name)
                && wanted == Namespace::Type
            {
                // Only a root `extern crate` is visible in descendant modules.
                result = self.follow(0, suffix, namespace, expanding, reached);
            }
        }
        expanding.remove(&binding);
        result
    }

    /// Once the path leaves the table's ancestry we still need the member's
    /// namespace, including through aliases. Its own imports belong to it.
    fn member(
        &self,
        parent: usize,
        child: &Level,
        path: &[String],
        namespace: Namespace,
        expanding: &mut BTreeSet<(usize, String)>,
    ) -> Lookup {
        let mut scope = Scope::root(self.levels[0]);
        scope.levels.extend_from_slice(&self.levels[1..=parent]);
        scope.levels.push(child);
        scope.follow(parent + 1, path, namespace, expanding, &mut BTreeSet::new())
    }
}

impl<'ast> Visit<'ast> for Scope<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if !matches!(item, syn::Item::Use(_)) && !cfg_test_exactly(item_attributes(item)) {
            visit::visit_item(self, item);
        }
    }

    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        let Some((_, items)) = &module.content else {
            return;
        };
        // A module inside a block has a new item scope. Its `super` is the
        // enclosing module, and it captures none of the block's bindings.
        let mut local = Level::default();
        for item in non_test_items(items) {
            local.bindings.record(item);
        }
        let mut scope = Scope {
            table: self.table.clone(),
            levels: self.levels.clone(),
            blocks: Vec::new(),
            reached: BTreeSet::new(),
        };
        scope.levels.push(&local);
        scope.scan_uses();
        for item in non_test_items(items) {
            scope.visit_item(item);
        }
        self.reached.extend(scope.reached);
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.with_bindings(Bindings::parameters(&item.sig), |scope| {
            visit::visit_item_fn(scope, item);
        });
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if !cfg_test_exactly(rust_source::impl_item_attributes(item)) {
            visit::visit_impl_item(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.with_bindings(Bindings::parameters(&item.sig), |scope| {
            visit::visit_impl_item_fn(scope, item);
        });
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if !cfg_test_exactly(rust_source::trait_item_attributes(item)) {
            visit::visit_trait_item(self, item);
        }
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.with_bindings(Bindings::parameters(&item.sig), |scope| {
            visit::visit_trait_item_fn(scope, item);
        });
    }

    fn visit_expr_closure(&mut self, expr: &'ast syn::ExprClosure) {
        self.with_bindings(Bindings::patterns(&expr.inputs), |scope| {
            visit::visit_expr_closure(scope, expr);
        });
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        self.with_bindings(Bindings::patterns([&arm.pat]), |scope| {
            visit::visit_arm(scope, arm);
        });
    }

    fn visit_expr_for_loop(&mut self, expr: &'ast syn::ExprForLoop) {
        for attribute in &expr.attrs {
            self.visit_attribute(attribute);
        }
        self.visit_pat(&expr.pat);
        self.visit_expr(&expr.expr);
        self.with_bindings(Bindings::patterns([&*expr.pat]), |scope| {
            scope.visit_block(&expr.body);
        });
    }

    fn visit_expr_if(&mut self, expr: &'ast syn::ExprIf) {
        for attribute in &expr.attrs {
            self.visit_attribute(attribute);
        }
        self.with_bindings(Bindings::default(), |scope| {
            scope.visit_expr(&expr.cond);
            scope.visit_block(&expr.then_branch);
        });
        if let Some((_, otherwise)) = &expr.else_branch {
            self.visit_expr(otherwise);
        }
    }

    fn visit_expr_while(&mut self, expr: &'ast syn::ExprWhile) {
        self.with_bindings(Bindings::default(), |scope| {
            visit::visit_expr_while(scope, expr);
        });
    }

    fn visit_expr_let(&mut self, expr: &'ast syn::ExprLet) {
        // A let chain sees earlier patterns, but never its own initializer.
        visit::visit_expr_let(self, expr);
        self.bind_pattern(&expr.pat);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        // The binding shadows a glob only after its initializer.
        visit::visit_local(self, local);
        self.bind_pattern(&local.pat);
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
        self.with_bindings(bindings, |scope| {
            scope.scan_uses();
            visit::visit_block(scope, block);
        });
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

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        // Rust arguments can themselves introduce bindings. Leave custom
        // macro grammars to the token scan when they are not expressions.
        type Arguments = syn::punctuated::Punctuated<syn::Expr, syn::Token![,]>;
        if (self.has_glob() || !self.levels[0].bindings.self_crates.is_empty())
            && let Ok(arguments) = mac.parse_body_with(Arguments::parse_terminated)
        {
            self.visit_path(&mac.path);
            for argument in &arguments {
                // In `label = expr` only the expression reads a value.
                if let syn::Expr::Assign(named) = argument
                    && matches!(&*named.left, syn::Expr::Path(label) if label.path.get_ident().is_some())
                {
                    self.visit_expr(&named.right);
                } else {
                    self.visit_expr(argument);
                }
            }
        } else {
            visit::visit_macro(self, mac);
        }
    }

    fn visit_token_stream(&mut self, stream: &'ast TokenStream) {
        scan_tokens(stream.clone(), self);
    }
}

/// Inspect unparsed paths inside macros too.
fn scan_tokens(stream: TokenStream, scope: &mut Scope<'_>) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    for (index, token) in tokens.iter().enumerate() {
        let TokenTree::Ident(ident) = token else {
            if let TokenTree::Group(group) = token {
                scan_tokens(group.stream(), scope);
            }
            continue;
        };
        let after_separator = index > 1 && is_path_separator(&tokens, index - 2);
        if after_separator && index > 2 && matches!(tokens[index - 3], TokenTree::Ident(_)) {
            continue;
        }
        if is_path_separator(&tokens, index + 1) {
            let mut prefix = Vec::new();
            if after_separator {
                prefix.push("::".to_owned());
            }
            record_targets(&tokens, index, &mut prefix, &mut |path| {
                scope.resolve(path, Namespace::Both);
            });
        } else if scope.has_glob()
            && !after_separator
            && matches!(tokens.get(index + 1), Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Parenthesis)
            && !(index > 0
                && matches!(&tokens[index - 1], TokenTree::Punct(p) if p.as_char() == '.'))
        {
            scope.resolve(&[ident.unraw().to_string()], Namespace::Value);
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
