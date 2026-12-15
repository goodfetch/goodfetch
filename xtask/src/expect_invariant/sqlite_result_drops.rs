//! The SQLite and run-state `Result` drop check (`CD-04` / `BUG-04`):
//! production code must never silently discard the `Result` of a `rusqlite`
//! write or transaction call (`execute`, `execute_batch`, `commit`,
//! `transaction`, `transaction_with_behavior`, `unchecked_transaction`,
//! `savepoint`, `savepoint_with_name`) or a `RunState` persistence write call
//! (`write`, `write_one_off`, `write_deferred`, `write_last`, `write_with`,
//! `write_counting`) via `let _ = ...`, `let _ignored = ...`,
//! `if let Ok(_) = ...` (without `else`), `.ok()`, or `drop(...)`.
//!
//! Scans non-test production Rust source files under `crates/` (`src/**/*.rs`,
//! skipping test/bench/example/fuzz/generated/test-only crates, `#[cfg(test)]`
//! / `#[cfg(all(test, ...))]` items/expressions/arms, and out-of-line test
//! modules).

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use syn::parse::Parser as _;
use syn::visit::{self, Visit};

use crate::check::Finding;
use crate::rust_source::{
    OutOfLineTestMods, UseAliases, expr_attributes, has_cfg_test, impl_item_attributes,
    is_production_rust, item_attributes, trait_item_attributes,
};
use crate::tree;

/// Exact shrink-only ratchet for pre-existing `BUG-04` drops still on `main`:
/// - `forwarder.rs` (2: `stmt.execute` & `tx.commit` in `delete_seqs`, handled
///   on a parallel remediation branch; `delivery.rs` is already clean via C1a)
/// - `browser_host.rs` (2: `run_state.write` / `run.state.write` at L3112, L4010)
/// - `sessions.rs` (3: `run.state.write` recovery-report upserts at L3569, L3664, L6593)
///
/// - Any *new* drop in a listed file (`actual > expected`) fails immediately.
/// - Once a file's drops are fixed (`actual < expected`), this check emits
///   `sqlite-result-drop-stale-exemption` so the entry must shrink or be removed.
const KNOWN_IN_FLIGHT_BUG04: [(&str, usize); 3] = [
    (
        "crates/foxhound/goodfetch-partitioned-crawl/src/coordinator/forwarder.rs",
        2,
    ),
    ("crates/goodfetch-page/src/browser_host.rs", 2),
    ("crates/goodfetch-page/src/sessions.rs", 3),
];

const RUSQLITE_WRITE_METHODS: [&str; 8] = [
    "execute",
    "execute_batch",
    "commit",
    "transaction",
    "transaction_with_behavior",
    "unchecked_transaction",
    "savepoint",
    "savepoint_with_name",
];

const RUN_STATE_ONE_ARG_WRITE_METHODS: [&str; 4] =
    ["write", "write_one_off", "write_deferred", "write_last"];

const RUN_STATE_TWO_ARG_WRITE_METHODS: [&str; 2] = ["write_with", "write_counting"];

const RUN_STATE_CLOSURE_METHODS: [&str; 8] = [
    "write",
    "write_one_off",
    "write_deferred",
    "write_last",
    "write_with",
    "write_counting",
    "read",
    "read_with",
];

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    if !root.join("crates").is_dir() {
        return Ok(findings);
    }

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

    let mut seen_ratchet_paths = BTreeSet::new();
    for (path, file) in &parsed {
        if out_of_line_tests.contains(path) {
            continue;
        }
        let mut file_findings = Vec::new();
        check_parsed_file(path, file, &mut file_findings);
        if KNOWN_IN_FLIGHT_BUG04
            .iter()
            .any(|(entry_path, _)| *entry_path == path.as_str())
        {
            seen_ratchet_paths.insert(path.as_str());
        }
        apply_in_flight_ratchet(path, file_findings, &KNOWN_IN_FLIGHT_BUG04, &mut findings);
    }

    for (entry_path, expected) in KNOWN_IN_FLIGHT_BUG04 {
        if !seen_ratchet_paths.contains(entry_path) {
            findings.push(stale_exemption_finding(entry_path, expected, 0));
        }
    }

    Ok(findings)
}

fn apply_in_flight_ratchet(
    path: &str,
    file_findings: Vec<Finding>,
    ratchet: &[(&str, usize)],
    out: &mut Vec<Finding>,
) {
    let Some((_, expected)) = ratchet.iter().find(|(entry_path, _)| *entry_path == path) else {
        out.extend(file_findings);
        return;
    };
    let actual = file_findings.len();
    match actual.cmp(expected) {
        std::cmp::Ordering::Equal => {}
        std::cmp::Ordering::Greater => out.extend(file_findings),
        std::cmp::Ordering::Less => out.push(stale_exemption_finding(path, *expected, actual)),
    }
}

fn stale_exemption_finding(path: &str, expected: usize, actual: usize) -> Finding {
    Finding::new(
        "sqlite-result-drop-stale-exemption",
        path,
        format!(
            "in-flight BUG-04 ratchet expects {expected} drop(s) in `{path}` but found {actual}: lower or remove the entry in `KNOWN_IN_FLIGHT_BUG04`"
        ),
    )
}

fn check_parsed_file(path: &str, file: &syn::File, findings: &mut Vec<Finding>) {
    if has_cfg_test(&file.attrs) {
        return;
    }
    let signals = scan_file_signals(file);
    let mut visitor = Checker {
        path,
        uses_rusqlite: signals.uses_rusqlite,
        uses_run_state: signals.uses_run_state,
        aliases: UseAliases::default(),
        non_rusqlite_vars: Vec::new(),
        in_run_state_closure_depth: 0,
        findings,
    };
    visitor.visit_file(file);
}

#[derive(Default)]
struct FileSignals {
    uses_rusqlite: bool,
    uses_run_state: bool,
}

fn scan_file_signals(file: &syn::File) -> FileSignals {
    struct SignalFinder {
        signals: FileSignals,
    }

    impl<'ast> Visit<'ast> for SignalFinder {
        fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}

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

        fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
            if has_cfg_test(trait_item_attributes(item)) {
                return;
            }
            visit::visit_trait_item(self, item);
        }

        fn visit_local(&mut self, local: &'ast syn::Local) {
            if has_cfg_test(&local.attrs) {
                return;
            }
            visit::visit_local(self, local);
        }

        fn visit_stmt_macro(&mut self, mac: &'ast syn::StmtMacro) {
            if has_cfg_test(&mac.attrs) {
                return;
            }
            visit::visit_stmt_macro(self, mac);
        }

        fn visit_arm(&mut self, arm: &'ast syn::Arm) {
            if has_cfg_test(&arm.attrs) {
                return;
            }
            visit::visit_arm(self, arm);
        }

        fn visit_expr(&mut self, expr: &'ast syn::Expr) {
            if has_cfg_test(expr_attributes(expr)) {
                return;
            }
            visit::visit_expr(self, expr);
        }

        fn visit_use_path(&mut self, path: &'ast syn::UsePath) {
            if path.ident == "rusqlite" {
                self.signals.uses_rusqlite = true;
            }
            if is_run_state_ident(&path.ident.to_string()) {
                self.signals.uses_run_state = true;
            }
            visit::visit_use_path(self, path);
        }

        fn visit_use_name(&mut self, name: &'ast syn::UseName) {
            if name.ident == "rusqlite" {
                self.signals.uses_rusqlite = true;
            }
            if is_run_state_ident(&name.ident.to_string()) {
                self.signals.uses_run_state = true;
            }
        }

        fn visit_use_rename(&mut self, rename: &'ast syn::UseRename) {
            if rename.ident == "rusqlite" {
                self.signals.uses_rusqlite = true;
            }
            if is_run_state_ident(&rename.ident.to_string())
                || is_run_state_ident(&rename.rename.to_string())
            {
                self.signals.uses_run_state = true;
            }
        }

        fn visit_path(&mut self, path: &'ast syn::Path) {
            if path
                .segments
                .first()
                .is_some_and(|segment| segment.ident == "rusqlite")
            {
                self.signals.uses_rusqlite = true;
            }
            if path
                .segments
                .iter()
                .any(|segment| is_run_state_ident(&segment.ident.to_string()))
            {
                self.signals.uses_run_state = true;
            }
            visit::visit_path(self, path);
        }
    }

    let mut finder = SignalFinder {
        signals: FileSignals::default(),
    };
    finder.visit_file(file);
    finder.signals
}

fn is_run_state_ident(ident: &str) -> bool {
    matches!(
        ident,
        "RunState" | "EngineRunState" | "CrawlRun" | "run_state" | "RunStateError"
    )
}

struct Checker<'a> {
    path: &'a str,
    uses_rusqlite: bool,
    uses_run_state: bool,
    aliases: UseAliases,
    non_rusqlite_vars: Vec<BTreeSet<String>>,
    in_run_state_closure_depth: usize,
    findings: &'a mut Vec<Finding>,
}

impl<'ast> Visit<'ast> for Checker<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if has_cfg_test(&file.attrs) {
            return;
        }
        self.aliases.push_items(&file.items);
        self.non_rusqlite_vars.push(BTreeSet::new());
        visit::visit_file(self, file);
        self.non_rusqlite_vars.pop();
        self.aliases.pop();
    }

    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}

    fn visit_item(&mut self, item: &'ast syn::Item) {
        if has_cfg_test(item_attributes(item)) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if has_cfg_test(&item.attrs) {
            return;
        }
        if let Some((_, items)) = &item.content {
            self.aliases.push_items(items);
            self.non_rusqlite_vars.push(BTreeSet::new());
            visit::visit_item_mod(self, item);
            self.non_rusqlite_vars.pop();
            self.aliases.pop();
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if has_cfg_test(impl_item_attributes(item)) {
            return;
        }
        visit::visit_impl_item(self, item);
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if has_cfg_test(trait_item_attributes(item)) {
            return;
        }
        visit::visit_trait_item(self, item);
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.push_fn_param_types(&item.sig);
        visit::visit_item_fn(self, item);
        self.non_rusqlite_vars.pop();
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.push_fn_param_types(&item.sig);
        visit::visit_impl_item_fn(self, item);
        self.non_rusqlite_vars.pop();
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.push_fn_param_types(&item.sig);
        visit::visit_trait_item_fn(self, item);
        self.non_rusqlite_vars.pop();
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.aliases.push_stmts(&block.stmts);
        self.non_rusqlite_vars.push(BTreeSet::new());
        visit::visit_block(self, block);
        self.non_rusqlite_vars.pop();
        self.aliases.pop();
    }

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        if let syn::Stmt::Expr(expr, Some(_semi)) = stmt
            && !has_cfg_test(expr_attributes(expr))
            && expr_ends_with_ok(expr)
            && let Some((line, description)) = self.dropped_persistence_call(expr, false)
        {
            self.push_finding(line, description);
        }
        visit::visit_stmt(self, stmt);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if has_cfg_test(&local.attrs) {
            return;
        }
        self.record_local_var_kind(local);
        if is_discard_pat(&local.pat)
            && let Some(init) = &local.init
            && init.diverge.is_none()
            && let Some((line, description)) = self.dropped_persistence_call(&init.expr, false)
        {
            self.push_finding(line, description);
        }
        visit::visit_local(self, local);
    }

    fn visit_stmt_macro(&mut self, mac: &'ast syn::StmtMacro) {
        if has_cfg_test(&mac.attrs) {
            return;
        }
        visit::visit_stmt_macro(self, mac);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if has_cfg_test(&arm.attrs) {
            return;
        }
        visit::visit_arm(self, arm);
    }

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        if has_cfg_test(expr_attributes(expr)) {
            return;
        }
        visit::visit_expr(self, expr);
    }

    fn visit_expr_if(&mut self, expr: &'ast syn::ExprIf) {
        if expr.else_branch.is_none() {
            self.check_if_let_discards(&expr.cond);
        }
        visit::visit_expr_if(self, expr);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if self.expr_is_drop_fn(&call.func)
            && call.args.len() == 1
            && let Some((line, description)) = self.dropped_persistence_call(&call.args[0], true)
        {
            self.push_finding(line, description);
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if let Some(closure_idx) = self.run_state_closure_arg_index(call) {
            self.visit_expr(&call.receiver);
            for (idx, arg) in call.args.iter().enumerate() {
                if idx == closure_idx {
                    self.in_run_state_closure_depth += 1;
                    self.visit_expr(arg);
                    self.in_run_state_closure_depth -= 1;
                } else {
                    self.visit_expr(arg);
                }
            }
            return;
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.scan_macro_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }
}

impl Checker<'_> {
    fn rusqlite_active(&self) -> bool {
        self.uses_rusqlite || self.in_run_state_closure_depth > 0
    }

    fn push_finding(&mut self, line: usize, call: &str) {
        self.findings.push(Finding::new(
            "sqlite-result-drop",
            format!("{}:{line}", self.path),
            format!(
                "silent discard drops the `Result` of `{call}` in production code: propagate or log the failure (CD-04)"
            ),
        ));
    }

    fn push_fn_param_types(&mut self, sig: &syn::Signature) {
        let mut non_rusqlite = BTreeSet::new();
        for input in &sig.inputs {
            if let syn::FnArg::Typed(pat_type) = input
                && self.type_is_definitely_non_rusqlite(&pat_type.ty)
            {
                collect_pat_idents(&pat_type.pat, &mut non_rusqlite);
            }
        }
        self.non_rusqlite_vars.push(non_rusqlite);
    }

    fn record_local_var_kind(&mut self, local: &syn::Local) {
        let mut is_non_rusqlite = matches!(
            &local.pat,
            syn::Pat::Type(typed) if self.type_is_definitely_non_rusqlite(&typed.ty)
        );
        if !is_non_rusqlite && let Some(init) = &local.init {
            is_non_rusqlite = self.expr_is_definitely_non_rusqlite(&init.expr);
        }
        if is_non_rusqlite && let Some(scope) = self.non_rusqlite_vars.last_mut() {
            collect_pat_idents(&local.pat, scope);
        }
    }

    fn type_is_definitely_non_rusqlite(&self, ty: &syn::Type) -> bool {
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
        let candidates = self
            .aliases
            .resolve_qself_candidates(type_path.qself.as_ref(), &type_path.path);
        if candidates.is_empty() {
            return false;
        }
        candidates
            .iter()
            .all(|segments| segments_are_definitely_non_rusqlite_type(segments))
    }

    fn expr_is_definitely_non_rusqlite(&self, expr: &syn::Expr) -> bool {
        match unwrap_parens_and_try(expr) {
            syn::Expr::Call(call) => {
                if let syn::Expr::Path(path) = unwrap_parens_and_try(&call.func) {
                    let candidates = self
                        .aliases
                        .resolve_qself_candidates(path.qself.as_ref(), &path.path);
                    if !candidates.is_empty()
                        && candidates.iter().all(|segments| {
                            segments.len() >= 2
                                && segments_are_definitely_non_rusqlite_type(
                                    &segments[..segments.len() - 1],
                                )
                        })
                    {
                        return true;
                    }
                }
                false
            }
            syn::Expr::MethodCall(call) => self.receiver_is_known_non_rusqlite(&call.receiver),
            syn::Expr::Path(path) => self.path_is_known_non_rusqlite(path),
            _ => false,
        }
    }

    fn receiver_is_known_non_rusqlite(&self, expr: &syn::Expr) -> bool {
        match unwrap_parens_and_try(expr) {
            syn::Expr::Path(path) => self.path_is_known_non_rusqlite(path),
            syn::Expr::Reference(reference) => self.receiver_is_known_non_rusqlite(&reference.expr),
            _ => false,
        }
    }

    fn path_is_known_non_rusqlite(&self, path: &syn::ExprPath) -> bool {
        path.qself.is_none()
            && path.path.get_ident().is_some_and(|ident| {
                let name = ident.to_string();
                self.non_rusqlite_vars
                    .iter()
                    .rev()
                    .any(|scope| scope.contains(&name))
            })
    }

    fn expr_is_drop_fn(&self, expr: &syn::Expr) -> bool {
        let syn::Expr::Path(path) = unwrap_parens_and_try(expr) else {
            return false;
        };
        self.aliases
            .resolve_qself_candidates(path.qself.as_ref(), &path.path)
            .iter()
            .any(|segments| {
                let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
                matches!(slices.as_slice(), ["drop"] | [.., "mem", "drop"])
            })
    }

    fn check_if_let_discards(&mut self, cond: &syn::Expr) {
        match unwrap_parens_only(cond) {
            syn::Expr::Let(let_expr) => {
                if is_ok_discard_pat(&let_expr.pat)
                    && let Some((line, description)) =
                        self.dropped_persistence_call(&let_expr.expr, false)
                {
                    self.push_finding(line, description);
                }
            }
            syn::Expr::Binary(bin) if matches!(bin.op, syn::BinOp::And(_)) => {
                self.check_if_let_discards(&bin.left);
                self.check_if_let_discards(&bin.right);
            }
            _ => {}
        }
    }

    fn run_state_closure_arg_index(&self, call: &syn::ExprMethodCall) -> Option<usize> {
        let method = call.method.to_string();
        if !RUN_STATE_CLOSURE_METHODS.contains(&method.as_str()) {
            return None;
        }
        let is_state_receiver = receiver_is_state_call(&call.receiver);
        if !is_state_receiver && !self.uses_run_state {
            return None;
        }
        call.args
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, arg)| expr_is_closure(arg).then_some(idx))
    }

    fn dropped_persistence_call(
        &self,
        expr: &syn::Expr,
        require_awaited_for_run_state: bool,
    ) -> Option<(usize, &'static str)> {
        let (inner, awaited) = unwrap_discard_expr(expr);
        let syn::Expr::MethodCall(call) = inner else {
            return None;
        };
        let method = call.method.to_string();
        let line = call.method.span().start().line;

        if let Some(description) =
            self.match_run_state_write(call, &method, awaited, require_awaited_for_run_state)
        {
            return Some((line, description));
        }

        if self.rusqlite_active()
            && !self.receiver_is_known_non_rusqlite(&call.receiver)
            && let Some(&matched) = RUSQLITE_WRITE_METHODS
                .iter()
                .find(|&&name| name == method.as_str())
        {
            return Some((line, matched));
        }

        None
    }

    fn match_run_state_write(
        &self,
        call: &syn::ExprMethodCall,
        method: &str,
        awaited: bool,
        require_awaited: bool,
    ) -> Option<&'static str> {
        let is_state_receiver = receiver_is_state_call(&call.receiver);
        if RUN_STATE_ONE_ARG_WRITE_METHODS.contains(&method) {
            if call.args.len() != 1 {
                return None;
            }
            if require_awaited && !awaited {
                return None;
            }
            let has_closure = expr_is_closure(&call.args[0]);
            if is_state_receiver && (has_closure || self.uses_run_state) {
                return Some(match method {
                    "write_one_off" => "state().write_one_off",
                    "write_deferred" => "state().write_deferred",
                    "write_last" => "state().write_last",
                    _ => "state().write",
                });
            }
            if self.uses_run_state && has_closure {
                return Some(match method {
                    "write_one_off" => "RunState::write_one_off",
                    "write_deferred" => "RunState::write_deferred",
                    "write_last" => "RunState::write_last",
                    _ => "RunState::write",
                });
            }
        }
        if RUN_STATE_TWO_ARG_WRITE_METHODS.contains(&method) {
            if call.args.len() != 2 || !expr_is_closure(&call.args[1]) {
                return None;
            }
            // `ReservedWrite::write_with` / `write_counting` are synchronous
            // fire-and-forget enqueue helpers (e.g. `drop(place.write_with(...))`);
            // only `.await`ed `RunState::write_with` / `write_counting` return a `Result`.
            if !awaited {
                return None;
            }
            if is_state_receiver || self.uses_run_state {
                return Some(match method {
                    "write_counting" => "RunState::write_counting",
                    _ => "RunState::write_with",
                });
            }
        }
        None
    }

    fn scan_macro_tokens(&mut self, tokens: proc_macro2::TokenStream) {
        if let Ok(stmts) = syn::Block::parse_within.parse2(tokens.clone()) {
            self.aliases.push_stmts(&stmts);
            self.non_rusqlite_vars.push(BTreeSet::new());
            for stmt in &stmts {
                self.visit_stmt(stmt);
            }
            self.non_rusqlite_vars.pop();
            self.aliases.pop();
            return;
        }

        let trees: Vec<proc_macro2::TokenTree> = tokens.into_iter().collect();
        let mut idx = 0;
        while idx < trees.len() {
            if let proc_macro2::TokenTree::Ident(ident) = &trees[idx]
                && (ident == "let" || ident == "drop")
            {
                let stmt_end = find_statement_end(&trees, idx);
                let slice: proc_macro2::TokenStream =
                    trees[idx..stmt_end].iter().cloned().collect();
                if let Ok(stmt) = syn::parse2::<syn::Stmt>(slice) {
                    self.visit_stmt(&stmt);
                    idx = stmt_end;
                    continue;
                }
            }
            if let proc_macro2::TokenTree::Group(group) = &trees[idx] {
                self.scan_macro_tokens(group.stream());
            }
            idx += 1;
        }
    }
}

fn segments_are_definitely_non_rusqlite_type(segments: &[String]) -> bool {
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    if slices.is_empty() {
        return false;
    }
    if slices.first() == Some(&"rusqlite") {
        return false;
    }
    // Any explicit non-rusqlite crate/module prefix (e.g. `duckdb::Connection`,
    // `postgres::Transaction`, `mysql::Conn`) is definitively not rusqlite.
    if slices.len() >= 2 {
        return true;
    }
    // Single-segment type name: only SQLite handle names may refer to rusqlite.
    !matches!(
        slices[0],
        "Connection" | "Transaction" | "Statement" | "CachedStatement" | "Savepoint" | "Self"
    )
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

fn is_discard_pat(pat: &syn::Pat) -> bool {
    match pat {
        syn::Pat::Wild(_) => true,
        syn::Pat::Ident(ident) => {
            ident.subpat.is_none() && ident.ident.to_string().starts_with('_')
        }
        syn::Pat::Type(typed) => is_discard_pat(&typed.pat),
        syn::Pat::Paren(paren) => is_discard_pat(&paren.pat),
        syn::Pat::Reference(reference) => is_discard_pat(&reference.pat),
        _ => false,
    }
}

fn is_ok_discard_pat(pat: &syn::Pat) -> bool {
    match pat {
        syn::Pat::TupleStruct(ts) => {
            let is_ok = ts
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "Ok");
            is_ok && ts.elems.len() == 1 && is_discard_pat(&ts.elems[0])
        }
        syn::Pat::Paren(paren) => is_ok_discard_pat(&paren.pat),
        syn::Pat::Reference(reference) => is_ok_discard_pat(&reference.pat),
        _ => false,
    }
}

fn unwrap_parens_only(mut expr: &syn::Expr) -> &syn::Expr {
    loop {
        match expr {
            syn::Expr::Paren(paren) => expr = &paren.expr,
            syn::Expr::Group(group) => expr = &group.expr,
            _ => break,
        }
    }
    expr
}

fn unwrap_parens_and_try(mut expr: &syn::Expr) -> &syn::Expr {
    loop {
        match expr {
            syn::Expr::Paren(paren) => expr = &paren.expr,
            syn::Expr::Group(group) => expr = &group.expr,
            syn::Expr::Try(tried) => expr = &tried.expr,
            _ => break,
        }
    }
    expr
}

fn expr_ends_with_ok(expr: &syn::Expr) -> bool {
    matches!(
        unwrap_parens_only(expr),
        syn::Expr::MethodCall(call) if call.method == "ok" && call.args.is_empty()
    )
}

fn expr_is_closure(expr: &syn::Expr) -> bool {
    matches!(unwrap_parens_only(expr), syn::Expr::Closure(_))
}

fn unwrap_discard_expr(mut expr: &syn::Expr) -> (&syn::Expr, bool) {
    let mut awaited = false;
    loop {
        match expr {
            syn::Expr::Await(awaited_expr) => {
                awaited = true;
                expr = &awaited_expr.base;
            }
            syn::Expr::Paren(paren) => expr = &paren.expr,
            syn::Expr::Group(group) => expr = &group.expr,
            syn::Expr::Reference(reference) => expr = &reference.expr,
            syn::Expr::MethodCall(call) if call.method == "ok" && call.args.is_empty() => {
                expr = &call.receiver;
            }
            syn::Expr::Async(async_block) => {
                if let Some(syn::Stmt::Expr(inner, None)) = async_block.block.stmts.last() {
                    expr = inner;
                } else {
                    break;
                }
            }
            syn::Expr::Block(block) => {
                if let Some(syn::Stmt::Expr(inner, None)) = block.block.stmts.last() {
                    expr = inner;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (expr, awaited)
}

fn receiver_is_state_call(expr: &syn::Expr) -> bool {
    let (inner, _) = unwrap_discard_expr(expr);
    let syn::Expr::MethodCall(call) = inner else {
        return false;
    };
    call.method == "state" && call.args.is_empty()
}

fn find_statement_end(trees: &[proc_macro2::TokenTree], start: usize) -> usize {
    for (offset, tree) in trees[start..].iter().enumerate() {
        if matches!(tree, proc_macro2::TokenTree::Punct(p) if p.as_char() == ';') {
            return start + offset + 1;
        }
    }
    trees.len()
}

#[cfg(test)]
mod tests {
    use anyhow::{Context as _, Result};

    use super::{Finding, apply_in_flight_ratchet, check_parsed_file};

    fn check_file(path: &str, source: &str, findings: &mut Vec<Finding>) -> Result<()> {
        let file = syn::parse_file(source).with_context(|| format!("parsing {path}"))?;
        check_parsed_file(path, &file, findings);
        Ok(())
    }

    fn subjects(findings: &[Finding]) -> Vec<(&str, &str)> {
        findings
            .iter()
            .map(|finding| (finding.kind, finding.subject.as_str()))
            .collect()
    }

    #[test]
    fn flags_rusqlite_execute_and_commit_drops() {
        let source = r#"
            use rusqlite::{Connection, TransactionBehavior};

            fn delete_seqs(conn: &mut Connection, seqs: &[i64]) {
                if let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) {
                    if let Ok(mut stmt) = tx.prepare_cached("DELETE FROM t WHERE seq = ?1") {
                        for seq in seqs {
                            let _ = stmt.execute([*seq]);
                        }
                    }
                    let _ = tx.commit();
                }
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/forwarder.rs", source, &mut findings).expect("parse");
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].kind, "sqlite-result-drop");
        assert_eq!(findings[0].subject, "crates/example/src/forwarder.rs:8");
        assert_eq!(findings[1].subject, "crates/example/src/forwarder.rs:11");
    }

    #[test]
    fn flags_rusqlite_execute_batch_and_transaction_drops() {
        let source = r#"
            fn f(conn: &mut rusqlite::Connection) {
                let _ = conn.execute_batch("DELETE FROM t;");
                let _ = conn.transaction();
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/store.rs", source, &mut findings).expect("parse");
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].subject, "crates/example/src/store.rs:3");
        assert_eq!(findings[1].subject, "crates/example/src/store.rs:4");
    }

    #[test]
    fn flags_wildcard_paren_ref_and_spacing_variants() {
        let source = r#"
            use rusqlite::Connection;
            fn f(conn: &mut Connection) {
                let (_) = conn.execute("DELETE FROM t", []);
                let &_ = &conn.execute("DELETE FROM t", []);
                let  _ = conn.execute("DELETE FROM t", []);
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/no_mod.rs", source, &mut findings).expect("parse");
        assert_eq!(findings.len(), 3);
    }

    #[test]
    fn flags_run_state_and_bound_receiver_writes_while_ignoring_rwlock_write() {
        let source = r"
            async fn maintain(run: &CrawlRun, run_state: &RunState) {
                let _ = run
                    .state()
                    .write(|connection| prune(connection))
                    .await;
                let _ = run_state.write(|c| prune(c)).await;
                let _ = run_state.write_deferred(|c| prune(c)).await;
                let _ = run_state.write_with(syncing, |c| prune(c)).await;
            }
        ";
        let mut findings = Vec::new();
        check_file("crates/example/src/delivery.rs", source, &mut findings).expect("parse");
        assert_eq!(findings.len(), 4);

        let rwlock_source = r"
            async fn benign(svc: &ServiceWithRwLock) {
                let _ = svc.state().write();
                let _ = svc.state().write().await;
            }
        ";
        let mut rwlock_findings = Vec::new();
        check_file(
            "crates/example/src/svc.rs",
            rwlock_source,
            &mut rwlock_findings,
        )
        .expect("parse");
        assert!(rwlock_findings.is_empty());

        let reserved_enqueue = r"
            fn queue(place: ReservedWrite, run_state: &RunState) {
                let _ = run_state;
                drop(place.write_with(unsynced, move |c| visit(c)));
            }
        ";
        let mut reserved_findings = Vec::new();
        check_file(
            "crates/example/src/stored.rs",
            reserved_enqueue,
            &mut reserved_findings,
        )
        .expect("parse");
        assert!(reserved_findings.is_empty());
    }

    #[test]
    fn flags_macro_grouped_and_nested_drops_without_false_positives_on_handled_errors() {
        let source = r#"
            use rusqlite::Connection;

            async fn loop_run(conn: &mut Connection, run: &CrawlRun) -> rusqlite::Result<()> {
                tokio::select! {
                    _ = async {} => {
                        let _ = (conn.execute("DELETE FROM t", []));
                        let _ = { conn.execute("DELETE FROM t", []) };
                        let _ = { let _ = conn.execute("DELETE FROM t", []); 0 };
                        let _: _ = conn.execute("DELETE FROM t", []);
                        let _ = run.state().write(|c| prune(c)).await;
                        let _ = conn.execute("DELETE FROM t", []).map_err(|e| tracing::warn!(%e));
                        let _ = Some(conn.execute("DELETE FROM t", [])?);
                    }
                }
                Ok(())
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/select.rs", source, &mut findings).expect("parse");
        assert_eq!(
            findings.len(),
            5,
            "unexpected findings: {:?}",
            subjects(&findings)
        );
    }

    #[test]
    fn flags_if_let_ok_discard_dot_ok_named_underscore_drop_and_multistmt_blocks() {
        let source = r#"
            use rusqlite::Connection;

            async fn f(conn: &mut Connection, run: &CrawlRun) {
                if let Ok(_) = conn.execute("DELETE FROM t", []) {}
                if let Ok(_) = run.state().write(|c| prune(c)).await {}
                let _ = conn.execute("DELETE FROM t", []).ok();
                let _ignored = conn.execute("DELETE FROM t", []);
                drop(conn.execute("DELETE FROM t", []));
                let _ = {
                    let sql = "DELETE FROM t";
                    conn.execute(sql, [])
                };
                let _ = async {
                    let k = 1;
                    run.state().write(move |c| prune(c, k)).await
                }.await;
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/idioms.rs", source, &mut findings).expect("parse");
        assert_eq!(
            findings.len(),
            7,
            "unexpected findings: {:?}",
            subjects(&findings)
        );
    }

    #[test]
    fn flags_aliased_rusqlite_and_indirect_run_state_closure_conn() {
        let aliased = r#"
            use rusqlite as sql;
            fn f(conn: &mut sql::Connection) {
                let _ = conn.execute("DELETE FROM t", []);
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/aliased.rs", aliased, &mut findings).expect("parse");
        assert_eq!(findings.len(), 1);

        let indirect = r#"
            async fn f(run: &CrawlRun) -> Result<(), RunStateError> {
                run.state().write(|conn| {
                    let _ = conn.execute("DELETE FROM t", []);
                    Ok(())
                }).await
            }
        "#;
        let mut indirect_findings = Vec::new();
        check_file(
            "crates/example/src/indirect.rs",
            indirect,
            &mut indirect_findings,
        )
        .expect("parse");
        assert_eq!(indirect_findings.len(), 1);
    }

    #[test]
    fn ignores_non_rusqlite_receivers_even_in_files_importing_rusqlite() {
        let source = r#"
            use duckdb::Connection as DuckConn;
            use rusqlite::Error as SqliteError;

            fn mixed(
                other_conn: &DuckConn,
                direct_duck: &duckdb::Connection,
                cmd: &Command,
                git: &GitRepo,
                conn: &mut rusqlite::Connection,
            ) -> Result<(), SqliteError> {
                let _ = other_conn.execute_batch("ROLLBACK");
                let _ = direct_duck.execute_batch("ROLLBACK");
                let _ = cmd.execute();
                let _ = git.commit();
                let tx = conn.transaction()?;
                let _rows = tx.execute("DELETE FROM t", [])?;
                if let Err(err) = tx.commit() {
                    tracing::warn!(%err, "commit failed");
                }
                Ok(())
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/mixed.rs", source, &mut findings).expect("parse");
        assert!(
            findings.is_empty(),
            "unexpected findings: {:?}",
            subjects(&findings)
        );
    }

    #[test]
    fn ratchet_passes_at_exact_count_and_fails_on_growth_or_staleness() {
        let path = "crates/example/src/forwarder.rs";
        let ratchet = [(path, 2)];
        let mk = |n| Finding::new("sqlite-result-drop", format!("{path}:{n}"), "drop");

        let mut at_exact = Vec::new();
        apply_in_flight_ratchet(path, vec![mk(1), mk(2)], &ratchet, &mut at_exact);
        assert!(at_exact.is_empty());

        let mut grew = Vec::new();
        apply_in_flight_ratchet(path, vec![mk(1), mk(2), mk(3)], &ratchet, &mut grew);
        assert_eq!(grew.len(), 3);

        let mut stale = Vec::new();
        apply_in_flight_ratchet(path, Vec::new(), &ratchet, &mut stale);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].kind, "sqlite-result-drop-stale-exemption");
    }

    #[test]
    fn ignores_cfg_test_modules_items_expressions_and_arms() {
        let source = r#"
            use rusqlite::Connection;

            #[cfg(test)]
            mod tests {
                use super::*;

                #[test]
                fn t(conn: &mut Connection) {
                    let _ = conn.execute("DELETE FROM t", []);
                    let _ = run.state().write(|c| prune(c)).await;
                }
            }

            #[cfg(all(test, unix))]
            fn unix_helper(conn: &mut Connection) {
                let _ = conn.execute_batch("DELETE FROM t");
            }

            fn prod(conn: &mut Connection, flag: bool) {
                #[cfg(test)]
                {
                    let _ = conn.execute("DELETE FROM t", []);
                }
                match flag {
                    #[cfg(test)]
                    true => {
                        let _ = conn.execute("DELETE FROM t", []);
                    }
                    _ => {}
                }
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/lib.rs", source, &mut findings).expect("parse");
        assert!(
            findings.is_empty(),
            "unexpected findings: {:?}",
            subjects(&findings)
        );
    }
}
