//! Static-scan policy guard for nested Cargo invocations (Spec #4301 / #4305).
//!
//! Rejects raw `Command::new(...)` invocations of `cargo` in Rust test suites
//! (and `xtask/src/`) outside the two sanctioned `child_cargo` launcher
//! modules (`xtask/src/child_cargo.rs` and
//! `crates/goodfetch-test-support/src/child_cargo.rs`).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::path::Path;

use anyhow::{Context as _, Result};
use syn::visit::{self, Visit};
use syn::{Expr, ExprCall, ExprField, ExprLit, ExprMacro, ExprPath, ExprReference, Lit};

use crate::check::Finding;
use crate::tree;

/// Modules permitted to construct a raw `Command::new` for `cargo`.
const SANCTIONED_LAUNCHERS: [&str; 2] = [
    "xtask/src/child_cargo.rs",
    "crates/goodfetch-test-support/src/child_cargo.rs",
];

/// Roots scanned for raw Cargo command construction.
const SCAN_ROOTS: [&str; 5] = [
    "crates",
    "xtask",
    "goodfetch-bench",
    "proving-ground",
    "conformance/mcp/fixture-server",
];

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for scan_root in SCAN_ROOTS {
        let dir = root.join(scan_root);
        if !dir.is_dir() {
            continue;
        }
        for path in tree::files(root, scan_root)? {
            if !should_scan(&path) {
                continue;
            }
            let source = std::fs::read_to_string(root.join(&path))
                .with_context(|| format!("reading {path}"))?;
            scan_source(&path, &source, &mut findings)?;
        }
    }
    findings.sort_by(|a, b| a.subject.cmp(&b.subject).then(a.kind.cmp(b.kind)));
    Ok(findings)
}

fn should_scan(path: &str) -> bool {
    if Path::new(path).extension().is_none_or(|ext| ext != "rs") {
        return false;
    }
    if SANCTIONED_LAUNCHERS.contains(&path) {
        return false;
    }
    if path.contains("/generated/")
        || path.contains("/tests/it/fixtures/")
        || path.contains("/tests/fixtures/")
    {
        return false;
    }
    // Scan all of `crates/` (including inline `#[cfg(test)]` modules and
    // `crates/goodfetch-test-support/src/`), all of `xtask/src/`, and all
    // `/tests/` suites across workspace members.
    path.starts_with("crates/") || path.starts_with("xtask/src/") || path.contains("/tests/")
}

fn scan_source(path: &str, source: &str, findings: &mut Vec<Finding>) -> Result<()> {
    let file = syn::parse_file(source).with_context(|| format!("parsing {path}"))?;
    let mut visitor = CargoCommandVisitor { path, findings };
    visitor.visit_file(&file);
    Ok(())
}

struct CargoCommandVisitor<'a> {
    path: &'a str,
    findings: &'a mut Vec<Finding>,
}

impl<'ast> Visit<'ast> for CargoCommandVisitor<'_> {
    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if is_command_new(&call.func)
            && let Some(first_arg) = call.args.first()
            && is_cargo_program(first_arg)
        {
            let line = call_line(call);
            self.findings.push(Finding::new(
                "raw-cargo-command",
                format!("{}:{line}", self.path),
                "raw `Command::new` for Cargo is forbidden outside the sanctioned `child_cargo` launcher; use `goodfetch_test_support::child_cargo` (in tests) or `crate::child_cargo` (in xtask)",
            ));
        }
        visit::visit_expr_call(self, call);
    }
}

/// Returns true if `func` is a path ending in `Command::new`.
fn is_command_new(func: &Expr) -> bool {
    let Expr::Path(ExprPath { path, .. }) = func else {
        return false;
    };
    let mut segments = path.segments.iter().rev();
    let Some(last) = segments.next() else {
        return false;
    };
    let Some(prev) = segments.next() else {
        return false;
    };
    last.ident == "new" && prev.ident == "Command"
}

/// Returns true if `arg` clearly names the `cargo` executable:
/// - string literal `"cargo"` or `"cargo.exe"`
/// - `env!("CARGO")`
/// - a variable or field named `cargo` (e.g. `cargo`, `&cargo`, `&environment.cargo`, `&self.cargo`)
fn is_cargo_program(arg: &Expr) -> bool {
    match arg {
        Expr::Reference(ExprReference { expr, .. }) => is_cargo_program(expr),
        Expr::Group(group) => is_cargo_program(&group.expr),
        Expr::Paren(paren) => is_cargo_program(&paren.expr),
        Expr::Lit(ExprLit {
            lit: Lit::Str(lit), ..
        }) => matches!(lit.value().as_str(), "cargo" | "cargo.exe"),
        Expr::Macro(ExprMacro { mac, .. }) => {
            mac.path
                .segments
                .last()
                .is_some_and(|s| s.ident == "env" || s.ident == "option_env")
                && mac.tokens.to_string().trim() == "\"CARGO\""
        }
        Expr::Path(ExprPath { path, .. }) => path.is_ident("cargo"),
        Expr::Field(ExprField { member, .. }) => match member {
            syn::Member::Named(ident) => ident == "cargo",
            syn::Member::Unnamed(_) => false,
        },
        _ => false,
    }
}

fn call_line(call: &ExprCall) -> usize {
    call.paren_token.span.open().start().line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catches_qualified_env_and_option_env_cargo_macros() {
        let source = r#"
            fn f() {
                let _ = std::process::Command::new(std::env!("CARGO"));
                let _ = std::process::Command::new(core::env!("CARGO"));
                let _ = std::process::Command::new(option_env!("CARGO"));
            }
        "#;
        let mut findings = Vec::new();
        scan_source("crates/example/tests/t.rs", source, &mut findings).unwrap();
        assert_eq!(findings.len(), 3);
    }

    #[test]
    fn fails_closed_on_rust_parse_error() {
        let mut findings = Vec::new();
        let err = scan_source(
            "crates/example/tests/broken.rs",
            "fn broken( {",
            &mut findings,
        )
        .expect_err("parse error must fail closed");
        assert!(
            err.to_string()
                .contains("parsing crates/example/tests/broken.rs")
        );
    }

    #[test]
    fn should_scan_covers_crates_src_and_member_tests_but_skips_sanctioned_and_bench_src() {
        assert!(should_scan("crates/goodfetch-engine/src/lib.rs"));
        assert!(should_scan("crates/goodfetch-test-support/src/other.rs"));
        assert!(should_scan(
            "goodfetch-bench/tests/validate_core_competitors.rs"
        ));
        assert!(should_scan("xtask/src/foo.rs"));
        assert!(!should_scan(
            "crates/goodfetch-test-support/src/child_cargo.rs"
        ));
        assert!(!should_scan("xtask/src/child_cargo.rs"));
        assert!(!should_scan("goodfetch-bench/src/runner.rs"));
    }
}
