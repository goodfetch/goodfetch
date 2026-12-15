//! The received-requests check (ADRs 0064 and 0086): a test reads the
//! requests the Proving ground's page hosts received only through
//! `ReceivedRequests`, the Proving ground's own reader in its interface
//! (`proving-ground/src/interface.rs`), which test support and the
//! conformance harness compile, whose `of_the_case` leaves out the
//! robots.txt the engine reads of each document's origin and the icon
//! Chromium asks for, both sent whenever they like, and whose `every` keeps
//! them for a claim about all a site saw. A count over the raw list raced
//! with them under load five times (fix-queue 53, 57, 64 and 71, and #1608).
//!
//! It reads every Rust file under `crates/` that names the observations,
//! and refuses each `["requests"]` index or `get("requests")` call on
//! anything but another index: a Run report's `["result"]["requests"]` is
//! another record. The Proving ground's own tests, outside `crates/`, check
//! the record itself.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use proc_macro2::Ident;
use syn::visit::{self, Visit};
use syn::{Expr, ExprIndex, ExprLit, ExprMethodCall, Lit};

use crate::check::Finding;
use crate::tree;

/// The identifier a file that reads the Proving ground's record names.
const OBSERVATIONS: &str = "observations";

/// The JSON key of the Proving ground's received requests list.
const REQUESTS_KEY: &str = "requests";

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for path in tree::files(root, "crates")? {
        let rust = Path::new(&path)
            .extension()
            .is_some_and(|extension| extension == "rs");
        if !rust {
            continue;
        }
        let text =
            std::fs::read_to_string(root.join(&path)).with_context(|| format!("reading {path}"))?;
        if !text.contains(OBSERVATIONS) || !text.contains(REQUESTS_KEY) {
            continue;
        }
        let Ok(file) = syn::parse_file(&text) else {
            // Compile-fail fixtures under `crates/` may contain intentional syntax errors.
            continue;
        };
        let mut visitor = RawReadVisitor::default();
        visitor.visit_file(&file);
        if !visitor.has_observations {
            continue;
        }
        for line in visitor.lines {
            findings.push(Finding::new(
                "raw-requests-read",
                format!("{path}:{line}"),
                "reads the Proving ground's requests itself; count them through `ReceivedRequests`: `of_the_case()` leaves out the engine's robots.txt reads and the browser's icons, `every()` keeps them for a claim about all a site saw, after a named state such as `robots_txt_read`",
            ));
        }
    }
    Ok(findings)
}

#[derive(Default)]
struct RawReadVisitor {
    has_observations: bool,
    lines: BTreeSet<usize>,
}

fn unwrap_parens(mut expr: &Expr) -> &Expr {
    while let Expr::Paren(paren) = expr {
        expr = &paren.expr;
    }
    expr
}

fn is_requests_literal(expr: &Expr) -> bool {
    matches!(
        unwrap_parens(expr),
        Expr::Lit(ExprLit {
            lit: Lit::Str(lit_str),
            ..
        }) if lit_str.value() == REQUESTS_KEY
    )
}

impl<'ast> Visit<'ast> for RawReadVisitor {
    fn visit_ident(&mut self, ident: &'ast Ident) {
        if ident == OBSERVATIONS {
            self.has_observations = true;
        }
    }

    fn visit_expr_index(&mut self, node: &'ast ExprIndex) {
        if is_requests_literal(&node.index) && !matches!(unwrap_parens(&node.expr), Expr::Index(_))
        {
            self.lines
                .insert(node.bracket_token.span.open().start().line);
        }
        visit::visit_expr_index(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        if node.method == "get"
            && node.args.len() == 1
            && is_requests_literal(&node.args[0])
            && !matches!(unwrap_parens(&node.receiver), Expr::Index(_))
        {
            self.lines.insert(node.method.span().start().line);
        }
        visit::visit_expr_method_call(self, node);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(source: &str) -> Vec<usize> {
        let file = syn::parse_file(source).expect("valid Rust snippet");
        let mut visitor = RawReadVisitor::default();
        visitor.visit_file(&file);
        if !visitor.has_observations {
            return Vec::new();
        }
        visitor.lines.into_iter().collect()
    }

    #[test]
    fn syn_visitor_catches_multiline_reads_and_ignores_comments_and_strings() {
        assert_eq!(
            scan(
                r#"fn multiline(observations: &Value) -> usize {
    observations
        .get("requests")
        .map_or(0, |_| 1)
}"#
            ),
            vec![3]
        );
        assert_eq!(
            scan(
                r#"fn multiline_index(observations: &Value) -> &Value {
    &observations
        ["requests"]
}"#
            ),
            vec![3]
        );
        assert_eq!(
            scan(
                r#"fn comments_and_strings(observations: &Value) -> &'static str {
    // observations["requests"]
    /* observations.get("requests") */
    let _ = observations;
    "observations[\"requests\"] observations.get(\"requests\")"
}"#
            ),
            Vec::<usize>::new()
        );
        assert_eq!(
            scan(
                r#"fn comment_only_observations(report: &Value) -> &Value {
    // mentions observations only in a comment
    &report["requests"]
}"#
            ),
            Vec::<usize>::new()
        );
    }
}
