//! The `expect("invariant: …")`, SQLite/run-state `Result` drop, positional
//! tuple-packing, blanket `disallowed_methods`, and per-crate debt-ratchet
//! checks (`STYLE.md`, `AGENTS.md`, `CD-04`, `OD-03`, `OD-21`): every
//! production `.expect("…")` call names an invariant with the `"invariant: "`
//! prefix (anything input can trigger returns an error instead), production
//! `rusqlite` / `RunState` persistence writes never silently discard their
//! `Result` ([`sqlite_result_drops::check`]), production functions/methods do
//! not pack positional parameters into tuples ([`tuple_packing::check`]),
//! blanket `clippy::disallowed_methods` waivers cannot grow
//! ([`disallowed_methods::check`]), and per-crate structural debt counts
//! cannot grow or go stale ([`debt_ratchets::check`]).
//!
//! Scans non-test production Rust source files under `crates/` (`src/**/*.rs`,
//! skipping test/bench/example/fuzz/generated/test-only crates, `#[cfg(test)]`
//! / `#[cfg(all(test, ...))]` items, and out-of-line modules declared under
//! them) and flags any `.expect("…")` call whose string literal does not start
//! with `"invariant: "`.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

pub(crate) mod debt_ratchets;
pub(crate) mod disallowed_methods;
pub(crate) mod sqlite_result_drops;
pub(crate) mod tuple_packing;

use std::path::Path;

use anyhow::{Context as _, Result};
use syn::visit::{self, Visit};

use crate::check::Finding;
use crate::rust_source::{
    OutOfLineTestMods, has_cfg_test, impl_item_attributes, is_production_rust, item_attributes,
};
use crate::tree;

const INVARIANT_PREFIX: &str = "invariant: ";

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
        if !source.contains("expect") && !source.contains("mod ") {
            continue;
        }
        let file = syn::parse_file(&source).with_context(|| format!("parsing {path}"))?;
        out_of_line_tests.collect(&path, &file);
        parsed.push((path, file));
    }

    for (path, file) in &parsed {
        if out_of_line_tests.contains(path) {
            continue;
        }
        let mut visitor = Checker {
            path,
            findings: &mut findings,
        };
        visitor.visit_file(file);
    }

    findings.extend(sqlite_result_drops::check(root)?);
    findings.extend(tuple_packing::check(root)?);
    Ok(findings)
}

#[cfg(test)]
fn check_file(path: &str, source: &str, findings: &mut Vec<Finding>) -> Result<()> {
    let file = syn::parse_file(source).with_context(|| format!("parsing {path}"))?;
    let mut visitor = Checker { path, findings };
    visitor.visit_file(&file);
    Ok(())
}

struct Checker<'a> {
    path: &'a str,
    findings: &'a mut Vec<Finding>,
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

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if call.method == "expect"
            && call.args.len() == 1
            && let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(lit),
                ..
            }) = &call.args[0]
            && !lit.value().starts_with(INVARIANT_PREFIX)
        {
            self.push_finding(call.method.span().start().line);
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.scan_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }
}

impl Checker<'_> {
    fn push_finding(&mut self, line: usize) {
        self.findings.push(Finding::new(
            "expect-invariant",
            format!("{}:{line}", self.path),
            "`.expect(\"...\")` in production code must start with `\"invariant: \"` (STYLE.md)",
        ));
    }

    fn scan_tokens(&mut self, tokens: proc_macro2::TokenStream) {
        let mut iter = tokens.into_iter().peekable();
        let mut prev_was_dot = false;
        while let Some(tree) = iter.next() {
            match tree {
                proc_macro2::TokenTree::Group(group) => {
                    self.scan_tokens(group.stream());
                    prev_was_dot = false;
                }
                proc_macro2::TokenTree::Punct(punct)
                    if punct.as_char() == '.' && punct.spacing() == proc_macro2::Spacing::Alone =>
                {
                    prev_was_dot = true;
                }
                proc_macro2::TokenTree::Ident(ident) => {
                    if prev_was_dot
                        && ident == "expect"
                        && let Some(proc_macro2::TokenTree::Group(group)) = iter.peek()
                        && group.delimiter() == proc_macro2::Delimiter::Parenthesis
                        && let Ok(lit) = syn::parse2::<syn::LitStr>(group.stream())
                        && !lit.value().starts_with(INVARIANT_PREFIX)
                    {
                        self.push_finding(ident.span().start().line);
                    }
                    prev_was_dot = false;
                }
                proc_macro2::TokenTree::Punct(_) | proc_macro2::TokenTree::Literal(_) => {
                    prev_was_dot = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{OutOfLineTestMods, check_file, is_production_rust};

    #[test]
    fn valid_invariant_prefix_passes() {
        let source = r#"
            fn f(value: Option<usize>) -> usize {
                value.expect("invariant: caller validated non-empty list")
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/lib.rs", source, &mut findings).expect("parse fixture");
        assert!(findings.is_empty());
    }

    #[test]
    fn missing_invariant_prefix_is_flagged() {
        let source = r#"
            fn f(value: Option<usize>) -> usize {
                value.expect("list should not be empty")
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/lib.rs", source, &mut findings).expect("parse fixture");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "expect-invariant");
        assert_eq!(findings[0].subject, "crates/example/src/lib.rs:3");
    }

    #[test]
    fn cfg_test_and_cfg_all_test_modules_and_items_are_skipped() {
        let source = r#"
            #[cfg(test)]
            fn helper(value: Option<usize>) -> usize {
                value.expect("test helper")
            }

            struct Thing;
            impl Thing {
                #[cfg(test)]
                fn test_only(&self, value: Option<usize>) -> usize {
                    value.expect("test method")
                }
            }

            #[cfg(test)]
            mod tests {
                #[test]
                fn t() {
                    let _ = Some(1).expect("test assertion");
                }
            }

            #[cfg(all(test, not(goodfetch_loom)))]
            mod non_loom_tests {
                #[test]
                fn t() {
                    let _ = Some(1).expect("non-loom test assertion");
                }
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/lib.rs", source, &mut findings).expect("parse fixture");
        assert!(findings.is_empty());
    }

    #[test]
    fn out_of_line_cfg_test_modules_are_collected() {
        let lib_file = syn::parse_file(
            r"
            mod prod;
            #[cfg(test)]
            mod metamorphic;
            ",
        )
        .expect("parse lib fixture");
        let bridge_file = syn::parse_file(
            r#"
            #[cfg(all(test, target_os = "linux"))]
            mod bridge_sink;
            "#,
        )
        .expect("parse bridge fixture");

        let mut mods = OutOfLineTestMods::default();
        mods.collect("crates/example/src/lib.rs", &lib_file);
        mods.collect("crates/example/src/bridge.rs", &bridge_file);

        assert!(mods.contains("crates/example/src/metamorphic.rs"));
        assert!(mods.contains("crates/example/src/metamorphic/sub.rs"));
        assert!(mods.contains("crates/example/src/bridge/bridge_sink.rs"));
        assert!(mods.contains("crates/example/src/bridge/bridge_sink/sub.rs"));
        assert!(!mods.contains("crates/example/src/prod.rs"));
    }

    #[test]
    fn non_literal_and_format_arguments_are_ignored_cleanly() {
        let source = r#"
            fn f(value: Option<usize>, msg: &str) -> usize {
                let first = value.expect(msg);
                let second = value.expect(&format!("missing id {first}"));
                second
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/lib.rs", source, &mut findings).expect("parse fixture");
        assert!(findings.is_empty());
    }

    #[test]
    fn chained_expect_calls_are_each_checked() {
        let source = r#"
            fn f(outer: Option<Option<usize>>) -> usize {
                outer
                    .expect("invariant: outer present")
                    .expect("inner missing")
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/lib.rs", source, &mut findings).expect("parse fixture");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].subject, "crates/example/src/lib.rs:5");
    }

    #[test]
    fn expect_inside_macro_invocation_is_checked() {
        let source = r#"
            async fn f(a: Option<usize>, b: Option<usize>) {
                tokio::select! {
                    _ = async {} => {
                        let _ = a.expect("invariant: ok");
                        let _ = b.expect("missing");
                    }
                }
            }
        "#;
        let mut findings = Vec::new();
        check_file("crates/example/src/lib.rs", source, &mut findings).expect("parse fixture");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "expect-invariant");
        assert_eq!(findings[0].subject, "crates/example/src/lib.rs:6");
    }

    #[test]
    fn production_path_filter_excludes_non_production_paths() {
        assert!(is_production_rust("crates/goodfetch-engine/src/lib.rs"));
        assert!(is_production_rust(
            "crates/foxhound/goodfetch-frontier/src/queue.rs"
        ));
        assert!(!is_production_rust("crates/goodfetch-engine/tests/it.rs"));
        assert!(!is_production_rust(
            "crates/goodfetch-engine/src/foo/tests.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-test-support/src/lib.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-conformance/src/lib.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-simulation/src/lib.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-engine/src/generated/types.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-engine/benches/perf.rs"
        ));
        assert!(!is_production_rust(
            "crates/goodfetch-engine/examples/counts.rs"
        ));
    }
}
