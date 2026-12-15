//! The Mask writers check (spec #564): every production Rust module in the
//! Products' crates that holds a writer is registered with how it meets the
//! `Mask`, in `crates/goodfetch-engine/src/mask/writers.toml`. Each place
//! production code opens a file (`OpenOptions::new`, `File::options`,
//! `File::create`, `File::create_new`), writes or copies one whole
//! (`fs::write`, `fs::copy`, `durable::replace`), creates a temporary file
//! (`tempfile::tempfile`, `tempfile::tempfile_in`, `NamedTempFile::new` /
//! `new_in` / `with_prefix` / `with_prefix_in` / `with_suffix` /
//! `with_suffix_in`, or `tempfile::Builder` `.tempfile` / `.tempfile_in` /
//! `.make` / `.make_in`), gives the `tracing` subscriber a writer
//! (`.with_writer`), takes stdout or stderr (`io::stdout`, `io::stderr`),
//! creates a SQLite table (`CREATE TABLE`), or writes a Connection's lines
//! (`fn write_lines`) is found via `syn` AST traversal (resolving `use`
//! imports/aliases, UFCS paths, and bound `tempfile::Builder` locals, while
//! skipping comments, doc comments, `#[cfg(test)]` / `#[cfg(all(test, ...))]`
//! items/expressions/arms, and out-of-line test modules) and must be listed,
//! so a new writer module cannot skip the `Mask` unseen.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use serde::Deserialize;
use syn::parse::Parser as _;
use syn::visit::{self, Visit};

use crate::check::Finding;
use crate::rust_source::{
    OutOfLineTestMods, UseAliases, expr_attributes, has_cfg_test, impl_item_attributes,
    is_production_rust, item_attributes, trait_item_attributes,
};
use crate::tree;

/// The list, from the root.
const LIST: &str = "crates/goodfetch-engine/src/mask/writers.toml";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    writer: Vec<Writer>,
}

/// One production file holding writers.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Writer {
    path: String,
    /// How its writers meet the `Mask`.
    how: String,
}

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let text =
        std::fs::read_to_string(root.join(LIST)).with_context(|| format!("reading {LIST}"))?;
    let list: List = toml::from_str(&text).with_context(|| format!("reading {LIST}"))?;
    let mut found = found(root)?;
    let mut findings = Vec::new();
    for writer in &list.writer {
        if !found.remove(&writer.path) {
            findings.push(Finding::new(
                "mask-writer-gone",
                &writer.path,
                format!("{LIST} lists it, and it holds no production writer now: remove its entry"),
            ));
        } else if writer.how.trim().is_empty() {
            findings.push(Finding::new(
                "mask-writer-unexplained",
                &writer.path,
                format!("{LIST} does not say how it meets the `Mask`"),
            ));
        }
    }
    findings.extend(found.into_iter().map(|path| {
        Finding::new(
            "mask-writer-unlisted",
            path,
            format!(
                "it holds writers {LIST} does not list: add it, saying how they meet the `Mask`"
            ),
        )
    }));
    Ok(findings)
}

/// Each production file under `crates/` holding at least one writer in
/// non-test AST items.
fn found(root: &Path) -> Result<BTreeSet<String>> {
    let mut parsed = Vec::new();
    let mut out_of_line_tests = OutOfLineTestMods::default();
    for path in tree::files(root, "crates")? {
        if !is_production_rust(&path) {
            continue;
        }
        let source =
            std::fs::read_to_string(root.join(&path)).with_context(|| format!("reading {path}"))?;
        let file = syn::parse_file(&source).with_context(|| format!("parsing {path}"))?;
        out_of_line_tests.collect(&path, &file);
        parsed.push((path, file));
    }

    let mut found = BTreeSet::new();
    for (path, file) in &parsed {
        if out_of_line_tests.contains(path) {
            continue;
        }
        let mut detector = Detector::default();
        detector.visit_file(file);
        if detector.found {
            found.insert(path.clone());
        }
    }
    Ok(found)
}

#[derive(Default)]
struct Detector {
    found: bool,
    aliases: UseAliases,
    builder_vars: Vec<BTreeSet<String>>,
}

impl Detector {
    fn is_builder_var(&self, ident: &str) -> bool {
        self.builder_vars
            .iter()
            .rev()
            .any(|set| set.contains(ident))
    }

    fn has_any_builder_var(&self) -> bool {
        self.builder_vars.iter().any(|set| !set.is_empty())
    }

    fn push_fn_builder_params(&mut self, sig: &syn::Signature) {
        let mut vars = BTreeSet::new();
        for input in &sig.inputs {
            if let syn::FnArg::Typed(pat_type) = input
                && self.type_is_tempfile_builder(&pat_type.ty)
            {
                collect_pat_idents(&pat_type.pat, &mut vars);
            }
        }
        self.builder_vars.push(vars);
    }

    fn type_is_tempfile_builder(&self, ty: &syn::Type) -> bool {
        let mut current = ty;
        loop {
            match current {
                syn::Type::Reference(reference) => current = &reference.elem,
                syn::Type::Paren(paren) => current = &paren.elem,
                syn::Type::Group(group) => current = &group.elem,
                _ => break,
            }
        }
        let syn::Type::Path(type_path) = current else {
            return false;
        };
        self.aliases
            .resolve_qself_candidates(type_path.qself.as_ref(), &type_path.path)
            .iter()
            .any(|candidate| is_tempfile_builder_type_path(candidate))
    }

    fn is_tempfile_builder_ctor(&self, expr: &syn::Expr) -> bool {
        let inner = unwrap_parens(expr);
        let syn::Expr::Path(path) = inner else {
            return false;
        };
        self.aliases
            .resolve_qself_candidates(path.qself.as_ref(), &path.path)
            .iter()
            .any(|candidate| is_tempfile_builder_ctor_path(candidate))
    }

    fn receiver_chain_uses_tempfile_builder(&self, expr: &syn::Expr) -> bool {
        let mut current = expr;
        loop {
            match current {
                syn::Expr::Group(group) => current = &group.expr,
                syn::Expr::Paren(paren) => current = &paren.expr,
                syn::Expr::Reference(reference) => current = &reference.expr,
                syn::Expr::MethodCall(call) => current = &call.receiver,
                syn::Expr::Call(call) => return self.is_tempfile_builder_ctor(&call.func),
                syn::Expr::Path(path) => {
                    return path.qself.is_none()
                        && path
                            .path
                            .get_ident()
                            .is_some_and(|ident| self.is_builder_var(&ident.to_string()));
                }
                _ => return false,
            }
        }
    }

    fn expr_is_create_hidden(&self, expr: &syn::Expr) -> bool {
        let inner = unwrap_parens(expr);
        let syn::Expr::Path(path) = inner else {
            return false;
        };
        self.aliases
            .resolve_qself_candidates(path.qself.as_ref(), &path.path)
            .iter()
            .any(|candidate| candidate.last().map(String::as_str) == Some("create_hidden"))
    }

    fn path_candidates_are_writer(candidates: &[Vec<String>]) -> bool {
        candidates.iter().any(|candidate| is_writer_path(candidate))
    }

    fn scan_macro_tokens(&mut self, tokens: proc_macro2::TokenStream) {
        if self.found {
            return;
        }
        if let Ok(stmts) = syn::Block::parse_within.parse2(tokens.clone()) {
            self.aliases.push_stmts(&stmts);
            self.builder_vars.push(BTreeSet::new());
            for stmt in &stmts {
                self.visit_stmt(stmt);
                if self.found {
                    break;
                }
            }
            self.builder_vars.pop();
            self.aliases.pop();
            return;
        }

        let trees: Vec<proc_macro2::TokenTree> = tokens.into_iter().collect();
        for (idx, tree) in trees.iter().enumerate() {
            if self.found {
                return;
            }
            match tree {
                proc_macro2::TokenTree::Group(group) => self.scan_macro_tokens(group.stream()),
                proc_macro2::TokenTree::Literal(literal) => {
                    if let syn::Lit::Str(text) = syn::Lit::new(literal.clone())
                        && text.value().contains("CREATE TABLE")
                    {
                        self.found = true;
                        return;
                    }
                }
                proc_macro2::TokenTree::Punct(punct) if punct.as_char() == '.' => {
                    if matches!(
                        trees.get(idx + 1),
                        Some(proc_macro2::TokenTree::Ident(method))
                            if method == "with_writer"
                                || method == "tempfile"
                                || method == "tempfile_in"
                    ) {
                        self.found = true;
                        return;
                    }
                    if matches!(
                        trees.get(idx + 1),
                        Some(proc_macro2::TokenTree::Ident(method))
                            if method == "make" || method == "make_in"
                    ) && (self.has_any_builder_var()
                        || token_stream_mentions_builder_or_hidden(&trees, &self.aliases))
                    {
                        self.found = true;
                        return;
                    }
                }
                proc_macro2::TokenTree::Ident(ident) => {
                    if ident == "fn"
                        && matches!(
                            trees.get(idx + 1),
                            Some(proc_macro2::TokenTree::Ident(name)) if name == "write_lines"
                        )
                    {
                        self.found = true;
                        return;
                    }
                    if matches!(
                        trees.get(idx + 1),
                        Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
                    ) && matches!(
                        trees.get(idx + 2),
                        Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
                    ) && let Some(proc_macro2::TokenTree::Ident(next)) = trees.get(idx + 3)
                    {
                        let raw = vec![ident.to_string(), next.to_string()];
                        let candidates = self.aliases.resolve_candidates(&raw);
                        if Self::path_candidates_are_writer(&candidates) {
                            self.found = true;
                            return;
                        }
                    } else {
                        let raw = vec![ident.to_string()];
                        let candidates = self.aliases.resolve_candidates(&raw);
                        if Self::path_candidates_are_writer(&candidates) {
                            self.found = true;
                            return;
                        }
                    }
                }
                proc_macro2::TokenTree::Punct(_) => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for Detector {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if self.found || has_cfg_test(&file.attrs) {
            return;
        }
        self.aliases.push_items(&file.items);
        self.builder_vars.push(BTreeSet::new());
        visit::visit_file(self, file);
        self.builder_vars.pop();
        self.aliases.pop();
    }

    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {
        // Ignore doc comments (`#[doc = "..."]`) and lint/expect attributes.
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        if self.found || has_cfg_test(item_attributes(item)) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if self.found || has_cfg_test(&item.attrs) {
            return;
        }
        if let Some((_, items)) = &item.content {
            self.aliases.push_items(items);
            self.builder_vars.push(BTreeSet::new());
            visit::visit_item_mod(self, item);
            self.builder_vars.pop();
            self.aliases.pop();
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if self.found || has_cfg_test(impl_item_attributes(item)) {
            return;
        }
        visit::visit_impl_item(self, item);
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if self.found || has_cfg_test(trait_item_attributes(item)) {
            return;
        }
        visit::visit_trait_item(self, item);
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        if self.found {
            return;
        }
        self.aliases.push_stmts(&block.stmts);
        self.builder_vars.push(BTreeSet::new());
        visit::visit_block(self, block);
        self.builder_vars.pop();
        self.aliases.pop();
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if self.found || has_cfg_test(&local.attrs) {
            return;
        }
        let pat_is_builder = matches!(
            &local.pat,
            syn::Pat::Type(typed) if self.type_is_tempfile_builder(&typed.ty)
        );
        let init_is_builder = local
            .init
            .as_ref()
            .is_some_and(|init| self.receiver_chain_uses_tempfile_builder(&init.expr));
        if (pat_is_builder || init_is_builder)
            && let Some(scope) = self.builder_vars.last_mut()
        {
            collect_pat_idents(&local.pat, scope);
        }
        visit::visit_local(self, local);
    }

    fn visit_stmt_macro(&mut self, mac: &'ast syn::StmtMacro) {
        if self.found || has_cfg_test(&mac.attrs) {
            return;
        }
        visit::visit_stmt_macro(self, mac);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if self.found || has_cfg_test(&arm.attrs) {
            return;
        }
        visit::visit_arm(self, arm);
    }

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        if self.found || has_cfg_test(expr_attributes(expr)) {
            return;
        }
        visit::visit_expr(self, expr);
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if item.sig.ident == "write_lines" {
            self.found = true;
            return;
        }
        self.push_fn_builder_params(&item.sig);
        visit::visit_item_fn(self, item);
        self.builder_vars.pop();
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if item.sig.ident == "write_lines" {
            self.found = true;
            return;
        }
        self.push_fn_builder_params(&item.sig);
        visit::visit_impl_item_fn(self, item);
        self.builder_vars.pop();
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if item.sig.ident == "write_lines" {
            self.found = true;
            return;
        }
        self.push_fn_builder_params(&item.sig);
        visit::visit_trait_item_fn(self, item);
        self.builder_vars.pop();
    }

    fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
        if self.found {
            return;
        }
        let candidates = self
            .aliases
            .resolve_qself_candidates(expr.qself.as_ref(), &expr.path);
        if Self::path_candidates_are_writer(&candidates) {
            self.found = true;
            return;
        }
        visit::visit_expr_path(self, expr);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if self.found {
            return;
        }
        if call.method == "with_writer"
            || call.method == "tempfile"
            || call.method == "tempfile_in"
            || ((call.method == "make" || call.method == "make_in")
                && (self.receiver_chain_uses_tempfile_builder(&call.receiver)
                    || call.args.iter().any(|arg| self.expr_is_create_hidden(arg))))
        {
            self.found = true;
            return;
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_lit_str(&mut self, lit: &'ast syn::LitStr) {
        if lit.value().contains("CREATE TABLE") {
            self.found = true;
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.found {
            return;
        }
        self.scan_macro_tokens(mac.tokens.clone());
        if !self.found {
            visit::visit_macro(self, mac);
        }
    }
}

fn unwrap_parens(mut expr: &syn::Expr) -> &syn::Expr {
    loop {
        match expr {
            syn::Expr::Group(group) => expr = &group.expr,
            syn::Expr::Paren(paren) => expr = &paren.expr,
            _ => break,
        }
    }
    expr
}

fn collect_pat_idents(pat: &syn::Pat, out: &mut BTreeSet<String>) {
    match pat {
        syn::Pat::Ident(ident) => {
            out.insert(ident.ident.to_string());
        }
        syn::Pat::Type(typed) => collect_pat_idents(&typed.pat, out),
        syn::Pat::Paren(paren) => collect_pat_idents(&paren.pat, out),
        syn::Pat::Reference(reference) => collect_pat_idents(&reference.pat, out),
        _ => {}
    }
}

fn is_writer_path(segments: &[String]) -> bool {
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    matches!(
        slices.as_slice(),
        [.., "OpenOptions", "new"]
            | [.., "File", "options" | "create" | "create_new"]
            | [.., "fs", "write" | "copy"]
            | [.., "durable", "replace"]
            | [.., "tempfile", "tempfile" | "tempfile_in"]
            | [
                ..,
                "NamedTempFile",
                "new"
                    | "new_in"
                    | "with_prefix"
                    | "with_prefix_in"
                    | "with_suffix"
                    | "with_suffix_in"
            ]
            | [.., "create_hidden"]
            | [.., "io", "stdout" | "stderr"]
    )
}

fn is_tempfile_builder_type_path(segments: &[String]) -> bool {
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    matches!(slices.as_slice(), [.., "tempfile", "Builder"] | ["Builder"])
}

fn is_tempfile_builder_ctor_path(segments: &[String]) -> bool {
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    matches!(slices.as_slice(), [.., "Builder", "new" | "default"])
}

fn token_stream_mentions_builder_or_hidden(
    trees: &[proc_macro2::TokenTree],
    aliases: &UseAliases,
) -> bool {
    trees.iter().any(|tree| match tree {
        proc_macro2::TokenTree::Ident(ident) => {
            let name = ident.to_string();
            name == "Builder"
                || name == "create_hidden"
                || aliases.resolve_candidates(&[name]).iter().any(|resolved| {
                    is_tempfile_builder_type_path(resolved)
                        || resolved.last().map(String::as_str) == Some("create_hidden")
                })
        }
        proc_macro2::TokenTree::Group(group) => {
            let nested: Vec<proc_macro2::TokenTree> = group.stream().into_iter().collect();
            token_stream_mentions_builder_or_hidden(&nested, aliases)
        }
        proc_macro2::TokenTree::Punct(_) | proc_macro2::TokenTree::Literal(_) => false,
    })
}

#[cfg(test)]
mod tests {
    use syn::visit::Visit as _;

    use super::Detector;

    fn detects(source: &str) -> bool {
        let file = syn::parse_file(source).expect("parse fixture");
        let mut detector = Detector::default();
        detector.visit_file(&file);
        detector.found
    }

    #[test]
    fn durable_replace_is_detected() {
        assert!(detects(
            "fn save(p: &Path, b: &[u8]) { crate::durable::replace(p, b).unwrap(); }"
        ));
    }

    #[test]
    fn fs_copy_is_detected() {
        assert!(detects(
            "fn duplicate(a: &Path, b: &Path) { std::fs::copy(a, b).unwrap(); }"
        ));
    }

    #[test]
    fn import_and_alias_writers_are_detected() {
        assert!(detects(
            "use std::fs::copy as c; fn f(a: &Path, b: &Path) { let _ = c(a, b); }"
        ));
        assert!(detects(
            "use std::fs::copy; fn f(a: &Path, b: &Path) { let _ = copy(a, b); }"
        ));
        assert!(detects(
            "use crate::durable::replace; fn f(p: &Path, b: &[u8]) { let _ = replace(p, b); }"
        ));
        assert!(detects(
            "use std::fs as f; fn g(a: &Path, b: &Path) { let _ = f::copy(a, b); }"
        ));
        assert!(detects(
            "use tempfile::NamedTempFile as Tmp; fn f(d: &Path) { let _ = Tmp::new_in(d); }"
        ));
        assert!(detects(
            "use tempfile::Builder as B; fn f(d: &Path) { let _ = B::new().make_in(d, |p| std::fs::File::open(p)); }"
        ));
    }

    #[test]
    fn tempfile_free_functions_and_named_temp_file_constructors_are_detected() {
        assert!(detects("fn tmp() { let _ = tempfile::tempfile(); }"));
        assert!(detects(
            "fn tmp_in(d: &Path) { let _ = tempfile::tempfile_in(d); }"
        ));
        assert!(detects(
            "use tempfile::tempfile as tf; fn tmp() { let _ = tf(); }"
        ));
        assert!(detects(
            "fn stage(dir: &Path) { let _ = tempfile::NamedTempFile::new_in(dir); }"
        ));
        assert!(detects(
            "fn stage_default() { let _ = NamedTempFile::new(); }"
        ));
        assert!(detects(
            "fn stage_prefix(d: &Path) { let _ = NamedTempFile::with_prefix_in(\"p\", d); }"
        ));
        assert!(detects(
            "fn stage_suffix() { let _ = NamedTempFile::with_suffix(\".tmp\"); }"
        ));
    }

    #[test]
    fn tempfile_builder_file_methods_are_detected_while_tempdir_is_ignored() {
        assert!(detects(
            "fn stage(dir: &Path) { let _ = tempfile::Builder::new().prefix(\".p\").tempfile_in(dir); }"
        ));
        assert!(detects(
            "fn save(dir: &Path) { let _ = tempfile::Builder::new().make_in(dir, create_hidden); }"
        ));
        assert!(detects(
            "fn bound(d: &Path) { let mut b = tempfile::Builder::new(); b.prefix(\".p\"); let _ = b.make_in(d, |p| std::fs::File::open(p)); }"
        ));
        assert!(detects(
            "fn def(d: &Path) { let _ = tempfile::Builder::default().make_in(d, |p| std::fs::File::open(p)); }"
        ));
        assert!(!detects(
            "fn mk_dir(dir: &Path) { let _ = tempfile::Builder::new().prefix(\"d-\").tempdir_in(dir); }"
        ));
        assert!(!detects(
            "fn unrelated_make(x: &BuilderLike) { let _ = x.make_in(1, 2); }"
        ));
    }

    #[test]
    fn ufcs_higher_order_and_macro_writers_are_detected() {
        assert!(detects(
            "fn ufcs(p: &Path) { let _ = <std::fs::File>::create(p); }"
        ));
        assert!(detects(
            "fn map_create(paths: Vec<&Path>) { let _ = paths.into_iter().map(std::fs::File::create); }"
        ));
        assert!(detects(
            "async fn run(p: &Path) { tokio::select! { _ = async { let _ = durable::replace(p, b\"x\"); } => {} } }"
        ));
        assert!(detects(
            "async fn run(p: &Path) { tokio::select! { _ = async { let _ = create_hidden(p); } => {} } }"
        ));
    }

    #[test]
    fn cfg_test_items_expressions_and_arms_are_ignored() {
        assert!(!detects(
            "#[cfg(test)] mod tests { fn t(p: &Path) { let _ = durable::replace(p, b\"x\"); } }"
        ));
        assert!(!detects(
            "fn prod() { #[cfg(test)] { let _ = std::fs::write(\"x\", \"y\"); } }"
        ));
        assert!(!detects(
            "fn prod(flag: bool) { match flag { #[cfg(test)] true => { let _ = std::fs::write(\"x\", \"y\"); } _ => {} } }"
        ));
    }
}
