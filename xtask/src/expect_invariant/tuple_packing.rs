//! Positional tuple-packing AST check (`OD-03`): production functions and
//! methods must not pack positional parameters into tuples to stay under
//! `clippy::too_many_arguments` (`STYLE.md`).
//!
//! Scans non-test production Rust source files under `crates/`,
//! `goodfetch-bench/`, `proving-ground/`, and `xtask/` (reusing
//! `crate::rust_source`'s production-path filter, `#[cfg(test)]` skip rules,
//! and out-of-line test module collector) and flags any free function, inherent
//! method, or trait method definition (skipping trait `impl` blocks and
//! `extern` ABI signatures) whose parameter list contains:
//! - a `>= 3`-element tuple parameter (direct or behind `&`/`&mut`/parens),
//! - a nested tuple parameter (a tuple parameter containing another non-empty
//!   tuple), or
//! - `<= 7` declared parameters (counting `self` receivers to match
//!   `clippy::too_many_arguments`) whose flattened tuple arity exceeds `7`.
//!
//! Pre-existing offenders on the live tree are tracked in the shrink-only
//! [`BASELINE_OFFENDERS`] ratchet: any unlisted file, any count increase, or
//! any stale entry whose actual count dropped below the baseline fails the
//! check.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use syn::visit::{self, Visit};

use crate::check::Finding;
use crate::rust_source::{
    OutOfLineTestMods, expr_attributes, has_cfg_test, impl_item_attributes, is_production_rust,
    item_attributes, trait_item_attributes,
};
use crate::tree;

const CHECK_KIND: &str = "tuple-packing";
const STALE_RATCHET_KIND: &str = "tuple-packing-stale-ratchet";

const SCAN_ROOTS: [&str; 4] = ["crates", "goodfetch-bench", "proving-ground", "xtask"];
const MAX_FLAT_PARAMS: usize = 7;
const MIN_WIDE_TUPLE_ARITY: usize = 3;

/// Shrink-only baseline ratchet of pre-existing production files whose
/// functions or methods still pack positional tuple parameters (`OD-03`).
///
/// - Any unlisted file with tuple-packing findings fails immediately.
/// - Any listed file whose finding count increases (`actual > expected`) fails
///   immediately.
/// - Any listed file whose finding count decreases (`actual < expected`,
///   including `0` or deleted files) emits `tuple-packing-stale-ratchet` so the
///   entry must be lowered or removed in the same change.
const BASELINE_OFFENDERS: [(&str, usize); 79] = [
    ("crates/foxhound/goodfetch-crawl/src/attempt_outcome.rs", 2),
    ("crates/foxhound/goodfetch-crawl/src/crawl_run.rs", 1),
    (
        "crates/foxhound/goodfetch-crawl/src/delivery/attempt/race.rs",
        2,
    ),
    ("crates/foxhound/goodfetch-crawl/src/labels.rs", 1),
    ("crates/foxhound/goodfetch-crawl/src/progress.rs", 1),
    (
        "crates/foxhound/goodfetch-crawl/src/run_state/admission.rs",
        4,
    ),
    ("crates/foxhound/goodfetch-crawl/src/run_state/stored.rs", 1),
    ("crates/foxhound/goodfetch-crawl/src/work_items.rs", 1),
    (
        "crates/foxhound/goodfetch-crawl/src/work_items/admission.rs",
        3,
    ),
    ("crates/foxhound/goodfetch-fetch-tier/src/chain.rs", 2),
    ("crates/foxhound/goodfetch-fetch-tier/src/choice.rs", 1),
    ("crates/foxhound/goodfetch-fetch-tier/src/redundant.rs", 1),
    ("crates/foxhound/goodfetch-fetch-tier/src/tiers.rs", 1),
    (
        "crates/foxhound/goodfetch-fetch-tier/src/tiers/decoding.rs",
        2,
    ),
    (
        "crates/foxhound/goodfetch-fetch-tier/src/tiers/served.rs",
        1,
    ),
    ("crates/foxhound/goodfetch-frontier/src/admit.rs", 1),
    ("crates/foxhound/goodfetch-frontier/src/identity.rs", 4),
    ("crates/foxhound/goodfetch-frontier/src/invariants.rs", 2),
    ("crates/foxhound/goodfetch-frontier/src/rules.rs", 2),
    ("crates/foxhound/goodfetch-frontier/src/syndication.rs", 1),
    ("crates/goodfetch-cdp/src/connection/event.rs", 1),
    ("crates/goodfetch-collie/src/executable.rs", 1),
    ("crates/goodfetch-confinement/src/windows/broker.rs", 1),
    ("crates/goodfetch-engine/src/daemon.rs", 1),
    ("crates/goodfetch-engine/src/engine_context.rs", 1),
    ("crates/goodfetch-engine/src/group/peering/handoff.rs", 1),
    ("crates/goodfetch-engine/src/plugin_add.rs", 1),
    ("crates/goodfetch-engine/src/plugin_gate/proxy.rs", 1),
    ("crates/goodfetch-engine/src/plugin_host/instance.rs", 3),
    ("crates/goodfetch-engine/src/plugin_host/settings.rs", 1),
    ("crates/goodfetch-engine/src/plugin_kinds.rs", 1),
    ("crates/goodfetch-engine/src/plugin_kinds/run_plugins.rs", 2),
    ("crates/goodfetch-engine/src/plugin_update.rs", 1),
    ("crates/goodfetch-engine/src/response_cache.rs", 2),
    ("crates/goodfetch-extractor/src/main_content.rs", 1),
    ("crates/goodfetch-page/src/access_mode.rs", 1),
    ("crates/goodfetch-page/src/browser_fetch.rs", 2),
    ("crates/goodfetch-page/src/cdp/borrowed.rs", 4),
    ("crates/goodfetch-page/src/cdp/driver.rs", 1),
    ("crates/goodfetch-page/src/cdp/input.rs", 3),
    ("crates/goodfetch-page/src/cdp/launch.rs", 6),
    ("crates/goodfetch-page/src/fingerprint_method.rs", 2),
    ("crates/goodfetch-page/src/guard.rs", 8),
    ("crates/goodfetch-page/src/guard/check.rs", 1),
    ("crates/goodfetch-page/src/guard/human.rs", 1),
    ("crates/goodfetch-page/src/hiding.rs", 1),
    ("crates/goodfetch-page/src/input.rs", 1),
    ("crates/goodfetch-page/src/interception.rs", 5),
    (
        "crates/goodfetch-page/src/interception/pipeline/cached.rs",
        1,
    ),
    ("crates/goodfetch-page/src/page_children.rs", 1),
    ("crates/goodfetch-page/src/page_value.rs", 1),
    ("crates/goodfetch-page/src/pages.rs", 5),
    ("crates/goodfetch-page/src/pages/aria_snapshot.rs", 1),
    ("crates/goodfetch-page/src/pages/blocking_off.rs", 1),
    ("crates/goodfetch-page/src/pages/challenge_ladder.rs", 4),
    ("crates/goodfetch-page/src/pages/clean_up.rs", 1),
    ("crates/goodfetch-page/src/pages/pause.rs", 1),
    ("crates/goodfetch-page/src/placeholders.rs", 1),
    ("crates/goodfetch-page/src/pool.rs", 3),
    ("crates/goodfetch-page/src/pool/rules.rs", 1),
    ("crates/goodfetch-page/src/recovery.rs", 1),
    ("crates/goodfetch-page/src/sessions.rs", 8),
    ("crates/goodfetch-page/src/sessions/session_pages.rs", 2),
    ("proving-ground/src/forward_proxy.rs", 1),
    ("proving-ground/src/main.rs", 1),
    ("proving-ground/src/raw_site.rs", 1),
    ("xtask/src/gate.rs", 5),
    ("xtask/src/gate/dag_exec/doctest_l2.rs", 1),
    ("xtask/src/gate/dag_exec/nextest_l2.rs", 2),
    ("xtask/src/gate/dag_exec/non_rust.rs", 1),
    ("xtask/src/gate/dag_exec/non_rust_l2.rs", 2),
    ("xtask/src/gate/dag_exec/non_rust_retry.rs", 5),
    ("xtask/src/gate/dag_exec/rust_chunks.rs", 1),
    ("xtask/src/gate/dag_exec/suite.rs", 2),
    ("xtask/src/gate/plan.rs", 2),
    ("xtask/src/gate/record.rs", 3),
    ("xtask/src/gate/subblock_exec.rs", 1),
    ("xtask/src/perf/measure.rs", 1),
    ("xtask/src/repeat.rs", 1),
];

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    check_with_ratchet(root, &BASELINE_OFFENDERS)
}

fn check_with_ratchet(root: &Path, ratchet: &[(&str, usize)]) -> Result<Vec<Finding>> {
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
            let has_fn = source.contains("fn");
            if !has_fn && !source.contains("mod") {
                continue;
            }
            let file = syn::parse_file(&source).with_context(|| format!("parsing {path}"))?;
            out_of_line_tests.collect(&path, &file);
            if has_fn {
                parsed.push((path, file));
            }
        }
    }

    let mut seen_ratchet_paths = BTreeSet::new();
    for (path, file) in &parsed {
        if out_of_line_tests.contains(path) {
            continue;
        }
        let mut file_findings = Vec::new();
        let mut visitor = Checker {
            path,
            findings: &mut file_findings,
        };
        visitor.visit_file(file);

        if ratchet
            .iter()
            .any(|(entry_path, _)| *entry_path == path.as_str())
        {
            seen_ratchet_paths.insert(path.as_str());
        }
        apply_ratchet(path, file_findings, ratchet, &mut findings);
    }

    for &(entry_path, expected) in ratchet {
        if !seen_ratchet_paths.contains(entry_path) {
            findings.push(stale_ratchet_finding(entry_path, expected, 0));
        }
    }

    Ok(findings)
}

fn apply_ratchet(
    path: &str,
    file_findings: Vec<Finding>,
    ratchet: &[(&str, usize)],
    out: &mut Vec<Finding>,
) {
    let Some((_, expected)) = ratchet.iter().find(|(entry_path, _)| *entry_path == path) else {
        out.extend(file_findings);
        return;
    };
    let actual = file_findings.len();
    match actual.cmp(expected) {
        Ordering::Equal => {}
        Ordering::Greater => out.extend(file_findings),
        Ordering::Less => out.push(stale_ratchet_finding(path, *expected, actual)),
    }
}

fn stale_ratchet_finding(path: &str, expected: usize, actual: usize) -> Finding {
    Finding::new(
        STALE_RATCHET_KIND,
        path,
        format!(
            "stale OD-03 tuple-packing ratchet expects {expected} hit(s) in `{path}` but found {actual}: lower or remove the entry in `tuple_packing::BASELINE_OFFENDERS`"
        ),
    )
}

struct Checker<'a> {
    path: &'a str,
    findings: &'a mut Vec<Finding>,
}

impl<'ast> Visit<'ast> for Checker<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if has_cfg_test(&file.attrs) {
            return;
        }
        visit::visit_file(self, file);
    }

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

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if has_cfg_test(&local.attrs) {
            return;
        }
        visit::visit_local(self, local);
    }

    fn visit_stmt_macro(&mut self, mac: &'ast syn::StmtMacro) {
        if has_cfg_test(&mac.attrs) {
            return;
        }
        visit::visit_stmt_macro(self, mac);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if has_cfg_test(&arm.attrs) {
            return;
        }
        visit::visit_arm(self, arm);
    }

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        if has_cfg_test(expr_attributes(expr)) {
            return;
        }
        visit::visit_expr(self, expr);
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if item.trait_.is_some() {
            return;
        }
        visit::visit_item_impl(self, item);
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.check_signature(&item.sig);
        visit::visit_item_fn(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.check_signature(&item.sig);
        visit::visit_impl_item_fn(self, item);
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.check_signature(&item.sig);
        visit::visit_trait_item_fn(self, item);
    }
}

#[derive(Default)]
struct ParamTupleAnalysis {
    declared_params: usize,
    flattened_params: usize,
    max_wide_tuple: usize,
    has_nested_tuple: bool,
}

impl ParamTupleAnalysis {
    fn reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.max_wide_tuple >= MIN_WIDE_TUPLE_ARITY {
            reasons.push(format!("{}-element tuple parameter", self.max_wide_tuple));
        }
        if self.has_nested_tuple {
            reasons.push("nested tuple parameter".to_owned());
        }
        if self.declared_params <= MAX_FLAT_PARAMS && self.flattened_params > MAX_FLAT_PARAMS {
            reasons.push(format!(
                "{} declared params flatten to {} (> {})",
                self.declared_params, self.flattened_params, MAX_FLAT_PARAMS
            ));
        }
        reasons
    }
}

impl Checker<'_> {
    fn check_signature(&mut self, sig: &syn::Signature) {
        if sig.abi.is_some() {
            return;
        }
        let analysis = analyze_signature(sig);
        let reasons = analysis.reasons();
        if reasons.is_empty() {
            return;
        }
        let line = sig.ident.span().start().line;
        self.findings.push(Finding::new(
            CHECK_KIND,
            format!("{}:{line}", self.path),
            format!(
                "production function `{}` packs positional tuple parameters ({}); use a named struct or flat parameters instead (OD-03)",
                sig.ident,
                reasons.join("; ")
            ),
        ));
    }
}

fn analyze_signature(sig: &syn::Signature) -> ParamTupleAnalysis {
    let mut analysis = ParamTupleAnalysis::default();
    for input in &sig.inputs {
        match input {
            syn::FnArg::Receiver(_) => {
                analysis.declared_params += 1;
                analysis.flattened_params += 1;
            }
            syn::FnArg::Typed(pat_type) => {
                analysis.declared_params += 1;
                analysis.flattened_params += flattened_arity(&pat_type.ty);
                if let syn::Type::Tuple(tuple) = peel_wrappers(&pat_type.ty) {
                    if tuple.elems.len() >= MIN_WIDE_TUPLE_ARITY {
                        analysis.max_wide_tuple = analysis.max_wide_tuple.max(tuple.elems.len());
                    }
                    if tuple_contains_nested_tuple(tuple) {
                        analysis.has_nested_tuple = true;
                    }
                }
            }
        }
    }
    analysis
}

fn peel_wrappers(mut ty: &syn::Type) -> &syn::Type {
    loop {
        match ty {
            syn::Type::Group(group) => ty = &group.elem,
            syn::Type::Paren(paren) => ty = &paren.elem,
            syn::Type::Reference(reference) => ty = &reference.elem,
            _ => return ty,
        }
    }
}

fn tuple_contains_nested_tuple(tuple: &syn::TypeTuple) -> bool {
    tuple.elems.iter().any(|elem| match peel_wrappers(elem) {
        syn::Type::Tuple(inner) => !inner.elems.is_empty(),
        _ => false,
    })
}

fn flattened_arity(ty: &syn::Type) -> usize {
    match peel_wrappers(ty) {
        syn::Type::Tuple(tuple) if !tuple.elems.is_empty() => {
            tuple.elems.iter().map(flattened_arity).sum()
        }
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{BASELINE_OFFENDERS, CHECK_KIND, STALE_RATCHET_KIND, check_with_ratchet};

    fn write_file(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent dirs");
        fs::write(path, body).expect("write fixture");
    }

    #[test]
    fn three_tuple_param_and_ref_three_tuple_param_are_flagged() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            r"
pub fn direct(packed: (u32, u32, u32)) -> u32 {
    packed.0 + packed.1 + packed.2
}

pub struct S;
impl S {
    pub fn borrowed(&self, packed: &(&str, usize, bool)) -> usize {
        let _ = packed;
        0
    }
}

pub trait T {
    fn trait_method(&self, packed: (u8, u16, u32));
}
",
        );

        let findings = check_with_ratchet(dir.path(), &[]).expect("run check");
        let subjects: Vec<&str> = findings.iter().map(|f| f.subject.as_str()).collect();
        assert_eq!(
            subjects,
            vec![
                "crates/example/src/lib.rs:2",
                "crates/example/src/lib.rs:8",
                "crates/example/src/lib.rs:15",
            ]
        );
        assert!(findings.iter().all(|f| f.kind == CHECK_KIND));
    }

    #[test]
    fn nested_two_tuple_param_is_flagged() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            r"
pub fn nested(packed: ((u32, u32), bool)) -> u32 {
    packed.0.0
}

pub fn nested_ref(packed: (u32, &(u32, bool))) -> u32 {
    packed.0
}
",
        );

        let findings = check_with_ratchet(dir.path(), &[]).expect("run check");
        let subjects: Vec<&str> = findings.iter().map(|f| f.subject.as_str()).collect();
        assert_eq!(
            subjects,
            vec!["crates/example/src/lib.rs:2", "crates/example/src/lib.rs:6",]
        );
        assert!(findings.iter().all(|f| f.kind == CHECK_KIND));
    }

    #[test]
    fn five_to_nine_flattened_tuple_params_are_flagged() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            r"
pub fn flattened_five_to_nine(
    a: (u32, u32),
    b: (u32, u32),
    c: (u32, u32),
    d: (u32, u32),
    e: u32,
) -> u32 {
    a.0 + b.0 + c.0 + d.0 + e
}

pub struct Runner;
impl Runner {
    pub fn method_five_to_nine(
        &self,
        a: (u32, u32),
        b: &(u32, u32),
        c: (u32, u32),
        d: (u32, u32),
        e: u32,
    ) -> u32 {
        a.0 + b.0 + c.0 + d.0 + e
    }
}
",
        );

        let findings = check_with_ratchet(dir.path(), &[]).expect("run check");
        let subjects: Vec<&str> = findings.iter().map(|f| f.subject.as_str()).collect();
        assert_eq!(
            subjects,
            vec![
                "crates/example/src/lib.rs:2",
                "crates/example/src/lib.rs:14",
            ]
        );
        assert!(findings.iter().all(|f| f.kind == CHECK_KIND));
    }

    #[test]
    fn trait_impls_and_extern_abi_fns_are_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            r#"
pub struct S;

impl From<(u32, u32, u32)> for S {
    fn from(_value: (u32, u32, u32)) -> Self {
        Self
    }
}

pub trait LocalTrait {
    fn trait_def(&self, packed: (u8, u16, u32));
}

impl LocalTrait for S {
    fn trait_def(&self, _packed: (u8, u16, u32)) {}
}

impl S {
    pub fn inherent_flagged(&self, packed: (u8, u16, u32)) -> u8 {
        packed.0
    }

    pub extern "C" fn extern_method(_packed: (u8, u16, u32)) {}
}

pub extern "C" fn extern_free(_packed: (u8, u16, u32)) {}
"#,
        );

        let findings = check_with_ratchet(dir.path(), &[]).expect("run check");
        let subjects: Vec<&str> = findings.iter().map(|f| f.subject.as_str()).collect();
        assert_eq!(
            subjects,
            vec![
                "crates/example/src/lib.rs:11",
                "crates/example/src/lib.rs:19",
            ]
        );
        assert!(findings.iter().all(|f| f.kind == CHECK_KIND));
    }

    #[test]
    fn self_receiver_counts_toward_declared_and_flattened_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            r"
pub struct S;
impl S {
    pub fn seven_to_eight(
        &self,
        a: (u32, u32),
        b: u32,
        c: u32,
        d: u32,
        e: u32,
        f: u32,
    ) -> u32 {
        a.0 + b + c + d + e + f
    }

    pub fn six_to_eight(
        &mut self,
        a: (u32, u32),
        b: (u32, u32),
        c: u32,
        d: u32,
        e: u32,
    ) -> u32 {
        a.0 + b.0 + c + d + e
    }

    pub fn six_to_seven_passes(
        &self,
        a: (u32, u32),
        b: u32,
        c: u32,
        d: u32,
        e: u32,
    ) -> u32 {
        a.0 + b + c + d + e
    }

    pub fn eight_declared_already_caught_by_clippy(
        &self,
        a: (u32, u32),
        b: u32,
        c: u32,
        d: u32,
        e: u32,
        f: u32,
        g: u32,
    ) -> u32 {
        a.0 + b + c + d + e + f + g
    }
}
",
        );

        let findings = check_with_ratchet(dir.path(), &[]).expect("run check");
        let subjects: Vec<&str> = findings.iter().map(|f| f.subject.as_str()).collect();
        assert_eq!(
            subjects,
            vec![
                "crates/example/src/lib.rs:4",
                "crates/example/src/lib.rs:16",
            ]
        );
        assert!(
            findings[0]
                .message
                .contains("7 declared params flatten to 8 (> 7)")
        );
        assert!(
            findings[1]
                .message
                .contains("6 declared params flatten to 8 (> 7)")
        );
    }

    #[test]
    fn cfg_test_items_and_out_of_line_test_modules_are_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            r"
#[cfg(test)]
mod out_of_line;

#[cfg(test)]
fn test_helper(packed: (u32, u32, u32)) -> u32 {
    packed.0
}

pub struct S;
impl S {
    #[cfg(test)]
    fn test_method(&self, packed: ((u32, u32), u32)) -> u32 {
        packed.0.0
    }
}

#[cfg(all(test, unix))]
mod inline_tests {
    fn helper(
        a: (u32, u32),
        b: (u32, u32),
        c: (u32, u32),
        d: (u32, u32),
    ) -> u32 {
        a.0 + b.0 + c.0 + d.0
    }
}
",
        );
        write_file(
            dir.path(),
            "crates/example/src/out_of_line.rs",
            "pub fn helper(packed: (u32, u32, u32)) -> u32 { packed.0 }\n",
        );

        let findings = check_with_ratchet(dir.path(), &[]).expect("run check");
        assert!(
            findings.is_empty(),
            "expected cfg(test) items to be skipped, got {} findings",
            findings.len()
        );
    }

    #[test]
    fn clean_named_structs_and_simple_two_tuples_within_limit_pass() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/lib.rs",
            r"
pub struct LaunchArgs<'a> {
    pub host: &'a str,
    pub port: u16,
    pub tls: bool,
}

pub fn with_struct(args: LaunchArgs<'_>) -> (String, u16) {
    (args.host.to_owned(), args.port)
}

pub fn with_two_tuple_and_return(
    coords: (u32, u32),
    bounds: &(u32, u32),
    label: &str,
    headers: &[(&str, &str)],
    opt_pair: Option<(u32, u32)>,
) -> (u32, u32, u32) {
    let _ = (label, headers, opt_pair);
    (coords.0, bounds.0, 0)
}

pub fn unit_and_seven_scalars(
    a: u32,
    b: u32,
    c: u32,
    d: u32,
    e: u32,
    f: u32,
    g: (),
) -> u32 {
    let _ = g;
    a + b + c + d + e + f
}
",
        );

        let findings = check_with_ratchet(dir.path(), &[]).expect("run check");
        assert!(
            findings.is_empty(),
            "expected clean signatures to pass, got {} findings",
            findings.len()
        );
    }

    #[test]
    fn ratchet_allows_exact_baseline_and_fails_on_increase_unlisted_or_stale() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_file(
            dir.path(),
            "crates/example/src/ratcheted.rs",
            "pub fn legacy(packed: (u32, u32, u32)) -> u32 { packed.0 }\n",
        );

        let exact = check_with_ratchet(dir.path(), &[("crates/example/src/ratcheted.rs", 1)])
            .expect("run exact check");
        assert!(
            exact.is_empty(),
            "expected exact ratchet pass, got {} findings",
            exact.len()
        );

        let stale_lower = check_with_ratchet(dir.path(), &[("crates/example/src/ratcheted.rs", 2)])
            .expect("run stale check");
        assert_eq!(stale_lower.len(), 1);
        assert_eq!(stale_lower[0].kind, STALE_RATCHET_KIND);
        assert_eq!(stale_lower[0].subject, "crates/example/src/ratcheted.rs");

        let stale_missing = check_with_ratchet(
            dir.path(),
            &[
                ("crates/example/src/ratcheted.rs", 1),
                ("crates/example/src/removed.rs", 1),
            ],
        )
        .expect("run missing-file stale check");
        assert_eq!(stale_missing.len(), 1);
        assert_eq!(stale_missing[0].kind, STALE_RATCHET_KIND);
        assert_eq!(stale_missing[0].subject, "crates/example/src/removed.rs");

        write_file(
            dir.path(),
            "crates/example/src/ratcheted.rs",
            "pub fn legacy(packed: (u32, u32, u32)) -> u32 { packed.0 }\npub fn added(p: (u8, u8, u8)) -> u8 { p.0 }\n",
        );
        let grew = check_with_ratchet(dir.path(), &[("crates/example/src/ratcheted.rs", 1)])
            .expect("run growth check");
        assert_eq!(grew.len(), 2);
        assert!(grew.iter().all(|f| f.kind == CHECK_KIND));

        write_file(
            dir.path(),
            "crates/example/src/unlisted.rs",
            "pub fn sneak(p: ((u8, u8), u8)) -> u8 { p.0.0 }\n",
        );
        let unlisted = check_with_ratchet(dir.path(), &[("crates/example/src/ratcheted.rs", 2)])
            .expect("run unlisted check");
        assert_eq!(unlisted.len(), 1);
        assert_eq!(unlisted[0].kind, CHECK_KIND);
        assert_eq!(unlisted[0].subject, "crates/example/src/unlisted.rs:1");
    }

    #[test]
    fn baseline_ratchet_is_sorted_unique_and_nonzero() {
        assert!(
            BASELINE_OFFENDERS
                .windows(2)
                .all(|pair| pair[0].0 < pair[1].0),
            "BASELINE_OFFENDERS must be strictly sorted with unique paths"
        );
        assert!(
            BASELINE_OFFENDERS.iter().all(|(_, count)| *count > 0),
            "BASELINE_OFFENDERS entries must have non-zero expected counts"
        );
    }
}
