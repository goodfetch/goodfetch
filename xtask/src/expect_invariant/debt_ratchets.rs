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
    reason = "xtask is synchronous; the blocking-fs and std::thread::scope bans target async crates (STYLE.md)"
)]

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::path::Path;
use std::str::FromStr as _;
use std::sync::atomic::Ordering as AtomicOrdering;

use anyhow::{Context as _, Result, ensure};
use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens as _;
use serde::Deserialize;
use syn::ext::IdentExt as _;
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};

use crate::check::Finding;
use crate::rust_source::{
    CfgPredicate, OutOfLineTestMods, has_cfg_test, impl_item_attributes, is_production_rust,
    item_attributes, path_is_unraw_ident, split_first_top_level_comma, test_builds_only_line,
    trait_item_attributes,
};
use crate::tree;

const MANIFEST_PATH: &str = "ci/debt-ratchets.toml";
const MANIFEST_VERSION: u32 = 1;
const SCAN_ROOTS: [&str; 2] = ["crates", "proving-ground"];
const MAX_SCAN_WORKERS: usize = 16;

const GROWN_KIND: &str = "debt-ratchet-grown";
const STALE_KIND: &str = "debt-ratchet-stale";
const INVALID_BASELINE_KEY_KIND: &str = "debt-ratchet-baseline-invalid-key";
const UNSORTED_BASELINE_KIND: &str = "debt-ratchet-baseline-unsorted";
const ZERO_BASELINE_KIND: &str = "debt-ratchet-baseline-zero";
const UNMAPPED_CRATE_KIND: &str = "debt-ratchet-unmapped-crate";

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

#[derive(Debug, Default, PartialEq, Eq)]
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
    let observed = scan_workspace(root, &mut findings)?;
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
                        INVALID_BASELINE_KEY_KIND,
                        format!("{MANIFEST_PATH}[{section}]"),
                        format!("crate key `{key}` must be non-empty and trimmed"),
                    ));
                }
                if let Some(prev) = prev_key
                    && prev >= key
                {
                    findings.push(Finding::new(
                        UNSORTED_BASELINE_KIND,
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
                    ZERO_BASELINE_KIND,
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

struct CandidateFile {
    crate_name: String,
    path: String,
}

struct ScannedFile {
    index: usize,
    blanket_disallowed_sites: Vec<String>,
    has_size_header: bool,
    cfg_test_item_sites: Vec<String>,
}

struct WorkerOutput {
    out_of_line_tests: OutOfLineTestMods,
    scanned: Vec<ScannedFile>,
}

fn scan_workspace(root: &Path, findings: &mut Vec<Finding>) -> Result<MetricCounts> {
    let candidates = collect_candidates(root, findings)?;
    let worker_count = scan_worker_count(candidates.len());
    scan_candidates(root, &candidates, worker_count)
}

fn collect_candidates(root: &Path, findings: &mut Vec<Finding>) -> Result<Vec<CandidateFile>> {
    let mut candidates = Vec::new();
    for scan_root in SCAN_ROOTS {
        if !root.join(scan_root).is_dir() {
            continue;
        }
        for path in tree::files(root, scan_root)? {
            if !is_production_rust(&path) {
                continue;
            }
            let crate_name = match resolve_crate_for_path(&path) {
                CrateResolution::Crate(name) => name.to_owned(),
                CrateResolution::ExcludedStarter => continue,
                CrateResolution::Unmapped => {
                    findings.push(Finding::new(
                        UNMAPPED_CRATE_KIND,
                        path,
                        "production Rust source under `src/` does not match any mapped workspace crate layout in `debt_ratchets::resolve_crate_for_path`; add the crate layout instead of silently dropping it",
                    ));
                    continue;
                }
            };
            candidates.push(CandidateFile { crate_name, path });
        }
    }
    Ok(candidates)
}

fn scan_worker_count(file_count: usize) -> usize {
    if file_count <= 1 {
        return file_count;
    }
    let available = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    available.clamp(1, MAX_SCAN_WORKERS).min(file_count)
}

fn scan_single_file(
    root: &Path,
    index: usize,
    candidate: &CandidateFile,
    out_of_line_tests: &mut OutOfLineTestMods,
) -> Result<Option<ScannedFile>> {
    let path = &candidate.path;
    let source =
        std::fs::read_to_string(root.join(path)).with_context(|| format!("reading {path}"))?;
    let file = syn::parse_file(&source).with_context(|| format!("parsing {path}"))?;
    out_of_line_tests.collect(path, &file);
    if has_cfg_test(&file.attrs) {
        return Ok(None);
    }
    let mut scanner = FileMetricsScanner {
        path,
        blanket_disallowed_sites: Vec::new(),
        has_size_header: false,
        cfg_test_item_sites: Vec::new(),
    };
    scanner.visit_file(&file);
    if scanner.blanket_disallowed_sites.is_empty()
        && !scanner.has_size_header
        && scanner.cfg_test_item_sites.is_empty()
    {
        return Ok(None);
    }
    Ok(Some(ScannedFile {
        index,
        blanket_disallowed_sites: scanner.blanket_disallowed_sites,
        has_size_header: scanner.has_size_header,
        cfg_test_item_sites: scanner.cfg_test_item_sites,
    }))
}

#[expect(
    clippy::disallowed_types,
    reason = "xtask is synchronous and not model-checked under loom; AtomicUsize coordinates work stealing across scan_workspace workers"
)]
fn scan_candidates(
    root: &Path,
    candidates: &[CandidateFile],
    worker_count: usize,
) -> Result<MetricCounts> {
    if candidates.is_empty() {
        return Ok(BTreeMap::new());
    }
    let worker_count = worker_count
        .clamp(1, MAX_SCAN_WORKERS)
        .min(candidates.len());
    if worker_count == 1 {
        let mut out_of_line_tests = OutOfLineTestMods::default();
        let mut scanned = Vec::new();
        for (index, candidate) in candidates.iter().enumerate() {
            if let Some(entry) = scan_single_file(root, index, candidate, &mut out_of_line_tests)? {
                scanned.push(entry);
            }
        }
        return Ok(merge_worker_outputs(
            candidates,
            vec![WorkerOutput {
                out_of_line_tests,
                scanned,
            }],
        ));
    }

    let next_index = std::sync::atomic::AtomicUsize::new(0);
    let earliest_error_index = std::sync::atomic::AtomicUsize::new(usize::MAX);
    let worker_results: Vec<std::result::Result<WorkerOutput, (usize, anyhow::Error)>> =
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..worker_count)
                .map(|_| {
                    let next_index = &next_index;
                    let earliest_error_index = &earliest_error_index;
                    scope.spawn(move || {
                        let mut out_of_line_tests = OutOfLineTestMods::default();
                        let mut scanned = Vec::new();
                        loop {
                            let index = next_index.fetch_add(1, AtomicOrdering::Relaxed);
                            if index >= earliest_error_index.load(AtomicOrdering::Relaxed) {
                                break;
                            }
                            let Some(candidate) = candidates.get(index) else {
                                break;
                            };
                            match scan_single_file(root, index, candidate, &mut out_of_line_tests) {
                                Ok(Some(entry)) => scanned.push(entry),
                                Ok(None) => {}
                                Err(err) => {
                                    earliest_error_index.fetch_min(index, AtomicOrdering::Relaxed);
                                    return Err((index, err));
                                }
                            }
                        }
                        Ok(WorkerOutput {
                            out_of_line_tests,
                            scanned,
                        })
                    })
                })
                .collect();

            handles
                .into_iter()
                .map(|handle| match handle.join() {
                    Ok(result) => result,
                    Err(payload) => std::panic::resume_unwind(payload),
                })
                .collect()
        });

    let mut outputs = Vec::with_capacity(worker_results.len());
    let mut earliest_error: Option<(usize, anyhow::Error)> = None;
    for result in worker_results {
        match result {
            Ok(output) => outputs.push(output),
            Err((index, err)) => {
                if earliest_error
                    .as_ref()
                    .is_none_or(|(best_idx, _)| index < *best_idx)
                {
                    earliest_error = Some((index, err));
                }
            }
        }
    }
    if let Some((_, err)) = earliest_error {
        return Err(err);
    }

    Ok(merge_worker_outputs(candidates, outputs))
}

fn merge_worker_outputs(candidates: &[CandidateFile], outputs: Vec<WorkerOutput>) -> MetricCounts {
    let mut out_of_line_sets = Vec::with_capacity(outputs.len());
    let mut scanned = Vec::new();
    for output in outputs {
        out_of_line_sets.push(output.out_of_line_tests);
        scanned.extend(output.scanned);
    }
    scanned.sort_unstable_by_key(|entry| entry.index);

    let mut observed: MetricCounts = BTreeMap::new();
    for entry in scanned {
        let candidate = &candidates[entry.index];
        if out_of_line_sets
            .iter()
            .any(|mods| mods.contains(&candidate.path))
        {
            continue;
        }
        record_sites(
            &mut observed,
            Metric::BlanketDisallowedExpects,
            &candidate.crate_name,
            entry.blanket_disallowed_sites,
        );
        if entry.has_size_header {
            record_sites(
                &mut observed,
                Metric::SizeHeaderFiles,
                &candidate.crate_name,
                vec![candidate.path.clone()],
            );
        }
        record_sites(
            &mut observed,
            Metric::NonModuleCfgTestItems,
            &candidate.crate_name,
            entry.cfg_test_item_sites,
        );
    }
    observed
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

enum CrateResolution<'a> {
    Crate(&'a str),
    ExcludedStarter,
    Unmapped,
}

/// Maps a workspace-relative production Rust path to its Cargo crate name.
/// Standalone starter templates under `/starters/` (outside any workspace
/// crate's own `src/`) are explicitly skipped; any other unmapped `src/` root
/// fails closed so nested workspace crates cannot be silently dropped.
fn resolve_crate_for_path(path: &str) -> CrateResolution<'_> {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["crates", "foxhound", "sinks", crate_name, "src", ..] => {
            CrateResolution::Crate(crate_name)
        }
        ["crates", "foxhound", crate_name, "src", ..] if *crate_name != "sinks" => {
            CrateResolution::Crate(crate_name)
        }
        ["crates", crate_name, "src", ..] if *crate_name != "foxhound" => {
            CrateResolution::Crate(crate_name)
        }
        ["proving-ground", "src", ..] => CrateResolution::Crate("goodfetch-proving-ground"),
        _ if path.contains("/starters/") => CrateResolution::ExcludedStarter,
        _ => CrateResolution::Unmapped,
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
        let always = CfgPredicate::always_true();
        for attr in attrs {
            let hits = count_disallowed_in_meta(&attr.meta, &always);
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
        let Some(line) = test_builds_only_line(attrs) else {
            return false;
        };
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

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if self.record_cfg_test_if_present(&field.attrs) {
            return;
        }
        visit::visit_field(self, field);
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        if self.record_cfg_test_if_present(&variant.attrs) {
            return;
        }
        visit::visit_variant(self, variant);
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

/// Matches `xtask/src/modules.rs`'s exact `Size:` header rule.
fn has_size_header(file: &syn::File) -> bool {
    file.attrs.iter().any(|attribute| {
        path_is_unraw_ident(attribute.path(), "doc")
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

fn count_disallowed_in_meta(meta: &syn::Meta, active_cond: &CfgPredicate) -> usize {
    let syn::Meta::List(list) = meta else {
        return 0;
    };
    if path_is_unraw_ident(&list.path, "expect") || path_is_unraw_ident(&list.path, "allow") {
        return list
            .parse_args_with(Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
            .map_or_else(
                |_| count_disallowed_lint_tokens(&list.tokens),
                |nested| {
                    nested
                        .iter()
                        .filter(|entry| is_clippy_disallowed_lint(entry))
                        .count()
                },
            );
    }
    if path_is_unraw_ident(&list.path, "cfg_attr") {
        return count_disallowed_in_cfg_attr(list, active_cond);
    }
    0
}

fn count_disallowed_in_cfg_attr(list: &syn::MetaList, active_cond: &CfgPredicate) -> usize {
    let Some((predicate_tokens, rest_tokens)) = split_first_top_level_comma(&list.tokens) else {
        return 0;
    };
    let next_cond = match syn::parse2::<CfgPredicate>(predicate_tokens) {
        Ok(predicate) => active_cond.and(predicate),
        Err(_) => active_cond.clone(),
    };
    if next_cond.is_inactive_in_prod() {
        return 0;
    }
    syn::parse::Parser::parse2(
        Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
        rest_tokens.clone(),
    )
    .map_or_else(
        |_| count_disallowed_lint_tokens(&rest_tokens),
        |nested| {
            nested
                .iter()
                .map(|entry| count_disallowed_in_meta(entry, &next_cond))
                .sum()
        },
    )
}

fn is_clippy_disallowed_lint(meta: &syn::Meta) -> bool {
    let syn::Meta::Path(path) = meta else {
        return false;
    };
    let mut segments = path.segments.iter();
    matches!(
        (segments.next(), segments.next(), segments.next()),
        (Some(first), Some(second), None)
            if first.ident.unraw() == "clippy"
                && second.ident.unraw().to_string().starts_with("disallowed_")
    )
}

fn count_disallowed_lint_tokens(tokens: &TokenStream) -> usize {
    tokens
        .clone()
        .into_iter()
        .map(|tree| match tree {
            TokenTree::Ident(ident) => {
                usize::from(ident.unraw().to_string().starts_with("disallowed_"))
            }
            TokenTree::Group(group) => count_disallowed_lint_tokens(&group.stream()),
            TokenTree::Punct(_) | TokenTree::Literal(_) => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{
        GROWN_KIND, INVALID_BASELINE_KEY_KIND, STALE_KIND, UNMAPPED_CRATE_KIND,
        UNSORTED_BASELINE_KIND, ZERO_BASELINE_KIND, check, collect_candidates, scan_candidates,
    };

    fn finding_keys(findings: &[crate::check::Finding]) -> Vec<(&'static str, &str)> {
        findings
            .iter()
            .map(|finding| (finding.kind, finding.subject.as_str()))
            .collect()
    }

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
        assert_eq!(
            finding_keys(&grew),
            vec![
                (GROWN_KIND, "example/blanket_disallowed_expects"),
                (GROWN_KIND, "example/size_header_files"),
                (GROWN_KIND, "example/non_module_cfg_test_items"),
            ]
        );
    }

    #[test]
    fn unlisted_crate_fails_for_every_metric() {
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
        assert_eq!(
            finding_keys(&findings),
            vec![
                (GROWN_KIND, "goodfetch-new/blanket_disallowed_expects"),
                (GROWN_KIND, "goodfetch-new/size_header_files"),
                (GROWN_KIND, "goodfetch-new/non_module_cfg_test_items"),
            ]
        );
    }

    #[test]
    fn stale_ceiling_fails_when_debt_drops_or_reaches_zero() {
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
        assert_eq!(
            finding_keys(&findings),
            vec![
                (STALE_KIND, "example/blanket_disallowed_expects"),
                (STALE_KIND, "retired/blanket_disallowed_expects"),
                (STALE_KIND, "example/size_header_files"),
            ]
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
        assert_eq!(
            finding_keys(&unsorted),
            vec![
                (
                    UNSORTED_BASELINE_KIND,
                    "ci/debt-ratchets.toml[size_header_files]"
                ),
                (STALE_KIND, "a-crate/size_header_files"),
                (STALE_KIND, "z-crate/size_header_files"),
            ]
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
        assert_eq!(
            finding_keys(&zero),
            vec![(ZERO_BASELINE_KIND, "example/blanket_disallowed_expects")]
        );

        let bad_key_dir = tempfile::tempdir().expect("tempdir");
        write_file(
            bad_key_dir.path(),
            "ci/debt-ratchets.toml",
            r#"
version = 1

[size_header_files]
" padded " = 1
"#,
        );
        let bad_key = check(bad_key_dir.path()).expect("parse padded key");
        assert_eq!(
            finding_keys(&bad_key),
            vec![
                (
                    INVALID_BASELINE_KEY_KIND,
                    "ci/debt-ratchets.toml[size_header_files]"
                ),
                (STALE_KIND, " padded /size_header_files"),
            ]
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

    #[test]
    fn raw_ident_blanket_waivers_and_cfg_attr_fallbacks_are_counted_accurately() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "ci/debt-ratchets.toml",
            r"
version = 1

[blanket_disallowed_expects]
counted = 8
",
        );
        write_file(
            dir.path(),
            "crates/counted/src/lib.rs",
            r#"
#![expect(clippy::r#disallowed_methods, reason = "M1d raw lint")]
#![r#expect(r#clippy::r#disallowed_types, reason = "M1e all raw")]
#![r#allow(r#clippy::r#disallowed_macros)]
#![r#cfg_attr(true, r#expect(clippy::r#disallowed_methods, reason = "raw cfg_attr"))]
#![cfg_attr(true, @@@ clippy::disallowed_methods clippy::r#disallowed_types)]
#![expect(clippy::disallowed_methods, clippy::r#disallowed_types, @@@, reason = "malformed")]
pub fn ok() {}
"#,
        );
        // Unlisted crate (ceiling 0): every test-only / inactive waiver here must score 0.
        write_file(
            dir.path(),
            "crates/ignored/src/lib.rs",
            r#"
#![cfg_attr(all(true, test), expect(clippy::disallowed_methods, reason = "M1f test-only"))]
#![cfg_attr(any(), expect(clippy::disallowed_methods, reason = "always false"))]
#![cfg_attr(not(true), expect(clippy::disallowed_methods, reason = "always false"))]
#![cfg_attr(not(not(test)), expect(clippy::disallowed_methods, reason = "double-not test"))]
#![cfg_attr(true, cfg_attr(all(true, test), expect(clippy::disallowed_methods, reason = "nested test")))]
#![cfg_attr(unix, cfg_attr(not(unix), expect(clippy::disallowed_methods, reason = "contradiction")))]
#![cfg_attr(all(true, test), @@@ clippy::disallowed_methods)]
#![cfg_attr(false, @@@ clippy::disallowed_methods)]
pub fn ok() {}
"#,
        );

        let findings = check(dir.path()).expect("run raw-ident and fallback check");
        assert!(
            findings.is_empty(),
            "expected counted=8 and ignored=0, got: {:?}",
            finding_keys(&findings)
        );
    }

    #[test]
    fn non_module_cfg_test_catches_bool_negation_cfg_attr_fields_and_variants() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "ci/debt-ratchets.toml",
            r"
version = 1

[non_module_cfg_test_items]
counted = 11
",
        );
        write_file(
            dir.path(),
            "crates/counted/src/lib.rs",
            r"
#[cfg(all(test, true))]
fn m3d_all_true() {}

#[cfg(not(not(test)))]
fn m3e_double_not() {}

#[cfg_attr(true, cfg(test))]
fn m3f_cfg_attr_true() {}

#[cfg_attr(not(test), cfg(false))]
fn m3g_cfg_attr_not_test_false() {}

#[cfg_attr(not(test), cfg(any()))]
fn m3g_cfg_attr_not_test_any_empty() {}

#[cfg_attr(all(), cfg(test))]
fn m3h_cfg_attr_all_empty() {}

#[cfg_attr(not(false), cfg_attr(true, cfg(test)))]
fn nested_cfg_attr_test() {}

pub struct WithTestField {
    pub live: usize,
    #[cfg(test)]
    pub test_only_field: usize,
}

pub struct TupleWithTestField(#[cfg_attr(true, cfg(test))] usize);

pub enum WithTestVariant {
    #[cfg(test)]
    TestOnly {
        #[cfg(test)]
        not_double_counted: usize,
    },
    Live(#[cfg(test)] u8),
}
",
        );
        // Unlisted crate (ceiling 0): test modules, dead items, and non-test-only cfg_attr must score 0.
        write_file(
            dir.path(),
            "crates/ignored/src/lib.rs",
            r"
#[cfg(all(test, true))]
mod bool_test_mod {
    fn ignored() {}
}

#[cfg_attr(true, cfg(test))]
mod wrapped_test_mod {
    struct Ignored {
        #[cfg(test)]
        ignored_field: usize,
    }
}

#[cfg(false)]
fn dead_false() {}

#[cfg(any())]
fn dead_any() {}

#[cfg(not(true))]
fn dead_not_true() {}

#[cfg_attr(unix, cfg(test))]
fn compiled_in_prod_on_windows() {}
",
        );

        let findings = check(dir.path()).expect("run non-module bypass check");
        assert!(
            findings.is_empty(),
            "expected counted=11 and ignored=0, got: {:?}",
            finding_keys(&findings)
        );
    }

    #[test]
    fn unmapped_src_root_fails_closed_while_starters_and_in_crate_starters_module_resolve() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "ci/debt-ratchets.toml",
            r"
version = 1

[size_header_files]
goodfetch-example = 1
",
        );
        // Real crate with a `src/starters/` module MUST still be mapped.
        write_file(
            dir.path(),
            "crates/goodfetch-example/src/starters/mod.rs",
            "//! Size: in-crate starters module.\npub fn ok() {}\n",
        );
        // External starter template outside crate `src/` MUST be skipped.
        write_file(
            dir.path(),
            "crates/goodfetch-collie/starters/browser/rust/src/main.rs",
            "//! Size: starter template.\nfn main() {}\n",
        );
        // Unmapped nested workspace crate under `crates/` MUST fail closed.
        write_file(
            dir.path(),
            "crates/foxhound/drivers/goodfetch-new/src/lib.rs",
            "pub fn ok() {}\n",
        );

        let findings = check(dir.path()).expect("run unmapped root check");
        assert_eq!(
            finding_keys(&findings),
            vec![(
                UNMAPPED_CRATE_KIND,
                "crates/foxhound/drivers/goodfetch-new/src/lib.rs"
            )]
        );
    }

    #[test]
    fn parallel_scan_matches_serial_order_out_of_line_exclusions_and_earliest_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "ci/debt-ratchets.toml",
            r"
version = 1

[blanket_disallowed_expects]
alpha = 3
beta = 3
gamma = 2
goodfetch-proving-ground = 3

[size_header_files]
alpha = 2
beta = 1
gamma = 1
goodfetch-proving-ground = 2

[non_module_cfg_test_items]
alpha = 2
beta = 1
gamma = 1
goodfetch-proving-ground = 2
",
        );
        write_file(
            dir.path(),
            "crates/alpha/src/lib.rs",
            "#[cfg(test)]\nmod out_of_line_only;\npub fn root() {}\n",
        );
        write_file(
            dir.path(),
            "crates/alpha/src/out_of_line_only.rs",
            "//! Size: excluded out-of-line test mod.\n#![expect(clippy::disallowed_methods, reason = \"tests\")]\n#[cfg(test)]\nfn excluded() {}\n",
        );
        write_file(
            dir.path(),
            "crates/alpha/src/out_of_line_only/sub.rs",
            "//! Size: excluded nested out-of-line test mod.\n#![expect(clippy::disallowed_types, reason = \"tests\")]\n#[cfg(test)]\nconst EXCLUDED: usize = 1;\n",
        );
        write_file(
            dir.path(),
            "crates/alpha/src/inner_cfg_test.rs",
            "#![cfg(test)]\n//! Size: excluded file-level cfg(test).\n#![expect(clippy::disallowed_methods, reason = \"tests\")]\n",
        );

        for idx in 0..16 {
            let crate_dir = match idx % 4 {
                0 => "crates/alpha/src",
                1 => "crates/beta/src",
                2 => "crates/foxhound/gamma/src",
                _ => "proving-ground/src",
            };
            let body = if idx % 3 == 0 {
                format!(
                    "//! Module {idx}.\n//!\n//! Size: deterministic test fixture.\n#![expect(clippy::disallowed_methods, reason = \"fixture\")]\n\n#[cfg(test)]\nfn helper_{idx}() {{}}\n"
                )
            } else if idx % 3 == 1 {
                format!(
                    "#![expect(clippy::disallowed_types, reason = \"fixture\")]\npub fn live_{idx}() {{}}\n"
                )
            } else {
                format!("pub fn clean_{idx}() {{}}\n")
            };
            write_file(dir.path(), &format!("{crate_dir}/m_{idx:02}.rs"), &body);
        }

        let public_findings = check(dir.path()).expect("run full debt-ratchets check");
        assert!(
            public_findings.is_empty(),
            "expected exact fixture match, got: {:?}",
            finding_keys(&public_findings)
        );

        let mut findings = Vec::new();
        let candidates = collect_candidates(dir.path(), &mut findings).expect("collect candidates");
        assert!(findings.is_empty());

        let serial = scan_candidates(dir.path(), &candidates, 1).expect("serial scan");
        let parallel_4 = scan_candidates(dir.path(), &candidates, 4).expect("4-worker scan");
        let parallel_16 = scan_candidates(dir.path(), &candidates, 16).expect("16-worker scan");

        assert_eq!(parallel_4, serial);
        assert_eq!(parallel_16, serial);
        assert_eq!(
            parallel_16[&super::Metric::BlanketDisallowedExpects]["alpha"].sites,
            vec![
                "crates/alpha/src/m_00.rs:4",
                "crates/alpha/src/m_04.rs:1",
                "crates/alpha/src/m_12.rs:4",
            ]
        );

        // Parse errors must fail deterministically on the earliest sorted candidate path.
        write_file(dir.path(), "crates/alpha/src/a_broken.rs", "fn (\n");
        write_file(dir.path(), "crates/beta/src/z_broken.rs", "struct {\n");
        let err_candidates =
            collect_candidates(dir.path(), &mut findings).expect("collect error candidates");
        let serial_err = scan_candidates(dir.path(), &err_candidates, 1)
            .expect_err("serial scan must fail on syntax error");
        let parallel_err = scan_candidates(dir.path(), &err_candidates, 8)
            .expect_err("parallel scan must fail on syntax error");
        assert_eq!(format!("{parallel_err:#}"), format!("{serial_err:#}"));
        assert!(
            format!("{parallel_err:#}").contains("crates/alpha/src/a_broken.rs"),
            "expected earliest broken path, got: {parallel_err:#}"
        );
    }
}
