//! Shrink-only ratchet against blanket `#![allow|expect(clippy::disallowed_methods)]`
//! waivers in production Rust source files (`OD-02` / `OD-03` / `OD-11`).
//!
//! Scans non-test production Rust source files under `crates/` and
//! `proving-ground/` (reusing `rust_source`'s production-path filter and
//! out-of-line `#[cfg(test)]` module collector) and flags:
//! - any unratcheted production file carrying a file-level or non-test module
//!   blanket `#[allow|expect(clippy::disallowed_methods)]` /
//!   `#![allow|expect(clippy::disallowed_methods)]` attribute (including inside
//!   `cfg_attr(..., ...)` on either inline `mod inner { ... }` or out-of-line
//!   `mod sub;`), and
//! - any stale entry in [`ALLOWED_PROD_FILES`] whose file no longer carries a
//!   blanket waiver (shrink-only ratchet).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use syn::visit::{self, Visit};

use crate::check::Finding;
use crate::rust_source::{
    OutOfLineTestMods, has_cfg_test, is_production_rust, item_attributes, needs_test,
};
use crate::tree;

const CHECK_KIND: &str = "disallowed-methods";

const SCAN_ROOTS: [&str; 2] = ["crates", "proving-ground"];

/// Shrink-only allowlist of existing production files that still carry a
/// blanket file-level or module-level `allow|expect(clippy::disallowed_methods)`
/// waiver.
///
/// Removing a waiver from one of these files requires removing its path here in
/// the same change; adding a new file here is forbidden without explicit review.
const ALLOWED_PROD_FILES: [&str; 45] = [
    "crates/goodfetch-collie-client/src/file_saving.rs",
    "crates/goodfetch-collie/src/executable/daemon.rs",
    "crates/goodfetch-collie/src/executable/daemon/launched.rs",
    "crates/goodfetch-collie/src/executable/daemon/reaper.rs",
    "crates/goodfetch-collie/src/executable/doctor.rs",
    "crates/goodfetch-collie/src/executable/doctor/bug_report.rs",
    "crates/goodfetch-collie/src/executable/init.rs",
    "crates/goodfetch-collie/src/executable/log_file.rs",
    "crates/goodfetch-collie/src/executable/service.rs",
    "crates/goodfetch-collie/src/executable/skills.rs",
    "crates/goodfetch-confinement/src/bin/goodfetch-confinement-probe.rs",
    "crates/goodfetch-confinement/src/linux/mounts.rs",
    "crates/goodfetch-engine/src/age_notice.rs",
    "crates/goodfetch-engine/src/attached/files.rs",
    "crates/goodfetch-engine/src/browser_cache/artifact.rs",
    "crates/goodfetch-engine/src/browser_cache/extract.rs",
    "crates/goodfetch-engine/src/browser_cache/record.rs",
    "crates/goodfetch-engine/src/browser_cache/runtime.rs",
    "crates/goodfetch-engine/src/browser_cache/store.rs",
    "crates/goodfetch-engine/src/checkpoint.rs",
    "crates/goodfetch-engine/src/children.rs",
    "crates/goodfetch-engine/src/daemon/files.rs",
    "crates/goodfetch-engine/src/governor/storage/disks/unix.rs",
    "crates/goodfetch-engine/src/governor/system/linux.rs",
    "crates/goodfetch-engine/src/installed.rs",
    "crates/goodfetch-engine/src/ledger/authority.rs",
    "crates/goodfetch-engine/src/plugin_add.rs",
    "crates/goodfetch-engine/src/plugin_bundle.rs",
    "crates/goodfetch-engine/src/plugin_index.rs",
    "crates/goodfetch-engine/src/plugin_install.rs",
    "crates/goodfetch-engine/src/plugin_setup.rs",
    "crates/goodfetch-engine/src/plugin_store.rs",
    "crates/goodfetch-engine/src/recipe.rs",
    "crates/goodfetch-engine/src/run_files/carry.rs",
    "crates/goodfetch-engine/src/run_files/save.rs",
    "crates/goodfetch-engine/src/runs/import.rs",
    "crates/goodfetch-engine/src/secrets/secretfile.rs",
    "crates/goodfetch-engine/src/settings/files.rs",
    "crates/goodfetch-engine/src/upgrade.rs",
    "crates/goodfetch-filter-broker/src/win32.rs",
    "crates/goodfetch-page/src/clean_up_versions.rs",
    "crates/goodfetch-page/src/human_input/recordings.rs",
    "crates/goodfetch-saved-file/src/partial.rs",
    "proving-ground/src/browser_builds.rs",
    "proving-ground/src/firefox_profile.rs",
];

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    check_with_allowlist(root, &ALLOWED_PROD_FILES)
}

fn check_with_allowlist(root: &Path, allowlist: &[&str]) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    let existing_roots: Vec<&str> = SCAN_ROOTS
        .iter()
        .copied()
        .filter(|dir| root.join(dir).is_dir())
        .collect();
    if existing_roots.is_empty() {
        return Ok(findings);
    }

    let mut parsed = Vec::new();
    let mut out_of_line_tests = OutOfLineTestMods::default();

    for scan_root in existing_roots {
        for path in tree::files(root, scan_root)? {
            if !is_production_rust(&path) {
                continue;
            }
            let source = std::fs::read_to_string(root.join(&path))
                .with_context(|| format!("reading {path}"))?;
            let has_waiver_text = source.contains("disallowed_methods");
            if !has_waiver_text && !source.contains("mod ") {
                continue;
            }
            let file = syn::parse_file(&source).with_context(|| format!("parsing {path}"))?;
            out_of_line_tests.collect(&path, &file);
            if has_waiver_text {
                parsed.push((path, file));
            }
        }
    }

    let allowed: BTreeSet<&str> = allowlist.iter().copied().collect();
    let mut found_files = BTreeSet::new();

    for (path, file) in &parsed {
        if out_of_line_tests.contains(path) {
            continue;
        }
        let mut visitor = BlanketWaiverVisitor { found: false };
        visitor.visit_file(file);
        if visitor.found {
            found_files.insert(path.as_str());
            if !allowed.contains(path.as_str()) {
                findings.push(Finding::new(
                    CHECK_KIND,
                    path.clone(),
                    "blanket `allow|expect(clippy::disallowed_methods)` on a file or module in production code is forbidden outside the shrink-only ratchet; scope `#[expect]` to the specific item instead",
                ));
            }
        }
    }

    for &entry in &allowed {
        if !found_files.contains(entry) {
            findings.push(Finding::new(
                CHECK_KIND,
                entry,
                "stale entry in `disallowed_methods::ALLOWED_PROD_FILES`: file no longer has a blanket `clippy::disallowed_methods` waiver; remove it from the ratchet",
            ));
        }
    }

    Ok(findings)
}

struct BlanketWaiverVisitor {
    found: bool,
}

impl<'ast> Visit<'ast> for BlanketWaiverVisitor {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if attrs_have_blanket_waiver(&file.attrs) {
            self.found = true;
            return;
        }
        visit::visit_file(self, file);
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        if self.found || has_cfg_test(item_attributes(item)) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        if self.found || has_cfg_test(&module.attrs) {
            return;
        }
        if attrs_have_blanket_waiver(&module.attrs) {
            self.found = true;
            return;
        }
        visit::visit_item_mod(self, module);
    }
}

fn attrs_have_blanket_waiver(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .any(|attr| meta_waives_disallowed_methods(&attr.meta))
}

fn meta_waives_disallowed_methods(meta: &syn::Meta) -> bool {
    let syn::Meta::List(list) = meta else {
        return false;
    };
    if list.path.is_ident("allow") || list.path.is_ident("expect") {
        return list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .map_or_else(
                |_| tokens_mention_ident(&list.tokens, "disallowed_methods"),
                |nested| nested.iter().any(is_disallowed_methods_lint),
            );
    }
    if list.path.is_ident("cfg_attr") {
        return cfg_attr_waives_disallowed_methods(list);
    }
    false
}

fn cfg_attr_waives_disallowed_methods(list: &syn::MetaList) -> bool {
    let Some((predicate_tokens, rest_tokens)) = split_first_top_level_comma(&list.tokens) else {
        return false;
    };
    if predicate_is_inactive_or_test_only(predicate_tokens) {
        return false;
    }
    syn::parse::Parser::parse2(
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
        rest_tokens.clone(),
    )
    .map_or_else(
        |_| tokens_mention_ident(&rest_tokens, "disallowed_methods"),
        |nested| nested.iter().any(meta_waives_disallowed_methods),
    )
}

/// Splits `tokens` at the first top-level `,` into `(predicate, rest)`.
/// Returns `None` when `tokens` contains no top-level comma.
fn split_first_top_level_comma(
    tokens: &proc_macro2::TokenStream,
) -> Option<(proc_macro2::TokenStream, proc_macro2::TokenStream)> {
    let mut predicate = Vec::new();
    let mut iter = tokens.clone().into_iter();
    for tree in iter.by_ref() {
        if let proc_macro2::TokenTree::Punct(punct) = &tree
            && punct.as_char() == ','
        {
            return Some((predicate.into_iter().collect(), iter.collect()));
        }
        predicate.push(tree);
    }
    None
}

fn predicate_is_inactive_or_test_only(predicate: proc_macro2::TokenStream) -> bool {
    if let Ok(lit) = syn::parse2::<syn::LitBool>(predicate.clone()) {
        return !lit.value;
    }
    syn::parse2::<syn::Meta>(predicate).is_ok_and(|meta| needs_test(&meta))
}

fn tokens_mention_ident(tokens: &proc_macro2::TokenStream, target: &str) -> bool {
    tokens.clone().into_iter().any(|tree| match tree {
        proc_macro2::TokenTree::Ident(ident) => ident == target,
        proc_macro2::TokenTree::Group(group) => tokens_mention_ident(&group.stream(), target),
        proc_macro2::TokenTree::Punct(_) | proc_macro2::TokenTree::Literal(_) => false,
    })
}

fn is_disallowed_methods_lint(meta: &syn::Meta) -> bool {
    let syn::Meta::Path(path) = meta else {
        return false;
    };
    let mut segments = path.segments.iter();
    matches!(
        (segments.next(), segments.next(), segments.next()),
        (Some(first), Some(second), None)
            if first.ident == "clippy" && second.ident == "disallowed_methods"
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{CHECK_KIND, check_with_allowlist};

    fn write_file(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent dirs");
        fs::write(path, body).expect("write fixture");
    }

    #[test]
    fn ratcheted_prod_file_passes_and_unratcheted_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/allowed.rs",
            "#![expect(clippy::disallowed_methods, reason = \"legacy\")]\npub fn ok() {}\n",
        );
        let pass = check_with_allowlist(dir.path(), &["crates/example/src/allowed.rs"])
            .expect("run check");
        assert!(
            pass.is_empty(),
            "expected pass, got {} findings",
            pass.len()
        );

        write_file(
            dir.path(),
            "crates/example/src/new_waiver.rs",
            "#![allow(clippy::disallowed_methods)]\npub fn bad() {}\n",
        );
        let fail = check_with_allowlist(dir.path(), &["crates/example/src/allowed.rs"])
            .expect("run check");
        assert_eq!(fail.len(), 1);
        assert_eq!(fail[0].kind, CHECK_KIND);
        assert_eq!(fail[0].subject, "crates/example/src/new_waiver.rs");
    }

    #[test]
    fn stale_ratchet_entry_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/cleaned.rs",
            "pub fn clean() {}\n",
        );
        let findings = check_with_allowlist(dir.path(), &["crates/example/src/cleaned.rs"])
            .expect("run check");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, CHECK_KIND);
        assert_eq!(findings[0].subject, "crates/example/src/cleaned.rs");
        assert!(findings[0].message.contains("stale entry"));
    }

    #[test]
    fn inline_non_test_mod_and_cfg_attr_blanket_waivers_fail() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/inline_mod.rs",
            "mod inner {\n    #![expect(clippy::disallowed_methods, reason = \"blanket\")]\n    pub fn f() {}\n}\n",
        );
        write_file(
            dir.path(),
            "proving-ground/src/cfg_waiver.rs",
            "#![cfg_attr(unix, expect(clippy::disallowed_methods, reason = \"blanket\"))]\npub fn g() {}\n",
        );
        let findings = check_with_allowlist(dir.path(), &[]).expect("run check");
        let subjects: Vec<&str> = findings.iter().map(|f| f.subject.as_str()).collect();
        assert_eq!(
            subjects,
            vec![
                "crates/example/src/inline_mod.rs",
                "proving-ground/src/cfg_waiver.rs",
            ]
        );
    }

    #[test]
    fn cfg_test_and_item_scoped_waivers_pass() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            r#"
#![cfg_attr(test, expect(clippy::disallowed_methods, reason = "tests only"))]

#[cfg(test)]
mod out_of_line;

#[cfg(test)]
mod inline_tests {
    #![expect(clippy::disallowed_methods, reason = "tests only")]
}

#[expect(clippy::disallowed_methods, reason = "scoped to single item")]
pub fn scoped_helper() {}
"#,
        );
        write_file(
            dir.path(),
            "crates/example/src/out_of_line.rs",
            "#![expect(clippy::disallowed_methods, reason = \"test module\")]\npub fn t() {}\n",
        );
        let findings = check_with_allowlist(dir.path(), &[]).expect("run check");
        assert!(
            findings.is_empty(),
            "expected pass, got {} findings",
            findings.len()
        );
    }

    #[test]
    fn outer_mod_blanket_waivers_fail_while_test_only_outer_mod_waivers_pass() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/outer_out_of_line.rs",
            "#[expect(clippy::disallowed_methods, reason = \"bypass\")]\nmod sub;\n",
        );
        write_file(
            dir.path(),
            "crates/example/src/outer_inline.rs",
            "#[allow(clippy::disallowed_methods)]\nmod inner {\n    pub fn f() {}\n}\n",
        );
        write_file(
            dir.path(),
            "crates/example/src/outer_cfg_attr.rs",
            "#[cfg_attr(all(), expect(clippy::disallowed_methods, reason = \"bypass\"))]\nmod sub;\n",
        );
        write_file(
            dir.path(),
            "crates/example/src/outer_test_only.rs",
            r#"
#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "tests only")]
mod test_sub;

#[cfg_attr(test, expect(clippy::disallowed_methods, reason = "tests only"))]
mod cfg_test_sub;
"#,
        );
        let findings = check_with_allowlist(dir.path(), &[]).expect("run check");
        let subjects: Vec<&str> = findings.iter().map(|f| f.subject.as_str()).collect();
        assert_eq!(
            subjects,
            vec![
                "crates/example/src/outer_cfg_attr.rs",
                "crates/example/src/outer_inline.rs",
                "crates/example/src/outer_out_of_line.rs",
            ]
        );
    }

    #[test]
    fn cfg_attr_boolean_and_arbitrary_predicates_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/cfg_true_file.rs",
            "#![cfg_attr(true, expect(clippy::disallowed_methods, reason = \"bypass\"))]\npub fn a() {}\n",
        );
        write_file(
            dir.path(),
            "crates/example/src/cfg_true_mod.rs",
            "#[cfg_attr(true, allow(clippy::disallowed_methods))]\nmod sub;\n",
        );
        write_file(
            dir.path(),
            "crates/example/src/cfg_nested_true.rs",
            "#![cfg_attr(not(false), cfg_attr(true, expect(clippy::disallowed_methods, reason = \"nested\")))]\npub fn b() {}\n",
        );
        write_file(
            dir.path(),
            "crates/example/src/cfg_all_true.rs",
            "#![cfg_attr(all(true, unix), expect(clippy::disallowed_methods, reason = \"all bool\"))]\npub fn d() {}\n",
        );
        write_file(
            dir.path(),
            "crates/example/src/cfg_false_inactive.rs",
            "#![cfg_attr(false, expect(clippy::disallowed_methods, reason = \"inactive\"))]\npub fn c() {}\n",
        );
        write_file(
            dir.path(),
            "crates/example/src/cfg_true_doc_only.rs",
            "#![cfg_attr(true, doc = \"mentions disallowed_methods in docs\")]\npub fn e() {}\n",
        );
        let findings = check_with_allowlist(dir.path(), &[]).expect("run check");
        let subjects: Vec<&str> = findings.iter().map(|f| f.subject.as_str()).collect();
        assert_eq!(
            subjects,
            vec![
                "crates/example/src/cfg_all_true.rs",
                "crates/example/src/cfg_nested_true.rs",
                "crates/example/src/cfg_true_file.rs",
                "crates/example/src/cfg_true_mod.rs",
            ]
        );
    }
}
