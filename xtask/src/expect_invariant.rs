//! The `expect("invariant: …")` check (`STYLE.md`, `AGENTS.md`): every
//! production `.expect("…")` call names an invariant with the `"invariant: "`
//! prefix; anything input can trigger returns an error instead.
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

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use syn::visit::{self, Visit};

use crate::check::Finding;
use crate::tree;

const INVARIANT_PREFIX: &str = "invariant: ";

/// Path fragments that hold no production code.
const LEFT_OUT: [&str; 15] = [
    "/tests/",
    "/benches/",
    "/examples/",
    "/fuzz/",
    "/build/",
    "/generated/",
    "-compile-fail/",
    "crates/goodfetch-test-support/",
    "crates/goodfetch-conformance/",
    "crates/goodfetch-test-client/",
    "crates/goodfetch-simulation/",
    "goodfetch-scripted-engine",
    "goodfetch-toy-plugin",
    "goodfetch-scripted-plugin",
    "goodfetch-mcp-fixture-server",
];

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    if !root.join("crates").is_dir() {
        return Ok(findings);
    }

    let mut parsed = Vec::new();
    let mut test_only_files = BTreeSet::new();
    let mut test_only_dirs = BTreeSet::new();

    for path in tree::files(root, "crates")? {
        if !is_production_code(&path) {
            continue;
        }
        let source =
            std::fs::read_to_string(root.join(&path)).with_context(|| format!("reading {path}"))?;
        if !source.contains("expect") && !source.contains("mod ") {
            continue;
        }
        let file = syn::parse_file(&source).with_context(|| format!("parsing {path}"))?;
        collect_cfg_test_mod_paths(&path, &file, &mut test_only_files, &mut test_only_dirs);
        parsed.push((path, file));
    }

    for (path, file) in &parsed {
        if test_only_files.contains(path) || test_only_dirs.iter().any(|dir| path.starts_with(dir))
        {
            continue;
        }
        let mut visitor = Checker {
            path,
            findings: &mut findings,
        };
        visitor.visit_file(file);
    }

    Ok(findings)
}

#[cfg(test)]
fn check_file(path: &str, source: &str, findings: &mut Vec<Finding>) -> Result<()> {
    let file = syn::parse_file(source).with_context(|| format!("parsing {path}"))?;
    let mut visitor = Checker { path, findings };
    visitor.visit_file(&file);
    Ok(())
}

/// Collects file and folder paths for out-of-line `#[cfg(test)] mod name;`
/// declarations so test-only submodules in `src/` are skipped.
fn collect_cfg_test_mod_paths(
    parent_path: &str,
    file: &syn::File,
    files: &mut BTreeSet<String>,
    dirs: &mut BTreeSet<String>,
) {
    let Some(base_dir) = child_module_dir(parent_path) else {
        return;
    };
    for item in &file.items {
        if let syn::Item::Mod(module) = item
            && module.content.is_none()
            && has_cfg_test(&module.attrs)
        {
            let name = module.ident.to_string();
            files.insert(format!("{base_dir}/{name}.rs"));
            dirs.insert(format!("{base_dir}/{name}/"));
        }
    }
}

fn child_module_dir(parent_path: &str) -> Option<String> {
    if let Some(dir) = parent_path
        .strip_suffix("/lib.rs")
        .or_else(|| parent_path.strip_suffix("/main.rs"))
    {
        return Some(dir.to_owned());
    }
    parent_path.strip_suffix(".rs").map(ToOwned::to_owned)
}

struct Checker<'a> {
    path: &'a str,
    findings: &'a mut Vec<Finding>,
}

impl<'ast> Visit<'ast> for Checker<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if has_cfg_test(item_attrs(item)) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if has_cfg_test(impl_item_attrs(item)) {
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

fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(item) => &item.attrs,
        syn::Item::Enum(item) => &item.attrs,
        syn::Item::ExternCrate(item) => &item.attrs,
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::ForeignMod(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Macro(item) => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Static(item) => &item.attrs,
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::TraitAlias(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Union(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        _ => &[],
    }
}

fn impl_item_attrs(item: &syn::ImplItem) -> &[syn::Attribute] {
    match item {
        syn::ImplItem::Const(item) => &item.attrs,
        syn::ImplItem::Fn(item) => &item.attrs,
        syn::ImplItem::Type(item) => &item.attrs,
        syn::ImplItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

fn has_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Meta>()
                .is_ok_and(|meta| is_cfg_test_meta(&meta))
    })
}

fn is_cfg_test_meta(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|nested| nested.iter().any(is_cfg_test_meta)),
        _ => false,
    }
}

/// Whether `path`, relative to the workspace root, is production Rust code.
fn is_production_code(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension == "rs")
        && path.contains("/src/")
        && !path.ends_with("tests.rs")
        && !path.ends_with("/build.rs")
        && !LEFT_OUT.iter().any(|part| path.contains(part))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{check_file, collect_cfg_test_mod_paths, is_production_code};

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

        let mut files = BTreeSet::new();
        let mut dirs = BTreeSet::new();
        collect_cfg_test_mod_paths(
            "crates/example/src/lib.rs",
            &lib_file,
            &mut files,
            &mut dirs,
        );
        collect_cfg_test_mod_paths(
            "crates/example/src/bridge.rs",
            &bridge_file,
            &mut files,
            &mut dirs,
        );

        assert!(files.contains("crates/example/src/metamorphic.rs"));
        assert!(dirs.contains("crates/example/src/metamorphic/"));
        assert!(files.contains("crates/example/src/bridge/bridge_sink.rs"));
        assert!(dirs.contains("crates/example/src/bridge/bridge_sink/"));
        assert!(!files.contains("crates/example/src/prod.rs"));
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
        assert!(is_production_code("crates/goodfetch-engine/src/lib.rs"));
        assert!(is_production_code(
            "crates/foxhound/goodfetch-frontier/src/queue.rs"
        ));
        assert!(!is_production_code("crates/goodfetch-engine/tests/it.rs"));
        assert!(!is_production_code(
            "crates/goodfetch-engine/src/foo/tests.rs"
        ));
        assert!(!is_production_code(
            "crates/goodfetch-test-support/src/lib.rs"
        ));
        assert!(!is_production_code(
            "crates/goodfetch-conformance/src/lib.rs"
        ));
        assert!(!is_production_code(
            "crates/goodfetch-simulation/src/lib.rs"
        ));
        assert!(!is_production_code(
            "crates/goodfetch-engine/src/generated/types.rs"
        ));
        assert!(!is_production_code(
            "crates/goodfetch-engine/benches/perf.rs"
        ));
        assert!(!is_production_code(
            "crates/goodfetch-engine/examples/counts.rs"
        ));
    }
}
