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
//!
//! Size: one concern, the `CD-04` / `BUG-04` SQLite and run-state `Result`
//! drop checker (file-level signal scan, lexical scope and type-alias AST
//! visitor, macro-body fallback, and shrink-only ratchet all share one
//! `Checker` state).

use std::collections::{BTreeMap, BTreeSet};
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
        type_aliases: Vec::new(),
        scopes: Vec::new(),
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
        "RunState" | "EngineRunState" | "CrawlRun" | "BrowserRun" | "run_state" | "RunStateError"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VarKind {
    Unknown,
    KnownNonRusqlite,
    Closure,
    RunState,
}

enum TypeAliasTarget {
    Path {
        segments: Vec<String>,
        absolute: bool,
    },
    Other,
}

struct Checker<'a> {
    path: &'a str,
    uses_rusqlite: bool,
    uses_run_state: bool,
    aliases: UseAliases,
    type_aliases: Vec<BTreeMap<String, TypeAliasTarget>>,
    scopes: Vec<BTreeMap<String, VarKind>>,
    in_run_state_closure_depth: usize,
    findings: &'a mut Vec<Finding>,
}

impl<'ast> Visit<'ast> for Checker<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if has_cfg_test(&file.attrs) {
            return;
        }
        self.aliases.push_items(&file.items);
        self.push_type_aliases_items(&file.items);
        self.scopes.push(BTreeMap::new());
        visit::visit_file(self, file);
        self.scopes.pop();
        self.type_aliases.pop();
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
            self.push_type_aliases_items(items);
            self.scopes.push(BTreeMap::new());
            visit::visit_item_mod(self, item);
            self.scopes.pop();
            self.type_aliases.pop();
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
        self.scopes.pop();
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.push_fn_param_types(&item.sig);
        visit::visit_impl_item_fn(self, item);
        self.scopes.pop();
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.push_fn_param_types(&item.sig);
        visit::visit_trait_item_fn(self, item);
        self.scopes.pop();
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.aliases.push_stmts(&block.stmts);
        self.push_type_aliases_stmts(&block.stmts);
        self.scopes.push(BTreeMap::new());
        visit::visit_block(self, block);
        self.scopes.pop();
        self.type_aliases.pop();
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
        if is_discard_pat(&local.pat)
            && let Some(init) = &local.init
            && init.diverge.is_none()
            && let Some((line, description)) = self.dropped_persistence_call(&init.expr, false)
        {
            self.push_finding(line, description);
        }
        let kind = self.local_var_kind(local);
        visit::visit_local(self, local);
        if let Some(scope) = self.scopes.last_mut() {
            insert_pat_idents(&local.pat, kind, scope);
        }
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
        let mut scope = BTreeMap::new();
        insert_pat_idents(&arm.pat, VarKind::Unknown, &mut scope);
        self.scopes.push(scope);
        visit::visit_arm(self, arm);
        self.scopes.pop();
    }

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        if has_cfg_test(expr_attributes(expr)) {
            return;
        }
        visit::visit_expr(self, expr);
    }

    fn visit_expr_closure(&mut self, closure: &'ast syn::ExprClosure) {
        let mut scope = BTreeMap::new();
        for input in &closure.inputs {
            let kind = match input {
                syn::Pat::Type(typed) => self.type_var_kind(&typed.ty),
                _ => VarKind::Unknown,
            };
            insert_pat_idents(input, kind, &mut scope);
        }
        self.scopes.push(scope);
        visit::visit_expr_closure(self, closure);
        self.scopes.pop();
    }

    fn visit_expr_if(&mut self, expr: &'ast syn::ExprIf) {
        self.scopes.push(BTreeMap::new());
        self.visit_cond_expr(&expr.cond, expr.else_branch.is_none());
        self.visit_block(&expr.then_branch);
        self.scopes.pop();
        if let Some((_, else_expr)) = &expr.else_branch {
            self.visit_expr(else_expr);
        }
    }

    fn visit_expr_while(&mut self, expr: &'ast syn::ExprWhile) {
        self.scopes.push(BTreeMap::new());
        self.visit_cond_expr(&expr.cond, false);
        self.visit_block(&expr.body);
        self.scopes.pop();
    }

    fn visit_expr_for_loop(&mut self, expr: &'ast syn::ExprForLoop) {
        self.visit_expr(&expr.expr);
        let mut scope = BTreeMap::new();
        insert_pat_idents(&expr.pat, VarKind::Unknown, &mut scope);
        self.scopes.push(scope);
        self.visit_block(&expr.body);
        self.scopes.pop();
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

    fn push_type_aliases_items(&mut self, items: &[syn::Item]) {
        let mut aliases = BTreeMap::new();
        for item in items {
            if let syn::Item::Type(item_type) = item
                && !has_cfg_test(&item_type.attrs)
            {
                aliases.insert(
                    item_type.ident.to_string(),
                    type_alias_target(&item_type.ty),
                );
            }
        }
        self.type_aliases.push(aliases);
    }

    fn push_type_aliases_stmts(&mut self, stmts: &[syn::Stmt]) {
        let mut aliases = BTreeMap::new();
        for stmt in stmts {
            if let syn::Stmt::Item(syn::Item::Type(item_type)) = stmt
                && !has_cfg_test(&item_type.attrs)
            {
                aliases.insert(
                    item_type.ident.to_string(),
                    type_alias_target(&item_type.ty),
                );
            }
        }
        self.type_aliases.push(aliases);
    }

    fn lookup_type_alias(&self, name: &str) -> Option<&TypeAliasTarget> {
        self.type_aliases
            .iter()
            .rev()
            .find_map(|scope| scope.get(name))
    }

    fn expand_type_alias_segments(
        &self,
        mut segments: Vec<String>,
        mut absolute: bool,
    ) -> Option<Vec<String>> {
        for _ in 0..4 {
            if absolute || segments.len() != 1 {
                break;
            }
            let Some(target) = self.lookup_type_alias(&segments[0]) else {
                break;
            };
            match target {
                TypeAliasTarget::Path {
                    segments: next,
                    absolute: next_abs,
                } => {
                    segments = next.clone();
                    absolute = *next_abs;
                }
                TypeAliasTarget::Other => return None,
            }
        }
        Some(segments)
    }

    fn lookup_var(&self, name: &str) -> VarKind {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
            .unwrap_or(VarKind::Unknown)
    }

    fn path_var_kind(&self, path: &syn::ExprPath) -> VarKind {
        if path.qself.is_none()
            && let Some(ident) = path.path.get_ident()
        {
            self.lookup_var(&ident.to_string())
        } else {
            VarKind::Unknown
        }
    }

    fn push_fn_param_types(&mut self, sig: &syn::Signature) {
        let mut scope = BTreeMap::new();
        for input in &sig.inputs {
            if let syn::FnArg::Typed(pat_type) = input {
                let kind = self.type_var_kind(&pat_type.ty);
                insert_pat_idents(&pat_type.pat, kind, &mut scope);
            }
        }
        self.scopes.push(scope);
    }

    fn local_var_kind(&self, local: &syn::Local) -> VarKind {
        if let syn::Pat::Type(typed) = &local.pat {
            let kind = self.type_var_kind(&typed.ty);
            if matches!(kind, VarKind::KnownNonRusqlite | VarKind::RunState) {
                return kind;
            }
        }
        local
            .init
            .as_ref()
            .map_or(VarKind::Unknown, |init| self.expr_var_kind(&init.expr))
    }

    fn type_var_kind(&self, ty: &syn::Type) -> VarKind {
        let syn::Type::Path(type_path) = peel_type_wrappers(ty) else {
            return VarKind::Unknown;
        };
        let candidates = if let Some(qself) = &type_path.qself {
            self.aliases
                .resolve_qself_candidates(Some(qself), &type_path.path)
        } else {
            let raw_segments: Vec<String> = type_path
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect();
            let Some(expanded) = self
                .expand_type_alias_segments(raw_segments, type_path.path.leading_colon.is_some())
            else {
                return VarKind::Unknown;
            };
            self.aliases.resolve_candidates(&expanded)
        };
        if candidates.is_empty() {
            return VarKind::Unknown;
        }
        if candidates
            .iter()
            .all(|segments| segments_are_known_non_rusqlite(segments))
        {
            return VarKind::KnownNonRusqlite;
        }
        if candidates
            .iter()
            .all(|segments| segments_are_run_state(segments))
        {
            return VarKind::RunState;
        }
        VarKind::Unknown
    }

    fn call_is_known_non_rusqlite_ctor(&self, call: &syn::ExprCall) -> bool {
        let syn::Expr::Path(path) = peel_expr_wrappers(&call.func) else {
            return false;
        };
        if let Some(qself) = &path.qself {
            return self.type_var_kind(&qself.ty) == VarKind::KnownNonRusqlite;
        }
        let raw_segments: Vec<String> = path
            .path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        if raw_segments.len() < 2 {
            return false;
        }
        let prefix = &raw_segments[..raw_segments.len() - 1];
        let Some(expanded_prefix) =
            self.expand_type_alias_segments(prefix.to_vec(), path.path.leading_colon.is_some())
        else {
            return false;
        };
        let candidates = self.aliases.resolve_candidates(&expanded_prefix);
        !candidates.is_empty()
            && candidates
                .iter()
                .all(|segments| segments_are_known_non_rusqlite(segments))
    }

    fn expr_var_kind(&self, expr: &syn::Expr) -> VarKind {
        let inner = peel_expr_wrappers(expr);
        match inner {
            syn::Expr::Closure(_) => VarKind::Closure,
            syn::Expr::Path(path) => self.path_var_kind(path),
            syn::Expr::Call(call) => {
                if self.call_is_known_non_rusqlite_ctor(call) {
                    VarKind::KnownNonRusqlite
                } else {
                    VarKind::Unknown
                }
            }
            syn::Expr::MethodCall(call) => {
                if self.receiver_is_state_accessor(inner) {
                    return VarKind::RunState;
                }
                let method = call.method.to_string();
                if is_non_rusqlite_propagating_method(&method)
                    && self.expr_var_kind(&call.receiver) == VarKind::KnownNonRusqlite
                {
                    VarKind::KnownNonRusqlite
                } else {
                    VarKind::Unknown
                }
            }
            _ if self.receiver_is_state_accessor(inner) => VarKind::RunState,
            _ => VarKind::Unknown,
        }
    }

    fn receiver_is_state_accessor(&self, expr: &syn::Expr) -> bool {
        match peel_receiver_wrappers(expr) {
            syn::Expr::MethodCall(call) => {
                (call.method == "state" || call.method == "run_state") && call.args.is_empty()
            }
            syn::Expr::Field(field) => matches!(
                &field.member,
                syn::Member::Named(ident) if ident == "state" || ident == "run_state"
            ),
            syn::Expr::Path(path) => self.path_var_kind(path) == VarKind::RunState,
            _ => false,
        }
    }

    fn expr_is_closure_arg(&self, expr: &syn::Expr) -> bool {
        match unwrap_parens_only(expr) {
            syn::Expr::Closure(_) => true,
            syn::Expr::Path(path) => self.path_var_kind(path) == VarKind::Closure,
            _ => false,
        }
    }

    fn expr_is_drop_fn(&self, expr: &syn::Expr) -> bool {
        let syn::Expr::Path(path) = peel_expr_wrappers(expr) else {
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

    fn visit_cond_expr(&mut self, cond: &syn::Expr, check_if_let_discards: bool) {
        if has_cfg_test(expr_attributes(cond)) {
            return;
        }
        let inner = unwrap_parens_only(cond);
        if has_cfg_test(expr_attributes(inner)) {
            return;
        }
        match inner {
            syn::Expr::Let(let_expr) => {
                if check_if_let_discards
                    && is_ok_discard_pat(&let_expr.pat)
                    && let Some((line, description)) =
                        self.dropped_persistence_call(&let_expr.expr, false)
                {
                    self.push_finding(line, description);
                }
                let kind = self.expr_var_kind(&let_expr.expr);
                self.visit_expr(&let_expr.expr);
                if let Some(scope) = self.scopes.last_mut() {
                    insert_pat_idents(&let_expr.pat, kind, scope);
                }
            }
            syn::Expr::Binary(bin) if matches!(bin.op, syn::BinOp::And(_)) => {
                self.visit_cond_expr(&bin.left, check_if_let_discards);
                self.visit_cond_expr(&bin.right, check_if_let_discards);
            }
            _ => self.visit_expr(cond),
        }
    }

    fn run_state_closure_arg_index(&self, call: &syn::ExprMethodCall) -> Option<usize> {
        let method = call.method.to_string();
        if !RUN_STATE_CLOSURE_METHODS.contains(&method.as_str()) {
            return None;
        }
        let is_state_receiver = self.receiver_is_state_accessor(&call.receiver);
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
            && self.expr_var_kind(&call.receiver) != VarKind::KnownNonRusqlite
            && rusqlite_arity_ok(&method, call.args.len())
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
        let is_state_receiver = self.receiver_is_state_accessor(&call.receiver);
        if RUN_STATE_ONE_ARG_WRITE_METHODS.contains(&method) {
            if call.args.len() != 1 {
                return None;
            }
            if require_awaited && !awaited {
                return None;
            }
            let has_closure = self.expr_is_closure_arg(&call.args[0]);
            if is_state_receiver && (has_closure || (self.uses_run_state && awaited)) {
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
            if call.args.len() != 2 || !awaited {
                return None;
            }
            // `ReservedWrite::write_with` / `write_counting` are synchronous
            // fire-and-forget enqueue helpers (e.g. `drop(place.write_with(...))`);
            // only `.await`ed `RunState::write_with` / `write_counting` return a `Result`.
            let has_closure = self.expr_is_closure_arg(&call.args[1]);
            if (is_state_receiver || self.uses_run_state)
                && (has_closure || (is_state_receiver && self.uses_run_state))
            {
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
            self.push_type_aliases_stmts(&stmts);
            self.scopes.push(BTreeMap::new());
            for stmt in &stmts {
                self.visit_stmt(stmt);
            }
            self.scopes.pop();
            self.type_aliases.pop();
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

fn segments_are_known_non_rusqlite(segments: &[String]) -> bool {
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    if matches!(
        slices.first().copied(),
        Some(
            "duckdb"
                | "postgres"
                | "tokio_postgres"
                | "mysql"
                | "mysql_async"
                | "sqlx"
                | "diesel"
                | "sea_orm"
                | "libsql"
                | "turso"
        )
    ) {
        return true;
    }
    matches!(
        slices.as_slice(),
        ["Command" | "GitRepo"]
            | ["std" | "tokio" | "async_process", "process", "Command"]
            | ["git2", "Repository"]
    )
}

fn segments_are_run_state(segments: &[String]) -> bool {
    matches!(
        segments.last().map(String::as_str),
        Some("RunState" | "EngineRunState")
    )
}

fn is_non_rusqlite_propagating_method(method: &str) -> bool {
    matches!(
        method,
        "transaction"
            | "transaction_with_behavior"
            | "unchecked_transaction"
            | "prepare"
            | "prepare_cached"
            | "savepoint"
            | "savepoint_with_name"
            | "clone"
            | "as_ref"
            | "as_mut"
    )
}

fn rusqlite_arity_ok(method: &str, arity: usize) -> bool {
    match method {
        "execute" => matches!(arity, 1 | 2),
        "execute_batch" | "transaction_with_behavior" | "savepoint_with_name" => arity == 1,
        "commit" | "transaction" | "unchecked_transaction" | "savepoint" => arity == 0,
        _ => false,
    }
}

fn type_alias_target(ty: &syn::Type) -> TypeAliasTarget {
    let syn::Type::Path(type_path) = peel_type_wrappers(ty) else {
        return TypeAliasTarget::Other;
    };
    if type_path.qself.is_some() {
        return TypeAliasTarget::Other;
    }
    let segments: Vec<String> = type_path
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    if segments.is_empty() {
        return TypeAliasTarget::Other;
    }
    TypeAliasTarget::Path {
        segments,
        absolute: type_path.path.leading_colon.is_some(),
    }
}

fn peel_type_wrappers(mut ty: &syn::Type) -> &syn::Type {
    loop {
        match ty {
            syn::Type::Reference(reference) => ty = &reference.elem,
            syn::Type::Paren(paren) => ty = &paren.elem,
            syn::Type::Group(group) => ty = &group.elem,
            _ => break,
        }
    }
    ty
}

fn insert_pat_idents(pat: &syn::Pat, kind: VarKind, out: &mut BTreeMap<String, VarKind>) {
    match pat {
        syn::Pat::Ident(ident) => {
            out.insert(ident.ident.to_string(), kind);
            if let Some((_, subpat)) = &ident.subpat {
                insert_pat_idents(subpat, kind, out);
            }
        }
        syn::Pat::Type(typed) => insert_pat_idents(&typed.pat, kind, out),
        syn::Pat::Paren(paren) => insert_pat_idents(&paren.pat, kind, out),
        syn::Pat::Reference(reference) => insert_pat_idents(&reference.pat, kind, out),
        syn::Pat::Tuple(tuple) => {
            for elem in &tuple.elems {
                insert_pat_idents(elem, kind, out);
            }
        }
        syn::Pat::TupleStruct(ts) => {
            for elem in &ts.elems {
                insert_pat_idents(elem, kind, out);
            }
        }
        syn::Pat::Struct(pat_struct) => {
            for field in &pat_struct.fields {
                insert_pat_idents(&field.pat, kind, out);
            }
        }
        syn::Pat::Slice(slice) => {
            for elem in &slice.elems {
                insert_pat_idents(elem, kind, out);
            }
        }
        syn::Pat::Or(or_pat) => {
            for case in &or_pat.cases {
                insert_pat_idents(case, kind, out);
            }
        }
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
            is_ok && ts.elems.len() == 1 && is_ok_inner_discard_pat(&ts.elems[0])
        }
        syn::Pat::Paren(paren) => is_ok_discard_pat(&paren.pat),
        syn::Pat::Reference(reference) => is_ok_discard_pat(&reference.pat),
        _ => false,
    }
}

fn is_ok_inner_discard_pat(pat: &syn::Pat) -> bool {
    match pat {
        syn::Pat::Tuple(tuple) if tuple.elems.is_empty() => true,
        syn::Pat::Paren(paren) => is_ok_inner_discard_pat(&paren.pat),
        syn::Pat::Reference(reference) => is_ok_inner_discard_pat(&reference.pat),
        _ => is_discard_pat(pat),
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

fn peel_expr_wrappers(mut expr: &syn::Expr) -> &syn::Expr {
    loop {
        match expr {
            syn::Expr::Paren(paren) => expr = &paren.expr,
            syn::Expr::Group(group) => expr = &group.expr,
            syn::Expr::Try(tried) => expr = &tried.expr,
            syn::Expr::Reference(reference) => expr = &reference.expr,
            _ => break,
        }
    }
    expr
}

fn peel_receiver_wrappers(mut expr: &syn::Expr) -> &syn::Expr {
    loop {
        match expr {
            syn::Expr::Paren(paren) => expr = &paren.expr,
            syn::Expr::Group(group) => expr = &group.expr,
            syn::Expr::Reference(reference) => expr = &reference.expr,
            syn::Expr::Try(tried) => expr = &tried.expr,
            syn::Expr::Await(awaited) => expr = &awaited.base,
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

    #[test]
    fn flags_rusqlite_drops_through_factories_wrappers_aliases_and_shadowing() {
        let source = r#"
            use parking_lot::Mutex;
            use rusqlite::Connection;

            type DbConn = rusqlite::Connection;

            fn via_factory() -> rusqlite::Result<()> {
                let conn = db::open()?;
                let _ = conn.execute("DELETE FROM t", []);
                let conn2 = crate::sqlite_store::open_connection()?;
                let _ = conn2.execute("DELETE FROM t", []);
                Ok(())
            }

            fn via_mutex(db: &Mutex<Connection>) {
                let conn = db.lock();
                let _ = conn.execute("DELETE FROM t", []);
            }

            fn via_store(store: &mut Store) -> rusqlite::Result<()> {
                let conn = store.conn();
                let tx = conn.transaction()?;
                let _ = tx.execute("DELETE FROM t", []);
                let _ = tx.commit();
                Ok(())
            }

            fn via_sqlite_store_file(path: &std::path::Path) -> rusqlite::Result<()> {
                let file = crate::sqlite_store::File::new(path, None);
                let conn = file.connect(Access::ReadWrite)?;
                let tx = conn.transaction()?;
                let _ = tx.execute("DELETE FROM t", []);
                let _ = tx.commit();
                Ok(())
            }

            fn via_alias(conn: &mut DbConn) {
                let _ = conn.execute("DELETE FROM t", []);
            }

            fn via_shadow_let(tx: &GitRepo, conn: &mut Connection) -> rusqlite::Result<()> {
                let tx = conn.transaction()?;
                let _ = tx.commit();
                Ok(())
            }

            fn via_shadow_if_let(tx: &GitRepo, conn: &mut Connection) {
                if let Ok(tx) = conn.transaction() {
                    let _ = tx.commit();
                }
                let _ = tx.commit();
            }

            async fn via_shadow_closure(conn: &duckdb::Connection, run_state: &RunState) -> Result<(), RunStateError> {
                let _ = conn.execute_batch("ROLLBACK");
                run_state
                    .write(|conn| {
                        let _ = conn.execute("DELETE FROM t", []);
                        Ok(())
                    })
                    .await
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/r2_b1.rs", source, &mut findings).expect("parse");
        assert_eq!(
            findings.len(),
            11,
            "unexpected findings: {:?}",
            subjects(&findings)
        );
    }

    #[test]
    fn ignores_known_non_rusqlite_aliases_chains_and_non_rusqlite_arities() {
        let source = r#"
            use rusqlite::Connection;

            type DuckAlias = duckdb::Connection;

            fn mixed_non_rusqlite(
                duck: &mut DuckAlias,
                cmd: &CustomCmd,
                state: &CustomState,
                conn: &mut Connection,
            ) -> rusqlite::Result<()> {
                let _ = duck.execute_batch("ROLLBACK");
                let dtx = duck.transaction()?;
                let _ = dtx.execute("DELETE FROM t", []);
                let _ = dtx.commit();
                let owned = DuckAlias::open_in_memory()?;
                let _ = owned.execute_batch("VACUUM");
                let _ = cmd.execute();
                let _ = state.commit(|s| s.flush());
                let _ = conn.execute("DELETE FROM t", [])?;
                Ok(())
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/r2_b1_ok.rs", source, &mut findings).expect("parse");
        assert!(
            findings.is_empty(),
            "unexpected findings: {:?}",
            subjects(&findings)
        );
    }

    #[test]
    fn flags_state_field_bound_closure_writes_and_unit_ok_discards() {
        let field_without_import = r#"
            async fn flush_live(live: &LiveRun) {
                let _ = live
                    .state
                    .write(move |connection| recorder.flush_staged(connection))
                    .await;
                let _ = live
                    .state
                    .write(|connection| {
                        let _ = connection.execute("DELETE FROM t", []);
                        Ok(())
                    })
                    .await;
            }
        "#;
        let mut field_findings = Vec::new();
        check_file(
            "crates/example/src/run_files_operations.rs",
            field_without_import,
            &mut field_findings,
        )
        .expect("parse");
        assert_eq!(
            field_findings.len(),
            3,
            "unexpected findings: {:?}",
            subjects(&field_findings)
        );

        let bound_closure = r#"
            async fn persist_session(open: &Session, run: &BrowserRun) {
                let update = move |connection: &rusqlite::Connection| {
                    connection.execute("UPDATE t SET x = 1", []).map(drop)
                };
                let _ = open.run.state.write_deferred(update).await;
                let _ = open.run.state.write(update).await;
                let _ = run.state.write_with(syncing, update).await;
                if let Ok(()) = tx.commit() {}
                if let Ok(()) = tx.commit() {} else {
                    tracing::warn!("handled");
                }
            }
        "#;
        let mut bound_findings = Vec::new();
        check_file(
            "crates/example/src/sessions.rs",
            bound_closure,
            &mut bound_findings,
        )
        .expect("parse");
        assert_eq!(
            bound_findings.len(),
            4,
            "unexpected findings: {:?}",
            subjects(&bound_findings)
        );

        let benign_state_fields = r"
            fn benign_io_and_rwlock(self_lock: &Mask, writer: &Writer, bytes: &[u8], run: &BrowserRun) {
                let _ = run;
                let _ = self_lock.0.state.write();
                let _ = writer.state.write(bytes);
                let _ = writer.state.write(&bytes);
            }
        ";
        let mut benign_findings = Vec::new();
        check_file(
            "crates/example/src/mask.rs",
            benign_state_fields,
            &mut benign_findings,
        )
        .expect("parse");
        assert!(
            benign_findings.is_empty(),
            "unexpected findings: {:?}",
            subjects(&benign_findings)
        );
    }
}
