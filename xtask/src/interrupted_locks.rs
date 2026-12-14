//! The interrupted-locks check (ADR 0148, ticket #2430): state that a panic
//! interrupted mid-change is never read or changed again.
//!
//! Scans every production Rust file under `crates/` and `proving-ground/`
//! (including future crates) and refuses:
//! - any poison recovery (`PoisonError`, `PoisonError::into_inner`, or
//!   method-call `.into_inner()` on an error inside a `sync` module) anywhere
//!   in production code, including `sync` modules;
//! - any `TryLockError::Poisoned` or `Poisoned(..)` outside a crate's `sync`
//!   module;
//! - any raw `std::sync`, `tokio::sync`, or `parking_lot` lock or guard type
//!   outside a crate's `sync` module (including multi-line grouped `use`
//!   imports), so an `#[expect(clippy::disallowed_types)]` cannot bypass the
//!   interrupted-state rule in a new or existing crate.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use syn::spanned::Spanned as _;
use syn::visit::{self, Visit};

use crate::check::Finding;
use crate::rust_source::{
    OutOfLineTestMods, has_cfg_test, impl_item_attributes, is_production_rust, item_attributes,
};
use crate::tree;

/// Lock and guard type names forbidden from `std::sync`, `tokio::sync`, and
/// `parking_lot` outside a crate's `sync` module.
const RAW_LOCK_NAMES: [&str; 10] = [
    "Mutex",
    "MutexGuard",
    "OwnedMutexGuard",
    "MappedMutexGuard",
    "RwLock",
    "RwLockReadGuard",
    "RwLockWriteGuard",
    "OwnedRwLockReadGuard",
    "OwnedRwLockWriteGuard",
    "Condvar",
];

/// `Result` combinator methods whose closure argument receives a lock error.
const ERROR_COMBINATORS: [&str; 4] = ["unwrap_or_else", "or_else", "map_err", "inspect_err"];

/// Methods that project a `Result`'s error variant.
const ERROR_EXTRACTORS: [&str; 3] = ["unwrap_err", "expect_err", "err"];

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let mut parsed = Vec::new();
    let mut out_of_line_tests = OutOfLineTestMods::default();
    for folder in ["crates", "proving-ground"] {
        if !root.join(folder).is_dir() {
            continue;
        }
        for path in tree::files(root, folder)? {
            if !is_production_rust(&path) {
                continue;
            }
            let source = std::fs::read_to_string(root.join(&path))
                .with_context(|| format!("reading {path}"))?;
            let file = syn::parse_file(&source).with_context(|| format!("parsing {path}"))?;
            out_of_line_tests.collect(&path, &file);
            parsed.push((path, file));
        }
    }

    let mut findings = Vec::new();
    for (path, file) in &parsed {
        if out_of_line_tests.contains(path) {
            continue;
        }
        check_parsed_file(path, file, &mut findings);
    }
    Ok(findings)
}

fn check_parsed_file(path: &str, file: &syn::File, findings: &mut Vec<Finding>) {
    let mut visitor = Checker {
        path,
        in_sync: is_sync_module(path),
        findings,
        seen: BTreeSet::new(),
        error_context_depth: 0,
        poison_scopes: vec![BTreeSet::new()],
        into_inner_closures: vec![BTreeSet::new()],
    };
    visitor.visit_file(file);
}

struct Checker<'a> {
    path: &'a str,
    in_sync: bool,
    findings: &'a mut Vec<Finding>,
    seen: BTreeSet<(&'static str, usize)>,
    error_context_depth: usize,
    poison_scopes: Vec<BTreeSet<String>>,
    into_inner_closures: Vec<BTreeSet<String>>,
}

impl Checker<'_> {
    fn push(&mut self, rule: &'static str, line: usize, message: &'static str) {
        if self.seen.insert((rule, line)) {
            self.findings
                .push(Finding::new(rule, format!("{}:{line}", self.path), message));
        }
    }

    fn check_use_tree(&mut self, prefix: &mut Vec<String>, tree: &syn::UseTree) {
        match tree {
            syn::UseTree::Path(node) => {
                prefix.push(node.ident.to_string());
                self.check_use_tree(prefix, &node.tree);
                prefix.pop();
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.check_use_tree(prefix, item);
                }
            }
            syn::UseTree::Name(name) => {
                let ident = name.ident.to_string();
                self.check_imported_ident(prefix, &ident, name.ident.span().start().line);
            }
            syn::UseTree::Rename(rename) => {
                let ident = rename.ident.to_string();
                self.check_imported_ident(prefix, &ident, rename.ident.span().start().line);
            }
            syn::UseTree::Glob(glob) => {
                if !self.in_sync && is_raw_lock_prefix(prefix) {
                    self.push(
                        "interrupted-lock-raw",
                        glob.span().start().line,
                        "uses a raw `std::sync`, `tokio::sync`, or `parking_lot` lock outside the crate's `sync` module; route locks through `crate::sync` (ADR 0148)",
                    );
                }
            }
        }
    }

    fn check_imported_ident(&mut self, prefix: &[String], ident: &str, line: usize) {
        if ident == "PoisonError" {
            self.push(
                "interrupted-lock-poison-recovery",
                line,
                "names `PoisonError`; never read past an interrupted lock — end the state's owner instead (ADR 0148)",
            );
            return;
        }
        if self.in_sync {
            return;
        }
        if ident == "Poisoned" && is_std_sync_or_try_lock(prefix) {
            self.push(
                "interrupted-lock-poison",
                line,
                "handles lock poisoning outside the crate's `sync` module; route locks through `crate::sync` (ADR 0148)",
            );
            return;
        }
        if RAW_LOCK_NAMES.contains(&ident) && is_raw_lock_prefix(prefix) {
            self.push(
                "interrupted-lock-raw",
                line,
                "uses a raw `std::sync`, `tokio::sync`, or `parking_lot` lock outside the crate's `sync` module; route locks through `crate::sync` (ADR 0148)",
            );
        }
    }

    fn check_path(&mut self, path: &syn::Path) {
        let segments: Vec<String> = path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        let line = path.span().start().line;

        if segments.iter().any(|segment| segment == "PoisonError") {
            self.push(
                "interrupted-lock-poison-recovery",
                line,
                "reads past or names `PoisonError`; end the state's owner instead (ADR 0148)",
            );
            return;
        }
        if self.in_sync {
            return;
        }
        if ends_with_try_lock_poisoned(&segments) {
            self.push(
                "interrupted-lock-poison",
                line,
                "handles lock poisoning outside the crate's `sync` module; route locks through `crate::sync` (ADR 0148)",
            );
            return;
        }
        if let Some((last, prefix)) = segments.split_last()
            && RAW_LOCK_NAMES.contains(&last.as_str())
            && is_raw_lock_prefix(prefix)
        {
            self.push(
                "interrupted-lock-raw",
                line,
                "uses a raw `std::sync`, `tokio::sync`, or `parking_lot` lock outside the crate's `sync` module; route locks through `crate::sync` (ADR 0148)",
            );
        }
    }
    fn push_scope(&mut self) {
        self.poison_scopes.push(BTreeSet::new());
        self.into_inner_closures.push(BTreeSet::new());
    }

    fn pop_scope(&mut self) {
        self.poison_scopes.pop();
        self.into_inner_closures.pop();
    }

    fn record_poison_binding(&mut self, name: String) {
        if let Some(scope) = self.poison_scopes.last_mut() {
            scope.insert(name);
        }
    }

    fn is_poison_binding(&self, name: &str) -> bool {
        self.poison_scopes.iter().any(|scope| scope.contains(name))
    }

    fn record_into_inner_closure(&mut self, name: String) {
        if let Some(scope) = self.into_inner_closures.last_mut() {
            scope.insert(name);
        }
    }

    fn is_into_inner_closure(&self, name: &str) -> bool {
        self.into_inner_closures
            .iter()
            .any(|scope| scope.contains(name))
    }

    fn is_poison_let_expr(&self, expr: &syn::Expr) -> bool {
        let syn::Expr::Let(expr_let) = strip_wrappers(expr) else {
            return false;
        };
        pat_contains_error_variant(&expr_let.pat) || self.is_poison_receiver(&expr_let.expr)
    }

    fn visit_cond_chain_parts(&mut self, parts: &[&syn::Expr]) -> bool {
        let mut entered_error_context = false;
        for &part in parts {
            if let syn::Expr::Let(expr_let) = part {
                self.visit_expr(&expr_let.expr);
                self.visit_pat(&expr_let.pat);
                if pat_contains_error_variant(&expr_let.pat)
                    || self.is_poison_receiver(&expr_let.expr)
                {
                    let bound = if pat_contains_error_variant(&expr_let.pat) {
                        error_variant_bound_idents(&expr_let.pat)
                    } else {
                        all_pat_idents(&expr_let.pat)
                    };
                    for ident in bound {
                        self.record_poison_binding(ident);
                    }
                    if !entered_error_context {
                        self.error_context_depth += 1;
                        entered_error_context = true;
                    }
                }
            } else {
                self.visit_expr(part);
            }
        }
        entered_error_context
    }

    fn is_poison_receiver(&self, expr: &syn::Expr) -> bool {
        match strip_wrappers(expr) {
            syn::Expr::Path(path) => path
                .path
                .get_ident()
                .is_some_and(|ident| self.is_poison_binding(&ident.to_string())),
            syn::Expr::MethodCall(call) => {
                ERROR_EXTRACTORS.contains(&call.method.to_string().as_str())
                    || self.is_poison_receiver(&call.receiver)
            }
            syn::Expr::Try(expr_try) => self.is_poison_receiver(&expr_try.expr),
            syn::Expr::Match(expr_match) => expr_match
                .arms
                .iter()
                .any(|arm| pat_contains_error_variant(&arm.pat) && !arm_diverges(&arm.body)),
            _ => false,
        }
    }
}

impl<'ast> Visit<'ast> for Checker<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if has_cfg_test(item_attributes(item)) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if has_cfg_test(impl_item_attributes(item)) {
            return;
        }
        visit::visit_impl_item(self, item);
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.push_scope();
        visit::visit_block(self, block);
        self.pop_scope();
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if self.in_sync {
            if pat_contains_error_variant(&local.pat) {
                for ident in error_variant_bound_idents(&local.pat) {
                    self.record_poison_binding(ident);
                }
            } else if let Some(init) = &local.init {
                if self.is_poison_receiver(&init.expr) {
                    for ident in all_pat_idents(&local.pat) {
                        self.record_poison_binding(ident);
                    }
                } else if closure_calls_into_inner_on_param(&init.expr) {
                    for ident in all_pat_idents(&local.pat) {
                        self.record_into_inner_closure(ident);
                    }
                }
            }
        }
        visit::visit_local(self, local);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if self.in_sync && pat_contains_error_variant(&arm.pat) {
            self.push_scope();
            for ident in error_variant_bound_idents(&arm.pat) {
                self.record_poison_binding(ident);
            }
            self.error_context_depth += 1;
            self.visit_pat(&arm.pat);
            self.visit_expr(&arm.body);
            self.error_context_depth -= 1;
            self.pop_scope();
            return;
        }
        visit::visit_arm(self, arm);
    }

    fn visit_expr_if(&mut self, expr: &'ast syn::ExprIf) {
        if self.in_sync {
            let mut parts = Vec::new();
            flatten_and_chain(&expr.cond, &mut parts);
            if parts.iter().any(|part| self.is_poison_let_expr(part)) {
                self.push_scope();
                let entered_error_context = self.visit_cond_chain_parts(&parts);
                self.visit_block(&expr.then_branch);
                if entered_error_context {
                    self.error_context_depth -= 1;
                }
                self.pop_scope();
                if let Some((_, else_branch)) = &expr.else_branch {
                    self.visit_expr(else_branch);
                }
                return;
            }
        }
        visit::visit_expr_if(self, expr);
    }

    fn visit_expr_while(&mut self, expr: &'ast syn::ExprWhile) {
        if self.in_sync {
            let mut parts = Vec::new();
            flatten_and_chain(&expr.cond, &mut parts);
            if parts.iter().any(|part| self.is_poison_let_expr(part)) {
                self.push_scope();
                let entered_error_context = self.visit_cond_chain_parts(&parts);
                self.visit_block(&expr.body);
                if entered_error_context {
                    self.error_context_depth -= 1;
                }
                self.pop_scope();
                return;
            }
        }
        visit::visit_expr_while(self, expr);
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        if has_cfg_test(&item.attrs) {
            return;
        }
        let mut prefix = Vec::new();
        self.check_use_tree(&mut prefix, &item.tree);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        self.check_path(path);
        visit::visit_path(self, path);
    }

    fn visit_pat_tuple_struct(&mut self, pat: &'ast syn::PatTupleStruct) {
        if !self.in_sync
            && pat
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "Poisoned")
        {
            self.push(
                "interrupted-lock-poison",
                pat.path.span().start().line,
                "handles lock poisoning outside the crate's `sync` module; route locks through `crate::sync` (ADR 0148)",
            );
        }
        visit::visit_pat_tuple_struct(self, pat);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let method = call.method.to_string();
        if self.in_sync
            && method == "into_inner"
            && !is_self_field(&call.receiver)
            && (self.error_context_depth > 0 || self.is_poison_receiver(&call.receiver))
        {
            self.push(
                "interrupted-lock-poison-recovery",
                call.method.span().start().line,
                "calls `.into_inner()` inside a `sync` module on a lock error (possible poison recovery; ADR 0148)",
            );
        }
        if self.in_sync && ERROR_COMBINATORS.contains(&method.as_str()) {
            self.visit_expr(&call.receiver);
            self.error_context_depth += 1;
            for arg in &call.args {
                if let syn::Expr::Path(path) = strip_wrappers(arg)
                    && let Some(ident) = path.path.get_ident()
                    && self.is_into_inner_closure(&ident.to_string())
                {
                    self.push(
                        "interrupted-lock-poison-recovery",
                        ident.span().start().line,
                        "passes a `.into_inner()` closure to a lock-error combinator inside a `sync` module (possible poison recovery; ADR 0148)",
                    );
                }
                self.visit_expr(arg);
            }
            self.error_context_depth -= 1;
            return;
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.scan_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }
}

impl Checker<'_> {
    fn scan_tokens(&mut self, tokens: proc_macro2::TokenStream) {
        let mut iter = tokens.into_iter().peekable();
        let mut prev_ident: Option<String> = None;
        while let Some(tree) = iter.next() {
            match tree {
                proc_macro2::TokenTree::Group(group) => {
                    self.scan_tokens(group.stream());
                    prev_ident = None;
                }
                proc_macro2::TokenTree::Ident(ident) => {
                    let name = ident.to_string();
                    let line = ident.span().start().line;
                    if name == "PoisonError" {
                        self.push(
                            "interrupted-lock-poison-recovery",
                            line,
                            "reads past or names `PoisonError`; end the state's owner instead (ADR 0148)",
                        );
                    } else if !self.in_sync
                        && name == "Poisoned"
                        && (prev_ident.as_deref() == Some("TryLockError")
                            || matches!(
                                iter.peek(),
                                Some(proc_macro2::TokenTree::Group(group))
                                    if group.delimiter() == proc_macro2::Delimiter::Parenthesis
                            ))
                    {
                        self.push(
                            "interrupted-lock-poison",
                            line,
                            "handles lock poisoning outside the crate's `sync` module; route locks through `crate::sync` (ADR 0148)",
                        );
                    }
                    prev_ident = Some(name);
                }
                proc_macro2::TokenTree::Punct(punct) if punct.as_char() == ':' => {}
                proc_macro2::TokenTree::Punct(_) | proc_macro2::TokenTree::Literal(_) => {
                    prev_ident = None;
                }
            }
        }
    }
}

fn is_raw_lock_prefix(prefix: &[String]) -> bool {
    let slices: Vec<&str> = prefix.iter().map(String::as_str).collect();
    matches!(
        slices.as_slice(),
        ["std" | "tokio", "sync"] | ["parking_lot", ..]
    )
}

fn is_std_sync_or_try_lock(prefix: &[String]) -> bool {
    let slices: Vec<&str> = prefix.iter().map(String::as_str).collect();
    matches!(
        slices.as_slice(),
        ["TryLockError"] | ["std", "sync", "TryLockError"]
    )
}

fn ends_with_try_lock_poisoned(segments: &[String]) -> bool {
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    matches!(slices.as_slice(), [.., "TryLockError", "Poisoned"])
}

fn flatten_and_chain<'ast>(expr: &'ast syn::Expr, out: &mut Vec<&'ast syn::Expr>) {
    let stripped = strip_wrappers(expr);
    if let syn::Expr::Binary(bin) = stripped
        && matches!(bin.op, syn::BinOp::And(_))
    {
        flatten_and_chain(&bin.left, out);
        flatten_and_chain(&bin.right, out);
    } else {
        out.push(stripped);
    }
}

fn is_self_field(expr: &syn::Expr) -> bool {
    matches!(
        expr,
        syn::Expr::Field(field)
            if matches!(
                field.base.as_ref(),
                syn::Expr::Path(path) if path.path.is_ident("self")
            )
    )
}

fn strip_wrappers(mut expr: &syn::Expr) -> &syn::Expr {
    loop {
        match expr {
            syn::Expr::Group(group) => expr = &group.expr,
            syn::Expr::Paren(paren) => expr = &paren.expr,
            syn::Expr::Reference(reference) => expr = &reference.expr,
            _ => return expr,
        }
    }
}

fn pat_contains_error_variant(pat: &syn::Pat) -> bool {
    match pat {
        syn::Pat::TupleStruct(ts) => {
            ts.path
                .segments
                .last()
                .is_some_and(|seg| seg.ident == "Err" || seg.ident == "Poisoned")
                || ts.elems.iter().any(pat_contains_error_variant)
        }
        syn::Pat::Guard(pat_guard) => pat_contains_error_variant(&pat_guard.pat),
        syn::Pat::Or(or_pat) => or_pat.cases.iter().any(pat_contains_error_variant),
        syn::Pat::Reference(reference) => pat_contains_error_variant(&reference.pat),
        syn::Pat::Paren(paren) => pat_contains_error_variant(&paren.pat),
        syn::Pat::Tuple(tuple) => tuple.elems.iter().any(pat_contains_error_variant),
        syn::Pat::Slice(slice) => slice.elems.iter().any(pat_contains_error_variant),
        syn::Pat::Struct(pat_struct) => pat_struct
            .fields
            .iter()
            .any(|field| pat_contains_error_variant(&field.pat)),
        syn::Pat::Ident(ident) => ident
            .subpat
            .as_ref()
            .is_some_and(|(_, sub)| pat_contains_error_variant(sub)),
        _ => false,
    }
}

fn error_variant_bound_idents(pat: &syn::Pat) -> Vec<String> {
    let mut out = Vec::new();
    collect_error_variant_idents(pat, false, &mut out);
    out
}

fn collect_error_variant_idents(pat: &syn::Pat, inside_err: bool, out: &mut Vec<String>) {
    match pat {
        syn::Pat::Ident(ident) => {
            if inside_err {
                out.push(ident.ident.to_string());
            }
            if let Some((_, sub)) = &ident.subpat {
                collect_error_variant_idents(sub, inside_err, out);
            }
        }
        syn::Pat::TupleStruct(ts) => {
            let now_err = inside_err
                || ts
                    .path
                    .segments
                    .last()
                    .is_some_and(|seg| seg.ident == "Err" || seg.ident == "Poisoned");
            for elem in &ts.elems {
                collect_error_variant_idents(elem, now_err, out);
            }
        }
        syn::Pat::Guard(pat_guard) => {
            collect_error_variant_idents(&pat_guard.pat, inside_err, out);
        }
        syn::Pat::Or(or_pat) => {
            for case in &or_pat.cases {
                collect_error_variant_idents(case, inside_err, out);
            }
        }
        syn::Pat::Reference(reference) => {
            collect_error_variant_idents(&reference.pat, inside_err, out);
        }
        syn::Pat::Paren(paren) => collect_error_variant_idents(&paren.pat, inside_err, out),
        syn::Pat::Tuple(tuple) => {
            for elem in &tuple.elems {
                collect_error_variant_idents(elem, inside_err, out);
            }
        }
        syn::Pat::Slice(slice) => {
            for elem in &slice.elems {
                collect_error_variant_idents(elem, inside_err, out);
            }
        }
        syn::Pat::Struct(pat_struct) => {
            for field in &pat_struct.fields {
                collect_error_variant_idents(&field.pat, inside_err, out);
            }
        }
        _ => {}
    }
}

fn all_pat_idents(pat: &syn::Pat) -> Vec<String> {
    let mut out = Vec::new();
    collect_error_variant_idents(pat, true, &mut out);
    out
}

fn arm_diverges(expr: &syn::Expr) -> bool {
    matches!(
        strip_wrappers(expr),
        syn::Expr::Return(_) | syn::Expr::Break(_) | syn::Expr::Continue(_)
    )
}

struct IntoInnerParamFinder<'a> {
    params: &'a BTreeSet<String>,
    found: bool,
}

impl<'ast> Visit<'ast> for IntoInnerParamFinder<'_> {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if call.method == "into_inner"
            && let syn::Expr::Path(path) = strip_wrappers(&call.receiver)
            && let Some(ident) = path.path.get_ident()
            && self.params.contains(&ident.to_string())
        {
            self.found = true;
        }
        visit::visit_expr_method_call(self, call);
    }
}

fn closure_calls_into_inner_on_param(expr: &syn::Expr) -> bool {
    let syn::Expr::Closure(closure) = strip_wrappers(expr) else {
        return false;
    };
    let params: BTreeSet<String> = closure.inputs.iter().flat_map(all_pat_idents).collect();
    if params.is_empty() {
        return false;
    }
    let mut finder = IntoInnerParamFinder {
        params: &params,
        found: false,
    };
    finder.visit_expr(&closure.body);
    finder.found
}

/// Whether `path` is a crate's `sync` module (`.../src/sync.rs` or `.../src/sync/...`).
fn is_sync_module(path: &str) -> bool {
    path.ends_with("/src/sync.rs") || path.contains("/src/sync/")
}
