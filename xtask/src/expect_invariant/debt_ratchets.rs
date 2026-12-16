//! Per-crate strictly non-growing debt ratchets (`OD-21` / `P2-H`): reads
//! `ci/debt-ratchets.toml` and enforces exact per-crate ceilings across
//! production Rust `src/` under `crates/` and `proving-ground/` (excluding
//! test-only crates, `tests/`, `benches/`, `examples/`, `generated/`, and
//! `#[cfg(test)] mod ...` blocks/files) for:
//!
//! 1. `blanket_disallowed_expects`: module-level `#![expect(clippy::disallowed_*)]`
//!    (plus `allow`, active `cfg_attr`, and outer `mod` blanket equivalents),
//! 2. `size_header_files`: production `.rs` files carrying a `Size:` line in
//!    their `//!` header (matching `xtask/src/modules.rs`), and
//! 3. `non_module_cfg_test_items`: non-module `#[cfg(test)]` items in
//!    production `src/` (excluding `#[cfg(test)] mod ...;` / `mod ... { ... }`).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::str::FromStr as _;

use anyhow::{Context as _, Result, ensure};
use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens as _;
use serde::Deserialize;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};

use crate::check::Finding;
use crate::rust_source::{
    OutOfLineTestMods, has_cfg_test, impl_item_attributes, is_production_rust, item_attributes,
    needs_test, trait_item_attributes,
};
use crate::tree;

const MANIFEST_PATH: &str = "ci/debt-ratchets.toml";
const MANIFEST_VERSION: u32 = 1;
const SCAN_ROOTS: [&str; 2] = ["crates", "proving-ground"];

const GROWN_KIND: &str = "debt-ratchet-grown";
const STALE_KIND: &str = "debt-ratchet-stale";
const INVALID_BASELINE_KIND: &str = "debt-ratchet-baseline-invalid";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Metric {
    BlanketDisallowedExpects,
    SizeHeaderFiles,
    NonModuleCfgTestItems,
}

impl Metric {
    const ALL: [Self; 3] = [
        Self::BlanketDisallowedExpects,
        Self::SizeHeaderFiles,
        Self::NonModuleCfgTestItems,
    ];

    const fn key(self) -> &'static str {
        match self {
            Self::BlanketDisallowedExpects => "blanket_disallowed_expects",
            Self::SizeHeaderFiles => "size_header_files",
            Self::NonModuleCfgTestItems => "non_module_cfg_test_items",
        }
    }

    const fn description(self) -> &'static str {
        match self {
            Self::BlanketDisallowedExpects => {
                "module-level `#![expect(clippy::disallowed_*)]` waiver(s)"
            }
            Self::SizeHeaderFiles => "`Size:` header file(s)",
            Self::NonModuleCfgTestItems => "non-module `#[cfg(test)]` item(s) in production `src/`",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BaselineManifest {
    version: u32,
    #[serde(default)]
    blanket_disallowed_expects: BTreeMap<String, usize>,
    #[serde(default)]
    size_header_files: BTreeMap<String, usize>,
    #[serde(default)]
    non_module_cfg_test_items: BTreeMap<String, usize>,
}

impl BaselineManifest {
    fn table(&self, metric: Metric) -> &BTreeMap<String, usize> {
        match metric {
            Metric::BlanketDisallowedExpects => &self.blanket_disallowed_expects,
            Metric::SizeHeaderFiles => &self.size_header_files,
            Metric::NonModuleCfgTestItems => &self.non_module_cfg_test_items,
        }
    }
}

#[derive(Default)]
struct CrateObservation {
    count: usize,
    sites: Vec<String>,
}

type MetricCounts = BTreeMap<Metric, BTreeMap<String, CrateObservation>>;

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let manifest_path = root.join(MANIFEST_PATH);
    let manifest_text = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {MANIFEST_PATH}"))?;
    let (baseline, mut findings) = parse_and_validate_manifest(&manifest_text)?;
    let observed = scan_workspace(root)?;
    compare_against_baseline(&baseline, &observed, &mut findings);
    Ok(findings)
}

fn parse_and_validate_manifest(toml_text: &str) -> Result<(BaselineManifest, Vec<Finding>)> {
    let baseline: BaselineManifest =
        toml::from_str(toml_text).with_context(|| format!("parsing {MANIFEST_PATH}"))?;
    ensure!(
        baseline.version == MANIFEST_VERSION,
        "unsupported {MANIFEST_PATH} version {} (expected {MANIFEST_VERSION})",
        baseline.version
    );

    let doc = toml_edit::DocumentMut::from_str(toml_text)
        .with_context(|| format!("parsing {MANIFEST_PATH} key order"))?;
    let mut findings = Vec::new();

    for metric in Metric::ALL {
        let section = metric.key();
        if let Some(item) = doc.get(section)
            && let Some(table) = item.as_table_like()
        {
            let mut prev_key: Option<&str> = None;
            for (key, _) in table.iter() {
                if key.is_empty() || key.trim() != key {
                    findings.push(Finding::new(
                        INVALID_BASELINE_KIND,
                        format!("{MANIFEST_PATH}[{section}]"),
                        format!("crate key `{key}` must be non-empty and trimmed"),
                    ));
                }
                if let Some(prev) = prev_key
                    && prev >= key
                {
                    findings.push(Finding::new(
                        INVALID_BASELINE_KIND,
                        format!("{MANIFEST_PATH}[{section}]"),
                        format!(
                            "crate keys in `[{section}]` must be strictly sorted: `{prev}` appears before `{key}`"
                        ),
                    ));
                }
                prev_key = Some(key);
            }
        }

        for (crate_name, &ceiling) in baseline.table(metric) {
            if ceiling == 0 {
                findings.push(Finding::new(
                    INVALID_BASELINE_KIND,
                    format!("{crate_name}/{section}"),
                    format!(
                        "zero ceiling `{crate_name} = 0` is forbidden in `{MANIFEST_PATH}` (`[{section}]`): omit crates with 0 debt"
                    ),
                ));
            }
        }
    }

    Ok((baseline, findings))
}

fn scan_workspace(root: &Path) -> Result<MetricCounts> {
    let mut parsed = Vec::new();
    let mut out_of_line_tests = OutOfLineTestMods::default();

    for scan_root in SCAN_ROOTS {
        if !root.join(scan_root).is_dir() {
            continue;
        }
        for path in tree::files(root, scan_root)? {
            if !is_production_rust(&path) {
                continue;
            }
            let Some(crate_name) = crate_name_for_path(&path) else {
                continue;
            };
            let source = std::fs::read_to_string(root.join(&path))
                .with_context(|| format!("reading {path}"))?;
            let file = syn::parse_file(&source).with_context(|| format!("parsing {path}"))?;
            out_of_line_tests.collect(&path, &file);
            parsed.push((crate_name.to_owned(), path, file));
        }
    }

    let mut observed: MetricCounts = BTreeMap::new();
    for (crate_name, path, file) in &parsed {
        if out_of_line_tests.contains(path) || has_cfg_test(&file.attrs) {
            continue;
        }
        let mut scanner = FileMetricsScanner {
            path,
            blanket_disallowed_sites: Vec::new(),
            has_size_header: false,
            cfg_test_item_sites: Vec::new(),
        };
        scanner.visit_file(file);

        record_sites(
            &mut observed,
            Metric::BlanketDisallowedExpects,
            crate_name,
            scanner.blanket_disallowed_sites,
        );
        if scanner.has_size_header {
            record_sites(
                &mut observed,
                Metric::SizeHeaderFiles,
                crate_name,
                vec![path.clone()],
            );
        }
        record_sites(
            &mut observed,
            Metric::NonModuleCfgTestItems,
            crate_name,
            scanner.cfg_test_item_sites,
        );
    }

    Ok(observed)
}

fn record_sites(observed: &mut MetricCounts, metric: Metric, crate_name: &str, sites: Vec<String>) {
    if sites.is_empty() {
        return;
    }
    let entry = observed
        .entry(metric)
        .or_default()
        .entry(crate_name.to_owned())
        .or_default();
    entry.count += sites.len();
    entry.sites.extend(sites);
}

fn compare_against_baseline(
    baseline: &BaselineManifest,
    observed: &MetricCounts,
    findings: &mut Vec<Finding>,
) {
    for metric in Metric::ALL {
        let baseline_table = baseline.table(metric);
        let observed_table = observed.get(&metric);
        let mut all_crates: BTreeSet<&str> = baseline_table.keys().map(String::as_str).collect();
        if let Some(obs) = observed_table {
            all_crates.extend(obs.keys().map(String::as_str));
        }

        for crate_name in all_crates {
            let expected = baseline_table.get(crate_name).copied().unwrap_or(0);
            let (actual, sites) = observed_table
                .and_then(|obs| obs.get(crate_name))
                .map_or((0, &[][..]), |entry| (entry.count, entry.sites.as_slice()));

            let section = metric.key();
            let desc = metric.description();
            let subject = format!("{crate_name}/{section}");

            match actual.cmp(&expected) {
                Ordering::Equal => {}
                Ordering::Greater if expected == 0 => {
                    findings.push(Finding::new(
                        GROWN_KIND,
                        subject,
                        format!(
                            "unlisted crate `{crate_name}` has {actual} {desc} (ceiling is 0 in `{MANIFEST_PATH}` `[{section}]`): remove the debt rather than raising the ratchet (offending: {})",
                            sites.join(", ")
                        ),
                    ));
                }
                Ordering::Greater => {
                    let delta = actual - expected;
                    findings.push(Finding::new(
                        GROWN_KIND,
                        subject,
                        format!(
                            "crate `{crate_name}` has {actual} {desc} vs ceiling {expected} in `{MANIFEST_PATH}` `[{section}]` (+{delta}): remove the added debt rather than raising the ratchet (offending: {})",
                            sites.join(", ")
                        ),
                    ));
                }
                Ordering::Less if actual == 0 => {
                    findings.push(Finding::new(
                        STALE_KIND,
                        subject,
                        format!(
                            "stale ratchet in `{MANIFEST_PATH}` `[{section}]`: crate `{crate_name}` dropped from {expected} to 0 {desc}; remove `{crate_name} = {expected}`"
                        ),
                    ));
                }
                Ordering::Less => {
                    findings.push(Finding::new(
                        STALE_KIND,
                        subject,
                        format!(
                            "stale ratchet in `{MANIFEST_PATH}` `[{section}]`: crate `{crate_name}` dropped from {expected} to {actual} {desc}; lower `{crate_name}` from {expected} to {actual}"
                        ),
                    ));
                }
            }
        }
    }
}

/// Maps a workspace-relative production Rust path to its Cargo crate name.
/// Paths outside a workspace crate's top-level `src/` (such as starter
/// templates under `crates/goodfetch-collie/starters/`) return `None`.
fn crate_name_for_path(path: &str) -> Option<&str> {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["crates", "foxhound", "sinks", crate_name, "src", ..] => Some(*crate_name),
        ["crates", "foxhound", crate_name, "src", ..] if *crate_name != "sinks" => {
            Some(*crate_name)
        }
        ["crates", crate_name, "src", ..] if *crate_name != "foxhound" => Some(*crate_name),
        ["proving-ground", "src", ..] => Some("goodfetch-proving-ground"),
        _ => None,
    }
}

struct FileMetricsScanner<'a> {
    path: &'a str,
    blanket_disallowed_sites: Vec<String>,
    has_size_header: bool,
    cfg_test_item_sites: Vec<String>,
}

impl FileMetricsScanner<'_> {
    fn collect_blanket_disallowed(&mut self, attrs: &[syn::Attribute]) {
        for attr in attrs {
            let hits = count_disallowed_in_meta(&attr.meta);
            if hits > 0 {
                let line = attr.pound_token.span.start().line;
                for _ in 0..hits {
                    self.blanket_disallowed_sites
                        .push(format!("{}:{line}", self.path));
                }
            }
        }
    }

    fn record_cfg_test_if_present(&mut self, attrs: &[syn::Attribute]) -> bool {
        if !has_cfg_test(attrs) {
            return false;
        }
        let line = first_cfg_test_line(attrs).unwrap_or(1);
        self.cfg_test_item_sites
            .push(format!("{}:{line}", self.path));
        true
    }
}

impl<'ast> Visit<'ast> for FileMetricsScanner<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        self.collect_blanket_disallowed(&file.attrs);
        self.has_size_header = has_size_header(file);
        visit::visit_file(self, file);
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        if let syn::Item::Mod(item_mod) = item {
            if has_cfg_test(&item_mod.attrs) {
                return;
            }
            visit::visit_item(self, item);
            return;
        }
        if self.record_cfg_test_if_present(item_attributes(item)) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_item_mod(&mut self, item_mod: &'ast syn::ItemMod) {
        if has_cfg_test(&item_mod.attrs) {
            return;
        }
        self.collect_blanket_disallowed(&item_mod.attrs);
        visit::visit_item_mod(self, item_mod);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if self.record_cfg_test_if_present(impl_item_attributes(item)) {
            return;
        }
        visit::visit_impl_item(self, item);
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if self.record_cfg_test_if_present(trait_item_attributes(item)) {
            return;
        }
        visit::visit_trait_item(self, item);
    }

    fn visit_foreign_item(&mut self, item: &'ast syn::ForeignItem) {
        if self.record_cfg_test_if_present(foreign_item_attributes(item)) {
            return;
        }
        visit::visit_foreign_item(self, item);
    }
}

fn foreign_item_attributes(item: &syn::ForeignItem) -> &[syn::Attribute] {
    match item {
        syn::ForeignItem::Fn(item) => &item.attrs,
        syn::ForeignItem::Static(item) => &item.attrs,
        syn::ForeignItem::Type(item) => &item.attrs,
        syn::ForeignItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

fn first_cfg_test_line(attrs: &[syn::Attribute]) -> Option<usize> {
    attrs.iter().find_map(|attr| {
        (attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Meta>()
                .is_ok_and(|predicate| needs_test(&predicate)))
        .then(|| attr.pound_token.span.start().line)
    })
}

/// Matches `xtask/src/modules.rs`'s exact `Size:` header rule.
fn has_size_header(file: &syn::File) -> bool {
    file.attrs.iter().any(|attribute| {
        attribute.path().is_ident("doc")
            && attribute.meta.require_name_value().is_ok_and(|pair| {
                pair.value
                    .to_token_stream()
                    .to_string()
                    .trim_matches('"')
                    .trim_start()
                    .starts_with("Size:")
            })
    })
}

struct CfgAttrArgs {
    inactive_or_test: bool,
    nested: Punctuated<syn::Meta, syn::Token![,]>,
}

impl Parse for CfgAttrArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let inactive_or_test = if input.peek(syn::LitBool) {
            let lit: syn::LitBool = input.parse()?;
            !lit.value
        } else {
            let predicate: syn::Meta = input.parse()?;
            needs_test(&predicate)
        };
        if input.is_empty() {
            return Ok(Self {
                inactive_or_test,
                nested: Punctuated::new(),
            });
        }
        input.parse::<syn::Token![,]>()?;
        let nested = Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated(input)?;
        Ok(Self {
            inactive_or_test,
            nested,
        })
    }
}

fn count_disallowed_in_meta(meta: &syn::Meta) -> usize {
    let syn::Meta::List(list) = meta else {
        return 0;
    };
    if list.path.is_ident("expect") || list.path.is_ident("allow") {
        return list
            .parse_args_with(Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
            .map_or_else(
                |_| usize::from(tokens_mention_disallowed_lint(&list.tokens)),
                |nested| {
                    nested
                        .iter()
                        .filter(|entry| is_clippy_disallowed_lint(entry))
                        .count()
                },
            );
    }
    if list.path.is_ident("cfg_attr") {
        return match list.parse_args::<CfgAttrArgs>() {
            Ok(parsed) if parsed.inactive_or_test => 0,
            Ok(parsed) => parsed.nested.iter().map(count_disallowed_in_meta).sum(),
            Err(_) => usize::from(fallback_cfg_attr_mentions_disallowed(&list.tokens)),
        };
    }
    0
}

fn is_clippy_disallowed_lint(meta: &syn::Meta) -> bool {
    let syn::Meta::Path(path) = meta else {
        return false;
    };
    let mut segments = path.segments.iter();
    matches!(
        (segments.next(), segments.next(), segments.next()),
        (Some(first), Some(second), None)
            if first.ident == "clippy" && second.ident.to_string().starts_with("disallowed_")
    )
}

fn fallback_cfg_attr_mentions_disallowed(tokens: &TokenStream) -> bool {
    let mut iter = tokens.clone().into_iter();
    for tree in iter.by_ref() {
        if let TokenTree::Punct(punct) = tree
            && punct.as_char() == ','
        {
            let rest: TokenStream = iter.collect();
            return tokens_mention_disallowed_lint(&rest);
        }
    }
    false
}

fn tokens_mention_disallowed_lint(tokens: &TokenStream) -> bool {
    tokens.clone().into_iter().any(|tree| match tree {
        TokenTree::Ident(ident) => ident.to_string().starts_with("disallowed_"),
        TokenTree::Group(group) => tokens_mention_disallowed_lint(&group.stream()),
        TokenTree::Punct(_) | TokenTree::Literal(_) => false,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{GROWN_KIND, INVALID_BASELINE_KIND, STALE_KIND, check};

    fn write_file(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent dirs");
        fs::write(path, body).expect("write fixture");
    }

    #[test]
    fn exact_match_passes_and_growth_fails_with_offending_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "ci/debt-ratchets.toml",
            r"
version = 1

[blanket_disallowed_expects]
example = 1

[size_header_files]
example = 1

[non_module_cfg_test_items]
example = 1
",
        );
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            r#"//! Example crate.
//!
//! Size: one concern.
#![expect(clippy::disallowed_methods, reason = "legacy")]

#[cfg(test)]
fn helper() {}
"#,
        );

        let pass = check(dir.path()).expect("run exact check");
        assert!(
            pass.is_empty(),
            "expected exact match to pass, got {} findings",
            pass.len()
        );

        write_file(
            dir.path(),
            "crates/example/src/extra.rs",
            r#"//! Extra file.
//!
//! Size: grew.
#![expect(clippy::disallowed_types, reason = "grew")]

#[cfg(test)]
const EXTRA: usize = 1;
"#,
        );

        let grew = check(dir.path()).expect("run growth check");
        assert_eq!(grew.len(), 3, "expected all 3 metrics to fail on growth");
        assert!(grew.iter().all(|finding| finding.kind == GROWN_KIND));
        assert!(
            grew.iter()
                .all(|finding| finding.message.contains("crates/example/src/extra.rs"))
        );
    }

    #[test]
    fn unlisted_crate_fails_for_every_metric_and_names_crate_and_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(dir.path(), "ci/debt-ratchets.toml", "version = 1\n");
        write_file(
            dir.path(),
            "crates/foxhound/goodfetch-new/src/lib.rs",
            r#"//! New crate.
//!
//! Size: oversized.
#![expect(clippy::disallowed_methods, reason = "unlisted")]

#[cfg(test)]
use std::fmt;
"#,
        );

        let findings = check(dir.path()).expect("run unlisted check");
        assert_eq!(findings.len(), 3);
        let subjects: Vec<&str> = findings.iter().map(|f| f.subject.as_str()).collect();
        assert_eq!(
            subjects,
            vec![
                "goodfetch-new/blanket_disallowed_expects",
                "goodfetch-new/size_header_files",
                "goodfetch-new/non_module_cfg_test_items",
            ]
        );
        assert!(findings.iter().all(|f| f.kind == GROWN_KIND));
        assert!(findings.iter().all(|f| {
            f.message.contains("unlisted crate `goodfetch-new`")
                && f.message
                    .contains("crates/foxhound/goodfetch-new/src/lib.rs")
        }));
    }

    #[test]
    fn stale_ceiling_fails_with_exact_lower_to_count_or_remove_guidance() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "ci/debt-ratchets.toml",
            r"
version = 1

[blanket_disallowed_expects]
example = 2
retired = 1

[size_header_files]
example = 1
",
        );
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            "#![expect(clippy::disallowed_methods, reason = \"one remaining\")]\npub fn ok() {}\n",
        );

        let findings = check(dir.path()).expect("run stale check");
        assert_eq!(findings.len(), 3);
        assert!(findings.iter().all(|f| f.kind == STALE_KIND));

        let lowered = findings
            .iter()
            .find(|f| f.subject == "example/blanket_disallowed_expects")
            .expect("lowered finding");
        assert!(
            lowered.message.contains("lower `example` from 2 to 1"),
            "unexpected message: {}",
            lowered.message
        );

        let retired = findings
            .iter()
            .find(|f| f.subject == "retired/blanket_disallowed_expects")
            .expect("retired finding");
        assert!(
            retired.message.contains("remove `retired = 1`"),
            "unexpected message: {}",
            retired.message
        );

        let zeroed_size = findings
            .iter()
            .find(|f| f.subject == "example/size_header_files")
            .expect("zeroed size finding");
        assert!(
            zeroed_size.message.contains("remove `example = 1`"),
            "unexpected message: {}",
            zeroed_size.message
        );
    }

    #[test]
    fn non_module_cfg_test_items_counts_items_and_excludes_cfg_test_modules() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "ci/debt-ratchets.toml",
            r"
version = 1

[non_module_cfg_test_items]
example = 11
",
        );
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            r#"
#[cfg(test)]
mod out_of_line_tests;

#[cfg(test)]
mod inline_tests {
    use std::fmt;
    fn helper() {}
    #[cfg(test)]
    const IGNORED_INSIDE_TEST_MOD: usize = 1;
}

#[cfg(all(test, unix))]
mod platform_tests {
    fn unix_helper() {}
}

#[cfg(feature = "test-util")]
pub fn feature_gated_not_cfg_test() {}

#[cfg(any(unix, test))]
fn compiled_in_prod_on_unix() {}

#[cfg(not(test))]
fn prod_only() {}

#[cfg(doctest)]
const DOCTEST_ONLY: usize = 0;

#[cfg(test)]
use std::path::PathBuf;

#[cfg(test)]
fn free_helper() {}

#[cfg(all(test, unix))]
fn platform_helper() {}

#[cfg(test)]
struct TestOnlyStruct;

#[cfg(test)]
const TEST_CONST: usize = 1;

#[cfg(test)]
static TEST_STATIC: usize = 2;

#[cfg(test)]
trait TestTrait {}

#[cfg(test)]
type TestAlias = usize;

pub struct Live;

#[cfg(test)]
impl Live {
    fn in_cfg_test_impl(&self) {}
}

impl Live {
    #[cfg(test)]
    fn method_helper(&self) {}
}

pub trait LiveTrait {
    #[cfg(test)]
    fn trait_helper(&self) {}
}
"#,
        );
        write_file(
            dir.path(),
            "crates/example/src/out_of_line_tests.rs",
            r#"//! Size: ignored because this file is a cfg(test) module.
#![expect(clippy::disallowed_methods, reason = "tests only")]

#[cfg(test)]
fn ignored_helper() {}
"#,
        );

        let exact = check(dir.path()).expect("run cfg(test) item check");
        assert!(
            exact.is_empty(),
            "expected exactly 11 non-module cfg(test) items, got: {:?}",
            exact
                .iter()
                .map(|f| (&f.subject, &f.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn cfg_attr_and_module_level_disallowed_expects_fail_closed_while_test_and_item_scoped_pass() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "ci/debt-ratchets.toml",
            r"
version = 1

[blanket_disallowed_expects]
example = 7
goodfetch-proving-ground = 1
",
        );
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            r#"
#![cfg_attr(unix, expect(clippy::disallowed_methods, reason = "platform"))]
#![cfg_attr(true, expect(clippy::disallowed_types, reason = "always active"))]
#![cfg_attr(not(false), cfg_attr(true, expect(clippy::disallowed_macros, reason = "nested")))]
#![cfg_attr(test, expect(clippy::disallowed_methods, reason = "tests only"))]
#![cfg_attr(false, expect(clippy::disallowed_methods, reason = "inactive"))]
#![cfg_attr(true, doc = "mentions disallowed_methods in docs only")]

mod inline_prod {
    #![expect(clippy::disallowed_methods, clippy::disallowed_types, reason = "two lints")]
}

#[expect(clippy::disallowed_methods, reason = "outer module waiver")]
mod sub;

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "test mod ignored")]
mod test_sub;

#[expect(clippy::disallowed_methods, reason = "item-scoped is allowed")]
pub fn scoped_item() {}
"#,
        );
        write_file(
            dir.path(),
            "crates/example/src/cfg_allow.rs",
            "#![cfg_attr(all(true, unix), allow(clippy::disallowed_methods))]\npub fn ok() {}\n",
        );
        write_file(dir.path(), "crates/example/src/sub.rs", "pub fn ok() {}\n");
        write_file(
            dir.path(),
            "crates/example/src/test_sub.rs",
            "#![expect(clippy::disallowed_methods, reason = \"test module\")]\n",
        );
        write_file(
            dir.path(),
            "proving-ground/src/net.rs",
            "#![expect(clippy::disallowed_types, reason = \"proving ground socket\")]\npub fn ok() {}\n",
        );

        let exact = check(dir.path()).expect("run cfg_attr check");
        assert!(
            exact.is_empty(),
            "expected exact cfg_attr counts (7 in example, 1 in proving-ground), got: {:?}",
            exact
                .iter()
                .map(|f| (&f.subject, &f.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn size_header_and_path_filtering_match_production_workspace_crates() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "ci/debt-ratchets.toml",
            r"
version = 1

[size_header_files]
goodfetch-example = 1
goodfetch-plugin-sink-sample = 1
",
        );
        write_file(
            dir.path(),
            "crates/goodfetch-example/src/big.rs",
            "//! Role.\n//!\n//! Size: single concern.\npub fn a() {}\n",
        );
        write_file(
            dir.path(),
            "crates/foxhound/sinks/goodfetch-plugin-sink-sample/src/lib.rs",
            "//! Size: sink.\npub fn b() {}\n",
        );
        // Non-matching comments and non-production paths must all be ignored.
        write_file(
            dir.path(),
            "crates/goodfetch-example/src/not_header.rs",
            "// Size: regular comment\n/// Size: item doc\npub fn c() {}\n",
        );
        write_file(
            dir.path(),
            "crates/goodfetch-example/src/generated/gen.rs",
            "//! Size: generated\n#![expect(clippy::disallowed_methods, reason = \"gen\")]\n",
        );
        write_file(
            dir.path(),
            "crates/goodfetch-example/starters/browser/rust/src/main.rs",
            "//! Size: starter template\n#![expect(clippy::disallowed_methods, reason = \"starter\")]\n",
        );
        write_file(
            dir.path(),
            "crates/goodfetch-test-support/src/lib.rs",
            "//! Size: test support\n#![expect(clippy::disallowed_methods, reason = \"test\")]\n",
        );
        write_file(
            dir.path(),
            "crates/goodfetch-example/tests/it.rs",
            "//! Size: integration test\n#![expect(clippy::disallowed_methods, reason = \"test\")]\n",
        );

        let findings = check(dir.path()).expect("run size/path filter check");
        assert!(
            findings.is_empty(),
            "expected only production workspace crate Size: headers to count, got: {:?}",
            findings
                .iter()
                .map(|f| (&f.subject, &f.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn baseline_manifest_enforces_sorted_unique_nonzero_and_valid_schema() {
        let unsorted_dir = tempfile::tempdir().expect("tempdir");
        write_file(
            unsorted_dir.path(),
            "ci/debt-ratchets.toml",
            r"
version = 1

[size_header_files]
z-crate = 1
a-crate = 1
",
        );
        let unsorted = check(unsorted_dir.path()).expect("parse unsorted");
        assert!(
            unsorted.iter().any(|f| {
                f.kind == INVALID_BASELINE_KIND && f.message.contains("strictly sorted")
            }),
            "expected unsorted finding, got: {:?}",
            unsorted
                .iter()
                .map(|f| (f.kind, &f.subject, &f.message))
                .collect::<Vec<_>>()
        );

        let zero_dir = tempfile::tempdir().expect("tempdir");
        write_file(
            zero_dir.path(),
            "ci/debt-ratchets.toml",
            r"
version = 1

[blanket_disallowed_expects]
example = 0
",
        );
        let zero = check(zero_dir.path()).expect("parse zero");
        assert!(
            zero.iter()
                .any(|f| f.kind == INVALID_BASELINE_KIND && f.message.contains("zero ceiling")),
            "expected zero-ceiling finding, got: {:?}",
            zero.iter()
                .map(|f| (f.kind, &f.subject, &f.message))
                .collect::<Vec<_>>()
        );

        let dup_dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dup_dir.path(),
            "ci/debt-ratchets.toml",
            "version = 1\n\n[size_header_files]\nexample = 1\nexample = 2\n",
        );
        assert!(
            check(dup_dir.path()).is_err(),
            "duplicate keys must fail closed"
        );

        let bad_ver_dir = tempfile::tempdir().expect("tempdir");
        write_file(bad_ver_dir.path(), "ci/debt-ratchets.toml", "version = 2\n");
        assert!(
            check(bad_ver_dir.path()).is_err(),
            "unsupported manifest version must fail closed"
        );

        let unknown_dir = tempfile::tempdir().expect("tempdir");
        write_file(
            unknown_dir.path(),
            "ci/debt-ratchets.toml",
            "version = 1\nextra = true\n",
        );
        assert!(
            check(unknown_dir.path()).is_err(),
            "unknown top-level field must fail closed"
        );
    }

    #[test]
    fn live_repo_baseline_manifest_is_valid_and_matches_workspace() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask crate sits under repository root");
        let findings = check(repo_root).expect("run live workspace debt-ratchets check");
        assert!(
            findings.is_empty(),
            "live ci/debt-ratchets.toml drifted from workspace: {:?}",
            findings
                .iter()
                .map(|f| (f.kind, &f.subject, &f.message))
                .collect::<Vec<_>>()
        );
    }
}
