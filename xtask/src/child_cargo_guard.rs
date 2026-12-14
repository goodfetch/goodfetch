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
use proc_macro2::{TokenStream, TokenTree};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Block, Expr, ExprCall, ExprField, ExprLit, ExprMacro, ExprMethodCall, ExprPath,
    ExprReference, ItemFn, ItemMod, Lit, Macro, Meta, Token,
};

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
    let mut visitor = CargoCommandVisitor {
        path,
        findings,
        in_cfg_test: false,
    };
    visitor.visit_file(&file);
    Ok(())
}

struct CargoCommandVisitor<'a> {
    path: &'a str,
    findings: &'a mut Vec<Finding>,
    in_cfg_test: bool,
}

impl<'ast> Visit<'ast> for CargoCommandVisitor<'_> {
    fn visit_item_mod(&mut self, item_mod: &'ast ItemMod) {
        let prev = self.in_cfg_test;
        if has_cfg_test(&item_mod.attrs) {
            self.in_cfg_test = true;
        }
        visit::visit_item_mod(self, item_mod);
        self.in_cfg_test = prev;
    }

    fn visit_item_fn(&mut self, item_fn: &'ast ItemFn) {
        let in_cfg_test = self.in_cfg_test || has_cfg_test(&item_fn.attrs);
        if in_cfg_test && is_test_fn(&item_fn.attrs) && is_inspection_only(&item_fn.block) {
            return;
        }
        let prev = self.in_cfg_test;
        self.in_cfg_test = in_cfg_test;
        visit::visit_item_fn(self, item_fn);
        self.in_cfg_test = prev;
    }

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

/// Returns true if `attrs` includes `#[cfg(test)]` or `#[cfg(all(..., test, ...))]`.
fn has_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .is_ok_and(|metas| metas.iter().any(meta_has_test))
    })
}

fn meta_has_test(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .is_ok_and(|metas| metas.iter().any(meta_has_test)),
        _ => false,
    }
}

/// Returns true if `attrs` marks a test function (`#[test]`, `#[tokio::test]`, `#[rstest]`, ...).
fn is_test_fn(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|seg| seg.ident == "test" || seg.ident == "rstest")
    })
}

/// Returns true if a test function inspects `Command` fields (`.get_program()`,
/// `.get_args()`, `.get_envs()`) and never executes a child process
/// (`.spawn()`, `.status()`, `.output()`, `.exec()`).
fn is_inspection_only(block: &Block) -> bool {
    let mut visitor = CommandBehaviorVisitor::default();
    visitor.visit_block(block);
    visitor.has_inspection && !visitor.has_execution
}

#[derive(Default)]
struct CommandBehaviorVisitor {
    has_inspection: bool,
    has_execution: bool,
}

impl CommandBehaviorVisitor {
    fn record_ident(&mut self, name: &str) {
        match name {
            "get_program" | "get_args" | "get_envs" => self.has_inspection = true,
            "spawn" | "status" | "output" | "exec" => self.has_execution = true,
            _ => {}
        }
    }

    fn scan_tokens(&mut self, tokens: TokenStream) {
        let mut after_dot = false;
        let mut prev_colon = false;
        let mut after_double_colon = false;
        for tt in tokens {
            match tt {
                TokenTree::Punct(punct) if punct.as_char() == '.' => {
                    after_dot = true;
                    prev_colon = false;
                    after_double_colon = false;
                }
                TokenTree::Punct(punct) if punct.as_char() == ':' => {
                    if prev_colon {
                        after_double_colon = true;
                        prev_colon = false;
                    } else {
                        prev_colon = true;
                        after_double_colon = false;
                    }
                    after_dot = false;
                }
                TokenTree::Ident(ident) => {
                    if after_dot || after_double_colon {
                        self.record_ident(&ident.to_string());
                    }
                    after_dot = false;
                    prev_colon = false;
                    after_double_colon = false;
                }
                TokenTree::Group(group) => {
                    after_dot = false;
                    prev_colon = false;
                    after_double_colon = false;
                    self.scan_tokens(group.stream());
                }
                _ => {
                    after_dot = false;
                    prev_colon = false;
                    after_double_colon = false;
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for CommandBehaviorVisitor {
    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        self.record_ident(&call.method.to_string());
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if let Expr::Path(ExprPath { path, .. }) = call.func.as_ref()
            && let Some(last) = path.segments.last()
        {
            self.record_ident(&last.ident.to_string());
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        self.scan_tokens(mac.tokens.clone());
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

    #[test]
    fn exempts_inspection_only_unit_tests_in_cfg_test() {
        let source = r#"
            #[cfg(test)]
            mod tests {
                use std::process::Command;

                #[test]
                fn inspects_program_and_envs_in_assertions() {
                    let mut cmd = Command::new("cargo");
                    cmd.arg("nextest");
                    assert_eq!(cmd.get_program(), "cargo");
                    assert!(cmd.get_envs().next().is_none());
                }

                #[rstest::rstest]
                fn inspects_args_directly() {
                    let cmd = Command::new("cargo");
                    let args: Vec<_> = cmd.get_args().collect();
                    assert!(args.is_empty());
                }
            }
        "#;
        let mut findings = Vec::new();
        scan_source("xtask/src/example.rs", source, &mut findings).unwrap();
        assert!(
            findings.is_empty(),
            "inspection-only cfg(test) unit tests should pass, got {} findings",
            findings.len()
        );
    }

    #[test]
    fn rejects_spawning_unit_tests_even_when_they_also_inspect() {
        let source = r#"
            #[cfg(test)]
            mod tests {
                use std::process::Command;

                #[test]
                fn spawns_after_inspecting() {
                    let mut cmd = Command::new("cargo");
                    assert_eq!(cmd.get_program(), "cargo");
                    let _ = cmd.spawn();
                }

                #[test]
                fn checks_status_in_assert_after_inspecting() {
                    let mut cmd = Command::new("cargo");
                    assert_eq!(cmd.get_program(), "cargo");
                    assert!(cmd.status().unwrap().success());
                }

                #[test]
                fn captures_output_after_inspecting() {
                    let mut cmd = Command::new("cargo");
                    let _ = cmd.get_args().count();
                    let _ = cmd.output();
                }

                #[test]
                fn execs_after_inspecting() {
                    let mut cmd = Command::new("cargo");
                    let _ = cmd.get_envs().count();
                    let _ = cmd.exec();
                }

                #[test]
                fn constructs_without_inspecting() {
                    let _ = Command::new("cargo");
                }
            }
        "#;
        let mut findings = Vec::new();
        scan_source("xtask/src/example.rs", source, &mut findings).unwrap();
        assert_eq!(findings.len(), 5);
    }

    #[test]
    fn rejects_inspection_outside_cfg_test() {
        let source = r#"
            #[test]
            fn integration_test_without_cfg_test() {
                let cmd = std::process::Command::new("cargo");
                assert_eq!(cmd.get_program(), "cargo");
            }

            #[cfg(not(test))]
            fn prod_fn_inspecting() {
                let cmd = std::process::Command::new("cargo");
                let _ = cmd.get_program();
            }
        "#;
        let mut findings = Vec::new();
        scan_source("xtask/tests/it/example.rs", source, &mut findings).unwrap();
        assert_eq!(findings.len(), 2);
    }
}
