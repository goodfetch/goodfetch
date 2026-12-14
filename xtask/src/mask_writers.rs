//! The Mask writers check (spec #564): every production Rust module in the
//! Products' crates that holds a writer is registered with how it meets the
//! `Mask`, in `crates/goodfetch-engine/src/mask/writers.toml`. Each place
//! production code opens a file (`OpenOptions::new`, `File::options`,
//! `File::create`, `File::create_new`), writes or copies one whole
//! (`fs::write`, `fs::copy`, `durable::replace`), creates a temporary file
//! (`NamedTempFile::new`, `NamedTempFile::new_in`, or `tempfile::Builder`
//! `.tempfile`/`.tempfile_in`/`.make`/`.make_in`), gives the `tracing`
//! subscriber a writer (`.with_writer`), takes stdout or stderr
//! (`io::stdout`, `io::stderr`), creates a SQLite table (`CREATE TABLE`), or
//! writes a Connection's lines (`fn write_lines`) is found via `syn` AST
//! traversal (skipping comments, doc comments, `#[cfg(test)]` /
//! `#[cfg(all(test, ...))]` items, and out-of-line test modules) and must be
//! listed, so a new writer module cannot skip the `Mask` unseen.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use serde::Deserialize;
use syn::visit::{self, Visit};

use crate::check::Finding;
use crate::rust_source::{
    OutOfLineTestMods, has_cfg_test, impl_item_attributes, is_production_rust, item_attributes,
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
        let mut detector = Detector { found: false };
        detector.visit_file(file);
        if detector.found {
            found.insert(path.clone());
        }
    }
    Ok(found)
}

struct Detector {
    found: bool,
}

impl Detector {
    fn scan_macro_tokens(&mut self, tokens: proc_macro2::TokenStream) {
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
                    ) && token_stream_mentions_builder_or_hidden(&trees)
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
                        let first = ident.to_string();
                        let second = next.to_string();
                        if matches!(
                            (first.as_str(), second.as_str()),
                            ("OpenOptions", "new")
                                | ("File", "options" | "create" | "create_new")
                                | ("fs", "write" | "copy")
                                | ("durable", "replace")
                                | ("NamedTempFile", "new" | "new_in")
                                | ("io", "stdout" | "stderr")
                        ) {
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
        visit::visit_file(self, file);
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

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if self.found || has_cfg_test(&local.attrs) {
            return;
        }
        visit::visit_local(self, local);
    }

    fn visit_stmt_macro(&mut self, mac: &'ast syn::StmtMacro) {
        if self.found || has_cfg_test(&mac.attrs) {
            return;
        }
        visit::visit_stmt_macro(self, mac);
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if item.sig.ident == "write_lines" {
            self.found = true;
            return;
        }
        visit::visit_item_fn(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if item.sig.ident == "write_lines" {
            self.found = true;
            return;
        }
        visit::visit_impl_item_fn(self, item);
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if item.sig.ident == "write_lines" {
            self.found = true;
            return;
        }
        visit::visit_trait_item_fn(self, item);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if self.found {
            return;
        }
        if is_writer_call(&call.func) {
            self.found = true;
            return;
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if self.found {
            return;
        }
        if call.method == "with_writer"
            || call.method == "tempfile"
            || call.method == "tempfile_in"
            || ((call.method == "make" || call.method == "make_in")
                && (receiver_chain_uses_tempfile_builder(&call.receiver)
                    || call.args.iter().any(expr_is_create_hidden)))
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

fn trait_item_attributes(item: &syn::TraitItem) -> &[syn::Attribute] {
    match item {
        syn::TraitItem::Const(item) => &item.attrs,
        syn::TraitItem::Fn(item) => &item.attrs,
        syn::TraitItem::Type(item) => &item.attrs,
        syn::TraitItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

fn is_writer_call(expr: &syn::Expr) -> bool {
    let mut inner = expr;
    loop {
        match inner {
            syn::Expr::Group(group) => inner = &group.expr,
            syn::Expr::Paren(paren) => inner = &paren.expr,
            _ => break,
        }
    }
    let syn::Expr::Path(path) = inner else {
        return false;
    };
    let segments: Vec<String> = path
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    matches!(
        slices.as_slice(),
        [.., "OpenOptions", "new"]
            | [.., "File", "options" | "create" | "create_new"]
            | [.., "fs", "write" | "copy"]
            | [.., "durable", "replace"]
            | [.., "NamedTempFile", "new" | "new_in"]
            | [.., "create_hidden"]
            | [.., "io", "stdout" | "stderr"]
    )
}

fn receiver_chain_uses_tempfile_builder(expr: &syn::Expr) -> bool {
    let mut current = expr;
    loop {
        match current {
            syn::Expr::Group(group) => current = &group.expr,
            syn::Expr::Paren(paren) => current = &paren.expr,
            syn::Expr::Reference(reference) => current = &reference.expr,
            syn::Expr::MethodCall(call) => current = &call.receiver,
            syn::Expr::Call(call) => return is_tempfile_builder_new(&call.func),
            _ => return false,
        }
    }
}

fn is_tempfile_builder_new(expr: &syn::Expr) -> bool {
    let mut inner = expr;
    loop {
        match inner {
            syn::Expr::Group(group) => inner = &group.expr,
            syn::Expr::Paren(paren) => inner = &paren.expr,
            _ => break,
        }
    }
    let syn::Expr::Path(path) = inner else {
        return false;
    };
    let segments: Vec<String> = path
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    matches!(slices.as_slice(), [.., "Builder", "new"])
}

fn expr_is_create_hidden(expr: &syn::Expr) -> bool {
    let mut inner = expr;
    loop {
        match inner {
            syn::Expr::Group(group) => inner = &group.expr,
            syn::Expr::Paren(paren) => inner = &paren.expr,
            _ => break,
        }
    }
    let syn::Expr::Path(path) = inner else {
        return false;
    };
    path.path
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "create_hidden")
}

fn token_stream_mentions_builder_or_hidden(trees: &[proc_macro2::TokenTree]) -> bool {
    trees.iter().any(|tree| match tree {
        proc_macro2::TokenTree::Ident(ident) => ident == "Builder" || ident == "create_hidden",
        proc_macro2::TokenTree::Group(group) => {
            let nested: Vec<proc_macro2::TokenTree> = group.stream().into_iter().collect();
            token_stream_mentions_builder_or_hidden(&nested)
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
        let mut detector = Detector { found: false };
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
    fn named_temp_file_is_detected() {
        assert!(detects(
            "fn stage(dir: &Path) { let _ = tempfile::NamedTempFile::new_in(dir); }"
        ));
        assert!(detects(
            "fn stage_default() { let _ = NamedTempFile::new(); }"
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
        assert!(!detects(
            "fn mk_dir(dir: &Path) { let _ = tempfile::Builder::new().prefix(\"d-\").tempdir_in(dir); }"
        ));
        assert!(!detects(
            "fn unrelated_make(x: &BuilderLike) { let _ = x.make_in(1, 2); }"
        ));
    }

    #[test]
    fn durable_replace_inside_macro_is_detected() {
        assert!(detects(
            "async fn run(p: &Path) { tokio::select! { _ = async { let _ = durable::replace(p, b\"x\"); } => {} } }"
        ));
    }

    #[test]
    fn cfg_test_durable_replace_is_ignored() {
        assert!(!detects(
            "#[cfg(test)] mod tests { fn t(p: &Path) { let _ = durable::replace(p, b\"x\"); } }"
        ));
    }
}
