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
use crate::tree;

/// Path fragments that hold no production code.
const LEFT_OUT: [&str; 9] = [
    "/tests/",
    "/benches/",
    "/examples/",
    "/fuzz/",
    "/build/",
    "/generated/",
    "crates/goodfetch-test-support/",
    "crates/goodfetch-conformance/",
    "crates/goodfetch-test-client/",
];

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

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for folder in ["crates", "proving-ground"] {
        if !root.join(folder).is_dir() {
            continue;
        }
        for path in tree::files(root, folder)? {
            if !is_production_code(&path) {
                continue;
            }
            let source = std::fs::read_to_string(root.join(&path))
                .with_context(|| format!("reading {path}"))?;
            check_file(&path, &source, &mut findings)?;
        }
    }
    Ok(findings)
}

fn check_file(path: &str, source: &str, findings: &mut Vec<Finding>) -> Result<()> {
    let file = syn::parse_file(source).with_context(|| format!("parsing {path}"))?;
    let mut visitor = Checker {
        path,
        in_sync: is_sync_module(path),
        findings,
        seen: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(())
}

struct Checker<'a> {
    path: &'a str,
    in_sync: bool,
    findings: &'a mut Vec<Finding>,
    seen: BTreeSet<(&'static str, usize)>,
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
}

impl<'ast> Visit<'ast> for Checker<'_> {
    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        if has_cfg_test(&module.attrs) {
            return;
        }
        visit::visit_item_mod(self, module);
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
        if self.in_sync && call.method == "into_inner" && !is_self_field(&call.receiver) {
            self.push(
                "interrupted-lock-poison-recovery",
                call.method.span().start().line,
                "calls `.into_inner()` inside a `sync` module on a value other than a `self` field (possible poison recovery; ADR 0148)",
            );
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
        ["std", "sync"] | ["tokio", "sync"] | ["parking_lot", ..]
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

fn has_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Ident>()
                .is_ok_and(|ident| ident == "test")
    })
}

/// Whether `path` is a crate's `sync` module (`.../src/sync.rs` or `.../src/sync/...`).
fn is_sync_module(path: &str) -> bool {
    path.ends_with("/src/sync.rs") || path.contains("/src/sync/")
}

/// Whether `path`, relative to the workspace root, is production Rust code.
fn is_production_code(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension == "rs")
        && !path.ends_with("tests.rs")
        && !path.ends_with("/build.rs")
        && !LEFT_OUT.iter().any(|part| path.contains(part))
}
