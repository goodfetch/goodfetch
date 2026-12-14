//! The SQLite and run-state `let _ =` drop check (`CD-04` / `BUG-04`):
//! production code must never discard the `Result` of a `rusqlite` write or
//! transaction call (`execute`, `execute_batch`, `commit`, `transaction`,
//! `transaction_with_behavior`, `unchecked_transaction`, `savepoint`,
//! `savepoint_with_name`) or a `run.state().write(...)` persistence call with
//! a bare `let _ = ...;`.
//!
//! Scans non-test production Rust source files under `crates/` (`src/**/*.rs`,
//! skipping test/bench/example/fuzz/generated/test-only crates, `#[cfg(test)]`
//! / `#[cfg(all(test, ...))]` items, and out-of-line test modules).

use std::path::Path;

use anyhow::{Context as _, Result};
use syn::visit::{self, Visit};

use crate::check::Finding;
use crate::rust_source::{
    OutOfLineTestMods, has_cfg_test, impl_item_attributes, is_production_rust, item_attributes,
};
use crate::tree;

/// Known in-flight `BUG-04` file still unfixed on `main` (handled by the
/// parallel `forwarder.rs` remediation branch; `delivery.rs` was already
/// cleaned up on `main` in Pack `C1a`). Exempted from live workspace failure
/// until that branch merges to `main`, while still checked in unit tests and
/// never failing once fixed.
const IN_FLIGHT_BUG04_PATHS: [&str; 1] =
    ["crates/foxhound/goodfetch-partitioned-crawl/src/coordinator/forwarder.rs"];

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
        if !source.contains("let _") && !source.contains("mod ") {
            continue;
        }
        let file = syn::parse_file(&source).with_context(|| format!("parsing {path}"))?;
        out_of_line_tests.collect(&path, &file);
        parsed.push((path, file));
    }

    for (path, file) in &parsed {
        if out_of_line_tests.contains(path) || IN_FLIGHT_BUG04_PATHS.contains(&path.as_str()) {
            continue;
        }
        check_parsed_file(path, file, &mut findings);
    }

    Ok(findings)
}

fn check_parsed_file(path: &str, file: &syn::File, findings: &mut Vec<Finding>) {
    if has_cfg_test(&file.attrs) {
        return;
    }
    let uses_rusqlite = file_uses_rusqlite(file);
    let mut visitor = Checker {
        path,
        uses_rusqlite,
        findings,
    };
    visitor.visit_file(file);
}

fn file_uses_rusqlite(file: &syn::File) -> bool {
    struct RusqliteFinder {
        found: bool,
    }

    impl<'ast> Visit<'ast> for RusqliteFinder {
        fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}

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

        fn visit_use_path(&mut self, path: &'ast syn::UsePath) {
            if path.ident == "rusqlite" {
                self.found = true;
                return;
            }
            visit::visit_use_path(self, path);
        }

        fn visit_use_name(&mut self, name: &'ast syn::UseName) {
            if name.ident == "rusqlite" {
                self.found = true;
            }
        }

        fn visit_path(&mut self, path: &'ast syn::Path) {
            if path
                .segments
                .first()
                .is_some_and(|segment| segment.ident == "rusqlite")
            {
                self.found = true;
                return;
            }
            visit::visit_path(self, path);
        }
    }

    let mut finder = RusqliteFinder { found: false };
    finder.visit_file(file);
    finder.found
}

struct Checker<'a> {
    path: &'a str,
    uses_rusqlite: bool,
    findings: &'a mut Vec<Finding>,
}

impl<'ast> Visit<'ast> for Checker<'_> {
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

    fn visit_stmt_macro(&mut self, mac: &'ast syn::StmtMacro) {
        if has_cfg_test(&mac.attrs) {
            return;
        }
        visit::visit_stmt_macro(self, mac);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if has_cfg_test(&local.attrs) {
            return;
        }
        if is_wildcard_pat(&local.pat)
            && let Some(init) = &local.init
            && init.diverge.is_none()
            && let Some((line, description)) =
                dropped_persistence_call(&init.expr, self.uses_rusqlite)
        {
            self.push_finding(line, description);
        }
        visit::visit_local(self, local);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.scan_macro_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }
}

impl Checker<'_> {
    fn push_finding(&mut self, line: usize, call: &str) {
        self.findings.push(Finding::new(
            "sqlite-result-drop",
            format!("{}:{line}", self.path),
            format!(
                "bare `let _ =` discards the `Result` of `{call}` in production code: propagate or log the failure (CD-04)"
            ),
        ));
    }

    fn scan_macro_tokens(&mut self, tokens: proc_macro2::TokenStream) {
        let trees: Vec<proc_macro2::TokenTree> = tokens.into_iter().collect();
        let mut idx = 0;
        while idx < trees.len() {
            if let proc_macro2::TokenTree::Group(group) = &trees[idx] {
                self.scan_macro_tokens(group.stream());
                idx += 1;
                continue;
            }
            if is_let_wildcard_assign(&trees, idx) {
                let stmt_end = find_statement_end(&trees, idx + 3);
                if let Some((line, call)) =
                    scan_expr_tokens(&trees[idx + 3..stmt_end], self.uses_rusqlite)
                {
                    self.push_finding(line, call);
                }
                idx = stmt_end;
                continue;
            }
            idx += 1;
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

fn is_wildcard_pat(pat: &syn::Pat) -> bool {
    match pat {
        syn::Pat::Wild(_) => true,
        syn::Pat::Type(typed) => is_wildcard_pat(&typed.pat),
        syn::Pat::Paren(paren) => is_wildcard_pat(&paren.pat),
        syn::Pat::Reference(reference) => is_wildcard_pat(&reference.pat),
        _ => false,
    }
}

fn unwrap_expr(mut expr: &syn::Expr) -> &syn::Expr {
    loop {
        match expr {
            syn::Expr::Await(awaited) => expr = &awaited.base,
            syn::Expr::Paren(paren) => expr = &paren.expr,
            syn::Expr::Group(group) => expr = &group.expr,
            syn::Expr::Async(async_block) if async_block.block.stmts.len() == 1 => {
                if let syn::Stmt::Expr(inner, None) = &async_block.block.stmts[0] {
                    expr = inner;
                } else {
                    break;
                }
            }
            syn::Expr::Block(block) if block.block.stmts.len() == 1 => {
                if let syn::Stmt::Expr(inner, None) = &block.block.stmts[0] {
                    expr = inner;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    expr
}

fn dropped_persistence_call(
    expr: &syn::Expr,
    uses_rusqlite: bool,
) -> Option<(usize, &'static str)> {
    let syn::Expr::MethodCall(call) = unwrap_expr(expr) else {
        return None;
    };
    let method = call.method.to_string();
    let line = call.method.span().start().line;

    if method == "write" && receiver_is_state_call(&call.receiver) {
        return Some((line, "state().write"));
    }

    if uses_rusqlite
        && let Some(&matched) = RUSQLITE_WRITE_METHODS
            .iter()
            .find(|&&name| name == method.as_str())
    {
        return Some((line, matched));
    }

    None
}

fn receiver_is_state_call(expr: &syn::Expr) -> bool {
    let syn::Expr::MethodCall(call) = unwrap_expr(expr) else {
        return false;
    };
    call.method == "state" && call.args.is_empty()
}

fn is_let_wildcard_assign(trees: &[proc_macro2::TokenTree], idx: usize) -> bool {
    matches!(
        (trees.get(idx), trees.get(idx + 1), trees.get(idx + 2)),
        (
            Some(proc_macro2::TokenTree::Ident(let_kw)),
            Some(proc_macro2::TokenTree::Ident(wild)),
            Some(proc_macro2::TokenTree::Punct(eq)),
        ) if let_kw == "let" && wild == "_" && eq.as_char() == '='
    )
}

fn find_statement_end(trees: &[proc_macro2::TokenTree], start: usize) -> usize {
    for (offset, tree) in trees[start..].iter().enumerate() {
        if matches!(tree, proc_macro2::TokenTree::Punct(p) if p.as_char() == ';') {
            return start + offset + 1;
        }
    }
    trees.len()
}

fn scan_expr_tokens(
    trees: &[proc_macro2::TokenTree],
    uses_rusqlite: bool,
) -> Option<(usize, &'static str)> {
    for (idx, tree) in trees.iter().enumerate() {
        if let proc_macro2::TokenTree::Punct(p) = tree
            && p.as_char() == '.'
            && let Some(proc_macro2::TokenTree::Ident(method)) = trees.get(idx + 1)
            && matches!(
                trees.get(idx + 2),
                Some(proc_macro2::TokenTree::Group(g))
                    if g.delimiter() == proc_macro2::Delimiter::Parenthesis
            )
        {
            let name = method.to_string();
            let line = method.span().start().line;
            if name == "write" && precedes_state_call(trees, idx) {
                return Some((line, "state().write"));
            }
            if uses_rusqlite
                && let Some(&matched) = RUSQLITE_WRITE_METHODS
                    .iter()
                    .find(|&&candidate| candidate == name.as_str())
            {
                return Some((line, matched));
            }
        }
    }
    None
}

fn precedes_state_call(trees: &[proc_macro2::TokenTree], dot_idx: usize) -> bool {
    if dot_idx < 3 {
        return false;
    }
    matches!(
        (
            trees.get(dot_idx - 3),
            trees.get(dot_idx - 2),
            trees.get(dot_idx - 1),
        ),
        (
            Some(proc_macro2::TokenTree::Punct(p)),
            Some(proc_macro2::TokenTree::Ident(state)),
            Some(proc_macro2::TokenTree::Group(args)),
        ) if p.as_char() == '.'
            && state == "state"
            && args.delimiter() == proc_macro2::Delimiter::Parenthesis
            && args.stream().is_empty()
    )
}

#[cfg(test)]
mod tests {
    use anyhow::{Context as _, Result};

    use super::{Finding, check_parsed_file};

    fn check_file(path: &str, source: &str, findings: &mut Vec<Finding>) -> Result<()> {
        let file = syn::parse_file(source).with_context(|| format!("parsing {path}"))?;
        check_parsed_file(path, &file, findings);
        Ok(())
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
    fn flags_run_state_write_drop_without_direct_rusqlite_import() {
        let source = r"
            async fn maintain(run: &CrawlRun) {
                let _ = run
                    .state()
                    .write(|connection| prune(connection))
                    .await;
            }
        ";
        let mut findings = Vec::new();
        check_file("crates/example/src/delivery.rs", source, &mut findings).expect("parse");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "sqlite-result-drop");
        assert_eq!(findings[0].subject, "crates/example/src/delivery.rs:5");
    }

    #[test]
    fn flags_drop_inside_tokio_select_macro() {
        let source = r#"
            use rusqlite::Connection;

            async fn loop_run(conn: &mut Connection, run: &CrawlRun) {
                tokio::select! {
                    _ = async {} => {
                        let _ = conn.execute("DELETE FROM t", []);
                        let _ = run.state().write(|c| prune(c)).await;
                    }
                }
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/select.rs", source, &mut findings).expect("parse");
        assert_eq!(findings.len(), 2);
    }

    #[test]
    fn ignores_non_rusqlite_execute_batch_and_handled_results() {
        let source = r#"
            use duckdb::Connection;

            fn rollback_duckdb(conn: &Connection) {
                let _ = conn.execute_batch("ROLLBACK");
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/duckdb_sink.rs", source, &mut findings).expect("parse");
        assert!(findings.is_empty());

        let handled = r#"
            use rusqlite::Connection;

            fn proper(conn: &mut Connection, run: &CrawlRun) -> rusqlite::Result<()> {
                let tx = conn.transaction()?;
                let _rows = tx.execute("DELETE FROM t", [])?;
                if let Err(err) = tx.commit() {
                    tracing::warn!(%err, "commit failed");
                }
                if let Err(err) = run.state().write(|c| prune(c)).await {
                    tracing::warn!(%err, "prune failed");
                }
                Ok(())
            }
        "#;
        check_file("crates/example/src/proper.rs", handled, &mut findings).expect("parse");
        assert!(findings.is_empty());
    }

    #[test]
    fn ignores_cfg_test_modules_and_items() {
        let source = r#"
            use rusqlite::Connection;

            #[cfg(test)]
            mod tests {
                use super::*;

                #[test]
                fn t(conn: &mut Connection) {
                    let _ = conn.execute("DELETE FROM t", []);
                    let _ = run.state().write(|c| prune(c));
                }
            }

            #[cfg(all(test, unix))]
            fn unix_helper(conn: &mut Connection) {
                let _ = conn.execute_batch("DELETE FROM t");
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/lib.rs", source, &mut findings).expect("parse");
        assert!(findings.is_empty());
    }
}
