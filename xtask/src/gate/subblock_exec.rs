//! Level 1 sub-block runtime orchestration for `xtask gate run` (`#4374`,
//! MR3, ADR 0135): partitions sub-blocks into `reused` vs `missing`,
//! materializes verified artifacts & side-fragments into `step_evidence_dirs`,
//! splits batched JUnit XMLs by crate/package, enforces `SubblockCachePolicy`
//! and ADR 0064 `FAIL -> PASS` promotion blocks, and records passing sub-blocks
//! into the signed `<records>/subblocks.tsv` store.
//!
//! Size: single cohesive concern — runtime L1 sub-block cache session,
//! partitioning/materialization, JUnit splitting/staging, and timestamp
//! clamping argument emission for `dag_exec`.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and process bans target async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use quick_xml::events::{BytesEnd, BytesStart, Event};
use quick_xml::{Reader, Writer};

use super::evidence::{self, RustInputs};
use super::inventory;
use super::journal::{
    self, AttemptOutcomeSource, AttemptSideFragments, FilterBatch, FilterBuildContext, Journal,
    JournalKey, JournalLoad, JournalRunner, JournalStore, MergeEvidenceInput, MergeJunitReport,
    RecordAttemptInput, RecordAttemptReport, RecordedTestOutcome, ResumeFilterPlan, TestOutcome,
    VitestLocation,
};
use super::plan::Layer;
use super::runs::{self, Key};
use super::steps::{Form, Step};
use super::subblock_cache::{
    LookupOutcome, MaterializeTarget, MaterializedSubblock, RecordInput, RustdocStatus,
    SideFragments, SubblockCachePolicy, SubblockRunMode, SubblockStore,
    filter_insta_refs_for_crate,
};
use super::subblock_key::{
    ContentKey, GitTreeIndex, PrecomputedKeyData, StressTier, SubblockId, SubblockKeyContext,
    SubblockKind, SubblockSpec, SubblockSuite, compute_subblock_key_detailed, crate_split_binaries,
};
use crate::affected::{self, WorkspaceMembers, strip_runner_prefix};
use crate::git;
use crate::junit::{
    self, Ending,
    manifest::{EvidenceManifest, MANIFEST_FILE, MANIFEST_SCHEMA_VERSION, RunnerEvidence},
};
use crate::quarantine;
use crate::repeat::Limits;
use crate::runners::{
    Runner,
    listing::{self, ListingCache, ListingOptions, Location},
};

/// Runtime env vars excluded from host fingerprinting (`GOODFETCH_GATE_RUNTIME_*`)
/// that hand Level 2 per-test resume filters to shell wrappers and `test.just`.
pub(super) const ENV_RESUME_FILTER_FILE: &str = "GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE";
pub(super) const ENV_VITEST_ARGS_FILE: &str = "GOODFETCH_GATE_RUNTIME_VITEST_ARGS_FILE";
pub(super) const ENV_VITEST_OMIT_QUARANTINE: &str = "GOODFETCH_GATE_RUNTIME_VITEST_OMIT_QUARANTINE";
pub(super) const ENV_PLAYWRIGHT_ARGS_FILE: &str = "GOODFETCH_GATE_RUNTIME_PLAYWRIGHT_ARGS_FILE";
pub(super) const ENV_PYTEST_ARGS_FILE: &str = "GOODFETCH_GATE_RUNTIME_PYTEST_ARGS_FILE";
pub(super) const ENV_RUSTDOC_ARGS_FILE: &str = "GOODFETCH_GATE_RUNTIME_RUSTDOC_ARGS_FILE";

/// Parameters for opening a [`SubblockSession`] at the start of a gate run.
pub(super) struct SessionParams<'a> {
    pub(super) root: &'a Path,
    pub(super) cargo: &'a OsString,
    pub(super) records: &'a Path,
    pub(super) head: &'a str,
    pub(super) host_tag: Option<&'a str>,
    pub(super) layer: Layer,
    pub(super) policy: SubblockCachePolicy,
    pub(super) explicit_order_seed: Option<&'a str>,
    pub(super) vitest_t2_tags_filter: Option<&'a str>,
    pub(super) pytest_t2_attached: bool,
    pub(super) mcp_conformance_t2: bool,
    pub(super) docs_samples_expected_products: Option<&'a str>,
    pub(super) ci: bool,
    pub(super) variables_bytes: usize,
}

/// Optional side-fragment destinations for [`SubblockSession::lookup_and_materialize`].
#[derive(Default)]
pub(super) struct SideDestinations<'a> {
    pub(super) insta_refs_dest: Option<&'a Path>,
    pub(super) test_records_dest: Option<&'a Path>,
    pub(super) docs_samples_counts_dest: Option<&'a Path>,
    pub(super) docs_samples_run_id: Option<&'a str>,
}

/// Accumulated Level 1 reused sub-block timestamps for a step, formatted into
/// `xtask gate record` `--reused-subblock-at` / `--member-reused-at` arguments
/// so chained reuse can never outlive `MAX_AGE` (Blueprint §1.3).
#[derive(Clone, Debug, Default)]
pub(super) struct ReusedTimestamps {
    pub(super) step_ats: Vec<u64>,
    pub(super) member_ats: BTreeMap<String, Vec<u64>>,
}

impl ReusedTimestamps {
    pub(super) fn record_step(&mut self, at: u64) {
        self.step_ats.push(at);
    }

    pub(super) fn record_member(&mut self, member: impl Into<String>, at: u64) {
        self.member_ats.entry(member.into()).or_default().push(at);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.step_ats.is_empty() && self.member_ats.is_empty()
    }

    /// Renders `--reused-subblock-at` / `--member-reused-at` CLI arguments for
    /// `xtask gate record`, collapsing duplicate entries per member to their min.
    pub(super) fn to_record_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(&min_step) = self.step_ats.iter().min() {
            args.push("--reused-subblock-at".to_owned());
            args.push(min_step.to_string());
        }
        for (member, ats) in &self.member_ats {
            if let Some(&min_at) = ats.iter().min() {
                args.push("--member-reused-at".to_owned());
                args.push(format!("{member}={min_at}"));
            }
        }
        args
    }
}

/// Verified Level 1 sub-block & Level 2 per-test journal runtime session shared
/// across gate steps.
pub(super) struct SubblockSession {
    root: PathBuf,
    cargo: OsString,
    records: PathBuf,
    head: String,
    tree: String,
    host: String,
    layer: Layer,
    policy: SubblockCachePolicy,
    key: Key,
    store: SubblockStore,
    journal_store: JournalStore,
    listing_cache: Option<ListingCache>,
    workspace: WorkspaceMembers,
    tree_index: GitTreeIndex,
    tests_read_elsewhere: BTreeSet<String>,
    rust_inputs: Option<RustInputs>,
    precomputed: PrecomputedKeyData,
    order_seed: String,
    vitest_t2_tags_filter: Option<String>,
    pytest_t2_attached: bool,
    mcp_conformance_t2: bool,
    docs_samples_expected_products: Option<String>,
    ci: bool,
    variables_bytes: usize,
}

/// Live expected executable test listing for a single runner, grouped by owning
/// workspace member (or `None` for unowned tests), with Vitest source locations.
pub(super) struct RunnerListing {
    pub(super) by_member: BTreeMap<Option<String>, BTreeSet<String>>,
    pub(super) vitest_locations: BTreeMap<String, VitestLocation>,
    pub(super) quarantined: BTreeSet<String>,
}

/// Maximum count of new (non-`ci/known-failures.toml`) failing tests in a
/// `t2-suite` sub-block eligible for a single (`1×`) automatic targeted retry
/// (owner decision of 2026-12-03, ADR 0064 amendment).
pub(super) const ISOLATED_RETRY_MAX_NEW_FAILURES: usize = 2;

/// Payload for a partial Level 2 resume plan (boxed to keep [`L2Plan`] compact).
pub(super) struct L2ResumePlan {
    pub(super) spec: SubblockSpec,
    pub(super) jkey: JournalKey,
    pub(super) content_key: ContentKey,
    pub(super) passed_count: usize,
    pub(super) remaining_count: usize,
    pub(super) filter_plan: ResumeFilterPlan,
}

/// Planned `1×` targeted retry for `1..=2` isolated `new-failure` tests in a
/// `t2-suite` sub-block, reusing the exact Level 2 per-test filter handoff.
pub(super) struct IsolatedRetryPlan {
    pub(super) spec: SubblockSpec,
    pub(super) jkey: JournalKey,
    pub(super) content_key: ContentKey,
    pub(super) new_failures: Vec<String>,
    pub(super) filter_plan: ResumeFilterPlan,
}

/// Clean or known-failure-only sibling crate preserved when a `t2-suite`
/// nextest chunk splits for an isolated `1×` retry.
pub(super) struct SiblingCrateEvidence {
    pub(super) krate: String,
    pub(super) xml: String,
    pub(super) had_failure: bool,
}

/// Complete retry plan for a failed `t2-suite` nextest chunk with `1..=2`
/// isolated new failures.
pub(super) struct NextestChunkRetryPlan {
    pub(super) retries: Vec<(String, IsolatedRetryPlan)>,
    pub(super) siblings: Vec<SiblingCrateEvidence>,
}

/// Clean or known-failure-only sibling package preserved when a `t2-suite`
/// non-Rust invocation splits for an isolated `1×` retry.
pub(super) struct SiblingPackageEvidence {
    pub(super) package: Option<String>,
    pub(super) xml: String,
    pub(super) had_failure: bool,
}

/// Complete retry plan for a failed `t2-suite` non-Rust (`vitest`, `playwright`,
/// `pytest`) invocation with `1..=2` isolated new failures.
pub(super) struct NonRustRetryPlan {
    pub(super) retries: Vec<(Option<String>, IsolatedRetryPlan)>,
    pub(super) siblings: Vec<SiblingPackageEvidence>,
}

/// Filters `failed_tests` against `ci/known-failures.toml` and decides whether
/// a `t2-suite` sub-block is eligible for at most one (`1×`) isolated targeted
/// retry: returns `Some(new_failures)` iff `!already_retried` and
/// `1 <= new_failures.len() <= ISOLATED_RETRY_MAX_NEW_FAILURES`.
pub(super) fn select_isolated_new_failures(
    runner: JournalRunner,
    failed_tests: &[String],
    known_failures: &[crate::known_failures::Entry],
    already_retried: bool,
) -> Option<Vec<String>> {
    if already_retried {
        return None;
    }
    let runner_name = runner.as_str();
    let known: BTreeSet<&str> = known_failures
        .iter()
        .filter(|entry| entry.runner == runner_name)
        .map(|entry| entry.id.as_str())
        .collect();
    let new_failures: Vec<String> = failed_tests
        .iter()
        .filter(|id| !id.trim().is_empty() && !known.contains(id.as_str()))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if new_failures.is_empty() || new_failures.len() > ISOLATED_RETRY_MAX_NEW_FAILURES {
        return None;
    }
    Some(new_failures)
}

/// Planned Level 2 per-test resume action for one sub-block.
pub(super) enum L2Plan {
    RunFresh,
    Complete {
        jkey: JournalKey,
        content_key: ContentKey,
        l1_promotion_allowed: bool,
        earliest_at: u64,
    },
    Resume(Box<L2ResumePlan>),
}

impl SubblockSession {
    /// Opens an L1+L2 sub-block runtime session when `--no-resume` /
    /// `GOODFETCH_GATE_FULL=1` are not active and a signed planned gate run
    /// record exists.
    ///
    /// Returns `Ok(None)` when resume is bypassed (`--full`, `--no-resume`) or
    /// when running inside a synthetic stand-in fixture without a real signed
    /// gate plan record or Cargo workspace. Under `Layer::Release` or
    /// `--observe-t2`, L1 cross-commit caching stays strictly disabled via
    /// `self.policy.bypass_reason()` while same-commit Level 2 resume remains
    /// available. Fails closed with `Err` if an existing signed record or
    /// `subblocks.tsv` ledger is tampered.
    pub(super) fn try_open(params: &SessionParams<'_>) -> Result<Option<Self>> {
        if matches!(
            params.policy.run_mode,
            SubblockRunMode::ForcedFull | SubblockRunMode::NoResume
        ) {
            return Ok(None);
        }
        if params.head.is_empty() || params.head == "none" || params.records.as_os_str().is_empty()
        {
            return Ok(None);
        }
        if !params.root.join("Cargo.toml").is_file() {
            return Ok(None);
        }
        let Ok(key_path) = Key::default_path() else {
            return Ok(None);
        };
        if !key_path.is_file() {
            return Ok(None);
        }
        let key = Key::load(&key_path)?;
        let Ok(record_id) = runs::resolve_key(params.records, params.head, params.host_tag) else {
            return Ok(None);
        };
        let record_file = runs::file_for(params.records, &record_id);
        if !record_file.is_file() {
            return Ok(None);
        }
        // Fail closed if the run's signed ledger or existing subblocks.tsv is tampered.
        let gate_run = runs::read_keyed(params.records, &record_id, &key)?;
        let store = SubblockStore::new(params.records.to_path_buf());
        if store.ledger_path().is_file() {
            let _ = store.read_ledger(&key)?;
        }

        let Ok(tree) = git::line(params.root, &["rev-parse", "--verify", "HEAD^{tree}"]) else {
            return Ok(None);
        };
        let tree = tree.trim().to_owned();
        if tree.is_empty() {
            return Ok(None);
        }
        let Ok(workspace) = WorkspaceMembers::read(params.cargo, params.root) else {
            return Ok(None);
        };
        let tree_index = GitTreeIndex::from_git(params.root, &tree)?;
        let tests_read_elsewhere =
            SubblockKeyContext::discover_tests_read_elsewhere(params.root, &workspace, &tree_index)
                .unwrap_or_default();
        let target_dir = resolve_target_dir(params.root);
        let rust_inputs =
            evidence::rust_inputs(params.root, params.cargo, &target_dir, &workspace).ok();
        let precomputed =
            PrecomputedKeyData::build(params.root, &workspace, &tree_index, rust_inputs.as_ref())?;
        let order_seed = resolve_order_seed(params.explicit_order_seed, &tree);
        let journal_store = JournalStore::new(params.records.to_path_buf());
        let listing_cache = listing::probe_cache(params.root);

        Ok(Some(Self {
            root: params.root.to_path_buf(),
            cargo: params.cargo.clone(),
            records: params.records.to_path_buf(),
            head: params.head.to_owned(),
            tree,
            host: gate_run.host,
            layer: params.layer,
            policy: params.policy,
            key,
            store,
            journal_store,
            listing_cache,
            workspace,
            tree_index,
            tests_read_elsewhere,
            rust_inputs,
            precomputed,
            order_seed,
            vitest_t2_tags_filter: params.vitest_t2_tags_filter.map(str::to_owned),
            pytest_t2_attached: params.pytest_t2_attached,
            mcp_conformance_t2: params.mcp_conformance_t2,
            docs_samples_expected_products: params
                .docs_samples_expected_products
                .map(str::to_owned),
            ci: params.ci,
            variables_bytes: params.variables_bytes,
        }))
    }

    fn cargo_profile(&self) -> &'static str {
        if self.ci { "ci-test" } else { "test" }
    }

    /// Reloads Cargo dep-info (`RustInputs`) and precomputed lookup tables
    /// after fresh Rust builds complete so newly recorded sub-blocks compute
    /// unpinned cross-commit `content_key`s.
    pub(super) fn refresh_rust_inputs(&mut self) {
        let target_dir = resolve_target_dir(&self.root);
        let refreshed =
            evidence::rust_inputs(&self.root, &self.cargo, &target_dir, &self.workspace).ok();
        if let Ok(pre) = PrecomputedKeyData::build(
            &self.root,
            &self.workspace,
            &self.tree_index,
            refreshed.as_ref(),
        ) {
            self.rust_inputs = refreshed;
            self.precomputed = pre;
        }
    }

    pub(super) fn parse_smoke_selection(
        &self,
        selection_text: &str,
    ) -> BTreeMap<Runner, (Vec<String>, BTreeSet<String>)> {
        parse_smoke_selection_by_runner(selection_text, &self.workspace)
    }

    pub(super) fn parse_stress_selection(
        &self,
        selection_text: &str,
    ) -> BTreeMap<(Runner, String), Vec<(u32, String)>> {
        parse_stress_selection_by_group(selection_text, &self.workspace)
    }

    pub(super) fn current_unix_secs() -> u64 {
        u64::try_from(jiff::Timestamp::now().as_second()).unwrap_or(0)
    }

    fn key_context(&self) -> SubblockKeyContext<'_> {
        SubblockKeyContext {
            root: &self.root,
            workspace: &self.workspace,
            head: &self.head,
            tree: &self.tree,
            tree_index: &self.tree_index,
            host_fingerprint: &self.host,
            rust_inputs: self.rust_inputs.as_ref(),
            tests_read_elsewhere: &self.tests_read_elsewhere,
            order_seed: Some(self.order_seed.as_str()),
            skipped_txt_digest: None,
            docs_samples_manifest_digest: None,
            docs_site_build_digest: None,
            precomputed: Some(&self.precomputed),
        }
    }

    /// Builds a canonical [`SubblockSpec`] for a step and logical sub-block kind.
    pub(super) fn spec_for(
        &self,
        step: &str,
        kind: SubblockKind,
        suite: SubblockSuite,
        nextest_profile: Option<&str>,
    ) -> SubblockSpec {
        let docs_samples_expected_products = matches!(kind, SubblockKind::Rustdoc { .. })
            .then(|| self.docs_samples_expected_products.clone())
            .flatten();
        let is_website_playwright = matches!(
            &kind,
            SubblockKind::Playwright { package: Some(pkg) }
                if strip_runner_prefix(pkg) == "website"
        );
        SubblockSpec {
            step: step.to_owned(),
            kind,
            suite,
            layer: self.layer,
            nextest_profile: nextest_profile.map(str::to_owned),
            cargo_profile: Some(self.cargo_profile().to_owned()),
            vitest_t2_tags_filter: (Step::is_t2_suite_name(step) || suite == SubblockSuite::T2)
                .then(|| self.vitest_t2_tags_filter.clone())
                .flatten(),
            pytest_t2_attached: !(Step::is_t2_suite_name(step) || suite == SubblockSuite::T2)
                || self.pytest_t2_attached,
            mcp_conformance_t2: !(Step::is_t2_suite_name(step) || suite == SubblockSuite::T2)
                || self.mcp_conformance_t2,
            docs_samples_expected_products,
            docs_axe_separate: is_website_playwright.then(|| "1".to_owned()),
            docs_links_separate: is_website_playwright.then(|| "1".to_owned()),
            docs_site_prebuilt: None,
        }
    }

    /// Looks up `spec` in `SubblockStore` and, on a verified hit, materializes
    /// its evidence and optional side-fragments into `dest_ev_dir`.
    pub(super) fn lookup_and_materialize(
        &self,
        spec: &SubblockSpec,
        dest_ev_dir: &Path,
        sides: &SideDestinations<'_>,
        now: u64,
    ) -> Result<Option<MaterializedSubblock>> {
        if self.policy.bypass_reason().is_some() {
            return Ok(None);
        }
        let computed = compute_subblock_key_detailed(&self.key_context(), spec)?;
        match self.store.lookup(
            &self.key,
            &spec.step,
            &computed.subblock_id,
            &computed.content_key,
            &self.host,
            now,
            self.policy,
        )? {
            LookupOutcome::Hit(entry) => {
                let target = MaterializeTarget {
                    evidence_dir: dest_ev_dir,
                    insta_refs_dest: sides.insta_refs_dest,
                    test_records_dest: sides.test_records_dest,
                    docs_samples_counts_dest: sides.docs_samples_counts_dest,
                    docs_samples_run_id: sides.docs_samples_run_id,
                };
                if let Ok(materialized) = self.store.materialize(&entry, &self.host, now, &target) {
                    Ok(Some(materialized))
                } else {
                    let _ = std::fs::remove_dir_all(dest_ev_dir);
                    Ok(None)
                }
            }
            LookupOutcome::Miss(_) => Ok(None),
        }
    }

    /// Returns whether `<records>/resume-audit.tsv` records any `FAIL -> PASS`
    /// transition for `(head, step, subblock_id, content_key)` (ADR 0064),
    /// which forbids promoting that sub-block to the cross-commit L1 cache.
    fn blocked_by_fail_to_pass(
        &self,
        step: &str,
        subblock_id: &SubblockId,
        content_key: &ContentKey,
    ) -> Result<bool> {
        let audit_entries = journal::read_resume_audit(&self.records, &self.key)?;
        Ok(audit_entries_block_subblock(
            &audit_entries,
            &self.head,
            step,
            subblock_id,
            content_key,
        ))
    }

    /// Records a verified passing sub-block into `SubblockStore` unless policy
    /// or an ADR 0064 `FAIL -> PASS` audit entry blocks promotion.
    pub(super) fn record_passing_subblock(
        &self,
        spec: &SubblockSpec,
        evidence_dir: Option<&Path>,
        side_fragments: &SideFragments,
        now: u64,
    ) -> Result<bool> {
        if self.policy.bypass_reason().is_some() {
            return Ok(false);
        }
        let computed = compute_subblock_key_detailed(&self.key_context(), spec)?;
        if self.blocked_by_fail_to_pass(&spec.step, &computed.subblock_id, &computed.content_key)? {
            return Ok(false);
        }
        self.store.record(
            &self.key,
            &RecordInput {
                step: &spec.step,
                subblock_id: &computed.subblock_id,
                content_key: &computed.content_key,
                host: &self.host,
                origin: &self.head,
                tree: &self.tree,
                at: now,
                by: self.layer,
                policy: self.policy,
                evidence_dir,
                side_fragments,
            },
        )?;
        Ok(true)
    }

    /// Returns canonical per-binary suffixes when `krate` has multiple
    /// integration test binaries and `step`/`suite` runs integration tests
    /// (i.e. outside `quick`), or `None` for crate-level sub-blocks.
    pub(super) fn split_binaries_for_crate(
        &self,
        step: &str,
        suite: SubblockSuite,
        krate: &str,
    ) -> Option<Vec<String>> {
        if step == "quick" || suite == SubblockSuite::Quick {
            return None;
        }
        crate_split_binaries(&self.workspace, krate)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "staging and recording one passing nextest sub-block takes step coordinates, target identity, XML/side inputs, and clock"
    )]
    fn record_one_passing_nextest_target(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        krate: &str,
        binary: Option<String>,
        xml: &str,
        refs_text: Option<&str>,
        records_by_crate: &BTreeMap<String, Vec<PathBuf>>,
        now: u64,
    ) -> Result<bool> {
        let stage = tempfile::tempdir().context("creating nextest sub-block stage dir")?;
        let ev_stage = stage.path().join("evidence");
        let invocation_label = match &binary {
            Some(bin) => format!("nextest-{krate}-{}", bin.replace(['/', ':'], "_")),
            None => format!("nextest-{krate}"),
        };
        stage_single_runner_evidence(&ev_stage, step, &invocation_label, "nextest", xml)?;
        let mut sides = SideFragments::default();
        if let Some(refs_raw) = refs_text
            && let Some(crate_dir) = self.workspace.folder(krate)
        {
            let filtered = filter_insta_refs_for_crate(refs_raw, &crate_dir);
            let refs_stage = stage.path().join("insta-refs.txt");
            std::fs::write(&refs_stage, filtered)?;
            sides.insta_refs = Some(refs_stage);
        }
        if let Some(files) = records_by_crate.get(krate)
            && !files.is_empty()
        {
            let rec_stage = stage.path().join("test-records");
            std::fs::create_dir_all(&rec_stage)?;
            for src in files {
                if let Some(name) = src.file_name() {
                    std::fs::copy(src, rec_stage.join(name))?;
                }
            }
            sides.test_records_dir = Some(rec_stage);
        }
        let spec = self.spec_for(
            step,
            SubblockKind::Nextest {
                krate: krate.to_owned(),
                binary,
            },
            suite,
            Some(nextest_profile),
        );
        self.record_passing_subblock(&spec, Some(&ev_stage), &sides, now)
    }

    /// Splits a chunk's `nextest.xml` by crate (or by exact nextest `binary_id`
    /// for multi-integration-binary crates outside `quick`) and records every
    /// cleanly passing sub-block (along with filtered `insta-refs.txt` and
    /// per-crate `test-records/` for `pre-merge`) into `SubblockStore`.
    #[expect(
        clippy::too_many_arguments,
        reason = "splitting and recording a nextest chunk takes step coordinates, crate/binary scope, evidence/side paths, and clock"
    )]
    pub(super) fn record_passing_nextest_chunk(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        chunk_crates: &[String],
        only_binaries: &BTreeMap<String, BTreeSet<String>>,
        chunk_ev_dir: &Path,
        chunk_refs_file: Option<&Path>,
        test_records_dir: Option<&Path>,
        now: u64,
    ) -> Result<usize> {
        if self.policy.bypass_reason().is_some() || chunk_crates.is_empty() {
            return Ok(0);
        }
        let manifest = crate::junit::manifest::read_manifest(chunk_ev_dir)?;
        if !manifest.non_test_failures.is_empty() {
            return Ok(0);
        }
        let crate_splits: Vec<(&String, Option<Vec<String>>)> = chunk_crates
            .iter()
            .map(|krate| (krate, self.split_binaries_for_crate(step, suite, krate)))
            .collect();
        let needs_crate_split = crate_splits.iter().any(|(_, bins)| bins.is_none());
        let needs_binary_split = crate_splits.iter().any(|(_, bins)| bins.is_some());

        let nextest_paths =
            crate::junit::manifest::resolved_nextest_junit_paths(chunk_ev_dir, &manifest)?;
        let mut any_input_suite_failure = false;
        for xml_path in &nextest_paths {
            let text = std::fs::read_to_string(xml_path)
                .with_context(|| format!("reading {}", xml_path.display()))?;
            if junit::has_suite_level_failure(&text)? {
                any_input_suite_failure = true;
            }
        }
        let split_xmls =
            split_nextest_xmls_unique(&nextest_paths, needs_crate_split, needs_binary_split)?;
        let refs_text = chunk_refs_file.and_then(|p| std::fs::read_to_string(p).ok());
        let records_by_crate = test_records_dir
            .filter(|dir| dir.is_dir())
            .map(partition_test_records_by_crate)
            .unwrap_or_default();

        let mut recorded = 0_usize;
        for (krate, maybe_binaries) in crate_splits {
            let targets: Vec<Option<String>> = match maybe_binaries {
                Some(all_bins) => all_bins
                    .into_iter()
                    .filter(|bin| {
                        only_binaries
                            .get(krate)
                            .is_none_or(|subset| subset.contains(bin))
                    })
                    .map(Some)
                    .collect(),
                None => vec![None],
            };
            for binary in targets {
                if split_xmls.is_duplicate(krate, binary.as_deref()) {
                    continue;
                }
                let found_xml = split_xmls.get(krate, binary.as_deref());
                let xml = if let Some(xml) = found_xml {
                    if junit::test_case_outcomes("nextest", xml)?
                        .iter()
                        .any(|c| c.ending == Ending::Failed)
                        || junit::has_suite_level_failure(xml)?
                    {
                        continue;
                    }
                    xml.clone()
                } else if manifest.exit_status == 0 && !any_input_suite_failure {
                    empty_junit_xml()
                } else {
                    continue;
                };
                if self.record_one_passing_nextest_target(
                    step,
                    suite,
                    nextest_profile,
                    krate,
                    binary,
                    &xml,
                    refs_text.as_deref(),
                    &records_by_crate,
                    now,
                )? {
                    recorded += 1;
                }
            }
        }
        Ok(recorded)
    }

    /// Records passing `rustdoc:<crate>` sub-blocks (including re-stampable
    /// `rustdoc-{collie,foxhound}.json` docs-samples count side-fragments).
    pub(super) fn record_passing_rustdoc_crates(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        crates: &[String],
        docs_counts_dir: &Path,
        now: u64,
    ) -> Result<usize> {
        if self.policy.bypass_reason().is_some() || crates.is_empty() {
            return Ok(0);
        }
        let mut recorded = 0_usize;
        for krate in crates {
            let stage = tempfile::tempdir().context("creating rustdoc sub-block stage dir")?;
            let mut sides = SideFragments::default();
            let mut docs_count = None;
            let count_file = if krate == crate::products::COLLIE.package {
                Some("rustdoc-collie.json")
            } else if krate == crate::products::FOXHOUND.package {
                Some("rustdoc-foxhound.json")
            } else {
                None
            };
            if let Some(file_name) = count_file {
                let src = docs_counts_dir.join(file_name);
                if src.is_file() {
                    let counts_stage = stage.path().join("docs-samples-counts");
                    std::fs::create_dir_all(&counts_stage)?;
                    std::fs::copy(&src, counts_stage.join(file_name))?;
                    docs_count = read_docs_samples_count(&src);
                    sides.docs_samples_counts_dir = Some(counts_stage);
                }
            }
            sides.rustdoc_status = Some(RustdocStatus {
                krate: krate.clone(),
                exit_status: 0,
                docs_samples_count: docs_count,
            });
            let spec = self.spec_for(
                step,
                SubblockKind::Rustdoc {
                    krate: krate.clone(),
                },
                suite,
                Some(nextest_profile),
            );
            if self.record_passing_subblock(&spec, None, &sides, now)? {
                recorded += 1;
            }
        }
        Ok(recorded)
    }

    /// Records passing non-Rust (`vitest`, `playwright`, `pytest`) evidence
    /// either directly for a single package or split per workspace package +
    /// `::unowned` when multiple packages ran together.
    #[expect(
        clippy::too_many_arguments,
        reason = "recording non-Rust sub-blocks takes step coordinates, runner, planned packages, evidence/docs paths, and clock"
    )]
    pub(super) fn record_passing_non_rust(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        runner: Runner,
        packages: Option<&[String]>,
        docs_site_prebuilt: Option<bool>,
        ev_dir: &Path,
        docs_counts_dir: &Path,
        now: u64,
    ) -> Result<usize> {
        if self.policy.bypass_reason().is_some() {
            return Ok(0);
        }
        let manifest = crate::junit::manifest::read_manifest(ev_dir)?;
        if manifest.exit_status != 0 || !manifest.non_test_failures.is_empty() {
            return Ok(0);
        }
        let runner_name = runner.name();
        let Some(runner_ev) = manifest.runners.iter().find(|r| r.runner == runner_name) else {
            return Ok(0);
        };
        if runner_ev.exit_status != 0 || runner_ev.junit_paths.len() != 1 {
            return Ok(0);
        }

        // Reject any suite-level failure/error before branching on single- vs
        // multi-package runs so a failing `<testsuite tests="0" failures="1"/>`
        // with exit 0 can never promote empty-XML siblings into L1.
        let xml_path = ev_dir.join(&runner_ev.junit_paths[0]);
        let xml_text = std::fs::read_to_string(&xml_path)
            .with_context(|| format!("reading {}", xml_path.display()))?;
        if junit::has_suite_level_failure(&xml_text)? {
            return Ok(0);
        }
        // Single explicit concrete package: cache `ev_dir` directly under that
        // package only after verifying the XML contains zero failed test cases.
        // Skip the shortcut for unowned sentinels because running unowned
        // executes the full runner and must split cleanly below.
        if let Some(pkg_name) = single_concrete_non_rust_package(packages) {
            let cases = junit::test_case_outcomes(runner_name, &xml_text)?;
            if cases.iter().any(|c| c.ending == Ending::Failed) {
                return Ok(0);
            }
            let pkg_opt = Some(pkg_name);
            let stage = tempfile::tempdir().context("creating non-rust sub-block stage dir")?;
            let mut sides = SideFragments::default();
            if let Some(counts_stage) = stage_non_rust_docs_counts(
                stage.path(),
                runner,
                pkg_opt.as_deref(),
                docs_counts_dir,
            )? {
                sides.docs_samples_counts_dir = Some(counts_stage);
            }
            let kind = non_rust_kind(runner, pkg_opt);
            let spec = self
                .spec_for(step, kind, suite, Some(nextest_profile))
                .with_docs_site_prebuilt(docs_site_prebuilt);
            let ok = self.record_passing_subblock(&spec, Some(ev_dir), &sides, now)?;
            return Ok(usize::from(ok));
        }

        // Multiple packages or ShuffledAll: split `<runner>.xml` by owning package.
        let split = split_non_rust_junit_by_package(runner, &xml_text, &self.workspace)?;
        let mut target_pkgs: BTreeSet<Option<String>> = split.keys().cloned().collect();
        if let Some(explicit) = packages {
            for pkg in explicit {
                if is_unowned_sentinel(pkg) {
                    target_pkgs.insert(None);
                } else {
                    target_pkgs.insert(Some(strip_runner_prefix(pkg).to_owned()));
                }
            }
        } else {
            for pkg in self.ecosystem_packages(runner) {
                target_pkgs.insert(Some(pkg));
            }
            target_pkgs.insert(None);
        }

        let mut recorded = 0_usize;
        for pkg_opt in target_pkgs {
            let xml = split.get(&pkg_opt).cloned().unwrap_or_else(empty_junit_xml);
            let cases = junit::test_case_outcomes(runner_name, &xml)?;
            if cases.iter().any(|c| c.ending == Ending::Failed)
                || junit::has_suite_level_failure(&xml)?
            {
                continue;
            }
            let stage = tempfile::tempdir().context("creating split non-rust stage dir")?;
            let ev_stage = stage.path().join("evidence");
            let label = pkg_opt.as_deref().unwrap_or("unowned").replace('/', "_");
            stage_single_runner_evidence(
                &ev_stage,
                step,
                &format!("{runner_name}-{label}"),
                runner_name,
                &xml,
            )?;
            let mut sides = SideFragments::default();
            if let Some(counts_stage) = stage_non_rust_docs_counts(
                stage.path(),
                runner,
                pkg_opt.as_deref(),
                docs_counts_dir,
            )? {
                sides.docs_samples_counts_dir = Some(counts_stage);
            }
            let kind = non_rust_kind(runner, pkg_opt);
            let spec = self
                .spec_for(step, kind, suite, Some(nextest_profile))
                .with_docs_site_prebuilt(docs_site_prebuilt);
            if self.record_passing_subblock(&spec, Some(&ev_stage), &sides, now)? {
                recorded += 1;
            }
        }
        Ok(recorded)
    }

    /// Records passing `smoke:<runner>` sub-blocks from a `smoke-journeys`
    /// evidence directory.
    pub(super) fn record_passing_smoke(
        &self,
        suite: SubblockSuite,
        ev_dir: &Path,
        selection_by_runner: &BTreeMap<Runner, (Vec<String>, BTreeSet<String>)>,
        now: u64,
    ) -> Result<usize> {
        if self.policy.bypass_reason().is_some() {
            return Ok(0);
        }
        let manifest = crate::junit::manifest::read_manifest(ev_dir)?;
        if !manifest.non_test_failures.is_empty() {
            return Ok(0);
        }
        let mut recorded = 0_usize;
        for runner_ev in &manifest.runners {
            if runner_ev.exit_status != 0 || runner_ev.junit_paths.len() != 1 {
                continue;
            }
            let Some(runner) = Runner::from_name(&runner_ev.runner) else {
                continue;
            };
            let Some((selection_lines, owning_members)) = selection_by_runner.get(&runner) else {
                continue;
            };
            let xml_path = ev_dir.join(&runner_ev.junit_paths[0]);
            let xml_text = std::fs::read_to_string(&xml_path)
                .with_context(|| format!("reading {}", xml_path.display()))?;
            let cases = junit::test_case_outcomes(runner.name(), &xml_text)?;
            if cases.iter().any(|c| c.ending == Ending::Failed)
                || junit::has_suite_level_failure(&xml_text)?
            {
                continue;
            }
            let stage = tempfile::tempdir().context("creating smoke sub-block stage dir")?;
            let ev_stage = stage.path().join("evidence");
            stage_single_runner_evidence(
                &ev_stage,
                "smoke-journeys",
                &format!("smoke-{}", runner.name()),
                runner.name(),
                &xml_text,
            )?;
            let spec = self.spec_for(
                "smoke-journeys",
                SubblockKind::Smoke {
                    runner,
                    selection_lines: selection_lines.clone(),
                    owning_members: owning_members.clone(),
                },
                suite,
                Some("ci"),
            );
            if self.record_passing_subblock(
                &spec,
                Some(&ev_stage),
                &SideFragments::default(),
                now,
            )? {
                recorded += 1;
            }
        }
        Ok(recorded)
    }

    /// Records passing `stress:<tier>:<runner>:<member>` sub-blocks from a
    /// passing `just stress` run's `target/junit/repeat-*` XML reports.
    pub(super) fn record_passing_stress_groups(
        &self,
        suite: SubblockSuite,
        tier: StressTier,
        groups: &BTreeMap<(Runner, String), Vec<(u32, String)>>,
        target_junit_dir: &Path,
        now: u64,
    ) -> Result<usize> {
        if self.policy.bypass_reason().is_some() || groups.is_empty() {
            return Ok(0);
        }
        let repeat_xmls = collect_repeat_junit_xmls(target_junit_dir);
        let mut recorded = 0_usize;
        for ((runner, member), selected_tests) in groups {
            let runner_name = runner.name();
            let mut pass_counts: BTreeMap<String, u32> = BTreeMap::new();
            let mut any_failed = false;
            for (xml_runner, path) in &repeat_xmls {
                if *xml_runner != *runner {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(path) else {
                    continue;
                };
                let Ok(cases) = junit::test_case_outcomes(runner_name, &text) else {
                    continue;
                };
                for case in cases {
                    let test_id = junit::strip_nextest_stress_suffix(&case.test);
                    if selected_tests.iter().any(|(_, id)| id == test_id) {
                        if case.ending == Ending::Failed {
                            any_failed = true;
                        } else if case.ending == Ending::Passed {
                            *pass_counts.entry(test_id.to_owned()).or_default() += 1;
                        }
                    }
                }
            }
            if any_failed {
                continue;
            }
            let all_met = selected_tests
                .iter()
                .all(|(required, id)| pass_counts.get(id).copied().unwrap_or(0) >= *required);
            if !all_met {
                continue;
            }
            let stage = tempfile::tempdir().context("creating stress sub-block stage dir")?;
            let ev_stage = stage.path().join("evidence");
            let summary_xml = render_stress_summary_xml(selected_tests);
            let slug_member = strip_runner_prefix(member).replace(['/', ':'], "_");
            stage_single_runner_evidence(
                &ev_stage,
                "stress",
                &format!("stress-{}-{}-{slug_member}", tier.as_str(), runner_name),
                runner_name,
                &summary_xml,
            )?;
            let spec = self.spec_for(
                "stress",
                SubblockKind::Stress {
                    tier,
                    runner: *runner,
                    member: member.clone(),
                    selected_tests: selected_tests.clone(),
                },
                suite,
                Some("ci"),
            );
            if self.record_passing_subblock(
                &spec,
                Some(&ev_stage),
                &SideFragments::default(),
                now,
            )? {
                recorded += 1;
            }
        }
        Ok(recorded)
    }

    /// Lists all workspace packages belonging to `runner`'s ecosystem.
    pub(super) fn ecosystem_packages(&self, runner: Runner) -> Vec<String> {
        let target_kind = match runner {
            Runner::Nextest => affected::Kind::Crate,
            Runner::Vitest | Runner::Playwright => affected::Kind::TypeScript,
            Runner::Pytest => affected::Kind::Python,
        };
        let mut pkgs: Vec<String> = self
            .workspace
            .all()
            .filter(|(_, kind)| *kind == target_kind)
            .map(|(name, _)| strip_runner_prefix(&name).to_owned())
            .collect();
        pkgs.sort();
        pkgs.dedup();
        pkgs
    }

    fn journal_order_seed(&self, suite: SubblockSuite, runner: JournalRunner) -> Option<&str> {
        match runner {
            JournalRunner::Nextest | JournalRunner::Rustdoc => None,
            JournalRunner::Vitest | JournalRunner::Playwright | JournalRunner::Pytest => {
                if suite == SubblockSuite::T2 {
                    None
                } else {
                    Some(self.order_seed.as_str())
                }
            }
        }
    }

    /// Computes `(JournalKey, ContentKey)` for `spec` and checks whether a
    /// valid, signature-verified prior Level 2 journal exists on this
    /// `(head, host, step, subblock_id, content_key, order_seed)`.
    pub(super) fn load_valid_prior_journal(
        &self,
        spec: &SubblockSpec,
        runner: JournalRunner,
    ) -> Result<Option<(JournalKey, ContentKey, Journal)>> {
        let computed = compute_subblock_key_detailed(&self.key_context(), spec)?;
        let jkey = JournalKey::new(&self.head, &self.host, &spec.step, computed.subblock_id)?;
        let seed = self.journal_order_seed(spec.suite, runner);
        match self.journal_store.load_for_content_key(
            &self.key,
            &jkey,
            &computed.content_key,
            seed,
            Self::current_unix_secs(),
        ) {
            JournalLoad::Valid(journal) => Ok(Some((jkey, computed.content_key, journal))),
            JournalLoad::Missing | JournalLoad::Stale(_) | JournalLoad::Invalid(_) => Ok(None),
        }
    }

    /// Lists expected executable tests for `runner` via `listing::output_with_cache`,
    /// subtracting `quarantine.toml` and `target/skipped.txt`, and plumbing
    /// `Location::File { path, line }` into `VitestLocation` for
    /// `FilterMode::VitestFileLine`.
    pub(super) fn list_expected_for_runner(
        &self,
        runner: Runner,
        step: &str,
        nextest_profile: Option<&str>,
        extra_env: &[(&str, &str)],
    ) -> Result<RunnerListing> {
        let quarantined: BTreeSet<String> = if self.root.join(quarantine::LIST).is_file() {
            quarantine::read(&self.root)?
                .into_iter()
                .filter(|entry| entry.runner == runner)
                .map(|entry| entry.test.as_str().to_owned())
                .collect()
        } else {
            BTreeSet::new()
        };
        let service_skips = if runner == Runner::Nextest {
            inventory::read_nextest_service_skips(&self.root)
        } else {
            Vec::new()
        };
        let mut extra_args = Vec::new();
        let mut combined_env: Vec<(&str, &str)> = extra_env.to_vec();
        if Step::is_t2_suite_name(step) {
            let (t2_args, t2_env) = inventory::t2_listing_exclusions(
                runner,
                self.vitest_t2_tags_filter.as_deref(),
                !self.pytest_t2_attached,
                !self.mcp_conformance_t2,
            );
            extra_args.extend(t2_args);
            combined_env.extend(t2_env);
        }
        let test_suite = if step == "quick" {
            "quick"
        } else {
            "pre-merge"
        };
        let options = ListingOptions {
            cargo_profile: Some(self.cargo_profile()),
            nextest_profile,
            quick: step == "quick",
            test_suite: Some(test_suite),
            extra_args: &extra_args,
            extra_env: &combined_env,
            ..ListingOptions::default()
        };
        let raw = listing::output_with_cache(
            self.listing_cache.as_ref(),
            runner,
            &self.root,
            &self.cargo,
            &options,
        )?;
        let listed = listing::parse_executable(runner, &self.root, &raw)?;
        let mut by_member: BTreeMap<Option<String>, BTreeSet<String>> = BTreeMap::new();
        let mut vitest_locations = BTreeMap::new();

        for item in listed {
            let id = item.test.as_str();
            if quarantined.contains(id) {
                continue;
            }
            if runner == Runner::Nextest && !service_skips.is_empty() {
                let name = item.test.nextest_name();
                if service_skips.iter().any(|pattern| name.contains(pattern)) {
                    continue;
                }
            }
            let owner = match &item.location {
                Location::Target { package, .. } => Some(package.clone()),
                Location::File { path, line } => {
                    if runner == Runner::Vitest
                        && let Some(file_path) = path.as_deref()
                    {
                        vitest_locations.insert(
                            id.to_owned(),
                            VitestLocation {
                                file: file_path.to_owned(),
                                line: *line,
                            },
                        );
                    }
                    path.as_deref()
                        .and_then(|p| self.workspace.owner(p))
                        .map(|m| strip_runner_prefix(&m).to_owned())
                }
            };
            by_member.entry(owner).or_default().insert(id.to_owned());
        }

        Ok(RunnerListing {
            by_member,
            vitest_locations,
            quarantined,
        })
    }

    /// Computes the Level 2 per-test resume plan for a single sub-block using a
    /// pre-fetched [`RunnerListing`].
    #[expect(
        clippy::too_many_arguments,
        reason = "L2 planning binds spec, runner, live listing, member coordinates, package paths, and filter dir"
    )]
    pub(super) fn plan_l2_for_subblock(
        &self,
        spec: SubblockSpec,
        runner: JournalRunner,
        listing: &RunnerListing,
        member_key: Option<&str>,
        package: Option<&str>,
        package_paths: &[String],
        filter_dir: &Path,
    ) -> Result<L2Plan> {
        let Some((jkey, content_key, prior)) = self.load_valid_prior_journal(&spec, runner)? else {
            return Ok(L2Plan::RunFresh);
        };
        let lookup_key = member_key.map(str::to_owned);
        let Some(expected) = listing.by_member.get(&lookup_key) else {
            return Ok(L2Plan::RunFresh);
        };
        if expected.is_empty() {
            return Ok(L2Plan::RunFresh);
        }
        let sets = journal::compute_resume_sets(expected, Some(&prior));
        if sets.is_complete() {
            return Ok(L2Plan::Complete {
                jkey,
                content_key,
                l1_promotion_allowed: prior.allows_l1_promotion(),
                earliest_at: prior.earliest_at(),
            });
        }
        if !sets.unexpected_failed.is_empty()
            || sets.blocked_by_unexplained_non_zero
            || sets.remaining.is_empty()
            || (sets.passed.is_empty() && sets.failed.is_empty())
        {
            return Ok(L2Plan::RunFresh);
        }
        std::fs::create_dir_all(filter_dir)
            .with_context(|| format!("creating L2 filter dir {}", filter_dir.display()))?;
        let filter_plan = journal::build_resume_filters(&FilterBuildContext {
            runner,
            expected,
            passed: &sets.passed,
            remaining: &sets.remaining,
            quarantined: &listing.quarantined,
            package,
            package_paths,
            vitest_locations: &listing.vitest_locations,
            filter_dir: Some(filter_dir),
            limits: Limits::of_host(self.variables_bytes)?,
        })?;
        Ok(L2Plan::Resume(Box::new(L2ResumePlan {
            spec,
            jkey,
            content_key,
            passed_count: sets.passed.len(),
            remaining_count: sets.remaining.len(),
            filter_plan,
        })))
    }

    /// Records a single sub-block attempt into `JournalStore` from a runner
    /// JUnit XML file (on PASS, FAIL, or `SIGTERM`/interrupted partial runs).
    #[expect(
        clippy::too_many_arguments,
        reason = "recording an attempt takes spec, journal coordinates, runner, JUnit path, exit/interrupt state, side fragments, and clock"
    )]
    pub(super) fn record_subblock_junit_attempt(
        &self,
        spec: &SubblockSpec,
        jkey: &JournalKey,
        content_key: &ContentKey,
        runner: JournalRunner,
        xml_path: &Path,
        exit_status: i32,
        interrupted: bool,
        side_fragments: AttemptSideFragments<'_>,
        now: u64,
    ) -> Result<RecordAttemptReport> {
        let seed = self.journal_order_seed(spec.suite, runner);
        self.journal_store.record_attempt(
            &self.key,
            &RecordAttemptInput {
                id: jkey,
                content_key,
                tree: &self.tree,
                order_seed: seed,
                runner,
                exit_status,
                interrupted,
                source: AttemptOutcomeSource::JunitFile(xml_path),
                side_fragments,
                at: now,
            },
        )
    }

    pub(super) fn prior_journal_blocks_empty_expected(
        &self,
        jkey: &JournalKey,
        prior: &super::journal::Journal,
    ) -> bool {
        self.journal_store
            .journal_has_empty_expected_blocker(jkey, prior)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "journaling one nextest target binds step coordinates, target identity, XML/side inputs, exit/interrupt state, and clock"
    )]
    fn record_one_nextest_journal_target(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        krate: &str,
        binary: Option<String>,
        crate_xml: &str,
        exit_status: i32,
        interrupted: bool,
        refs_text: Option<&str>,
        records_by_crate: &BTreeMap<String, Vec<PathBuf>>,
        now: u64,
    ) -> Result<bool> {
        let Ok(cases) = junit::test_case_outcomes("nextest", crate_xml) else {
            return Ok(false);
        };
        let suite_failed = junit::has_suite_level_failure(crate_xml).unwrap_or(true);
        if cases.is_empty() && !suite_failed {
            return Ok(false);
        }
        let stage = tempfile::tempdir().context("creating nextest journal stage dir")?;
        let tmp_xml = stage.path().join("attempt.xml");
        std::fs::write(&tmp_xml, crate_xml)?;

        let mut refs_stage = None;
        if let Some(refs_raw) = refs_text
            && let Some(crate_dir) = self.workspace.folder(krate)
        {
            let filtered = filter_insta_refs_for_crate(refs_raw, &crate_dir);
            if !filtered.is_empty() {
                let p = stage.path().join("insta-refs.txt");
                std::fs::write(&p, filtered)?;
                refs_stage = Some(p);
            }
        }
        let mut rec_stage = None;
        if let Some(files) = records_by_crate.get(krate)
            && !files.is_empty()
        {
            let dir = stage.path().join("test-records");
            std::fs::create_dir_all(&dir)?;
            for src in files {
                if let Some(name) = src.file_name() {
                    std::fs::copy(src, dir.join(name))?;
                }
            }
            rec_stage = Some(dir);
        }

        let target_failed = suite_failed || cases.iter().any(|c| c.ending == Ending::Failed);
        let crate_exit = nextest_target_exit(target_failed, exit_status, interrupted);
        let spec = self.spec_for(
            step,
            SubblockKind::Nextest {
                krate: krate.to_owned(),
                binary,
            },
            suite,
            Some(nextest_profile),
        );
        let computed = compute_subblock_key_detailed(&self.key_context(), &spec)?;
        let jkey = JournalKey::new(&self.head, &self.host, step, computed.subblock_id)?;
        let _ = self.record_subblock_junit_attempt(
            &spec,
            &jkey,
            &computed.content_key,
            JournalRunner::Nextest,
            &tmp_xml,
            crate_exit,
            interrupted,
            AttemptSideFragments {
                insta_refs: refs_stage.as_deref(),
                test_records_dir: rec_stage.as_deref(),
                docs_samples_counts_dir: None,
            },
            now,
        )?;
        Ok(true)
    }

    /// Splits a nextest chunk's JUnit XML by crate and records each crate's
    /// attempt into `JournalStore` (safe on PASS, FAIL, and `SIGTERM` partial
    /// runs).
    #[expect(
        clippy::too_many_arguments,
        reason = "splitting and journaling a nextest chunk takes step coordinates, crate list, JUnit/side paths, exit/interrupt state, and clock"
    )]
    pub(super) fn record_nextest_chunk_journal(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        chunk_crates: &[String],
        xml_path: &Path,
        exit_status: i32,
        interrupted: bool,
        chunk_refs_file: Option<&Path>,
        test_records_dir: Option<&Path>,
        now: u64,
    ) -> Result<usize> {
        if chunk_crates.is_empty() || !xml_path.is_file() {
            return Ok(0);
        }
        let Ok(xml_text) = std::fs::read_to_string(xml_path) else {
            return Ok(0);
        };
        if xml_text.trim().is_empty() {
            return Ok(0);
        }
        let Ok(split_by_crate) = junit::split_nextest_by_crate(&xml_text) else {
            return Ok(0);
        };
        let refs_text = chunk_refs_file.and_then(|p| std::fs::read_to_string(p).ok());
        let records_by_crate = test_records_dir
            .filter(|dir| dir.is_dir())
            .map(partition_test_records_by_crate)
            .unwrap_or_default();

        let mut recorded = 0_usize;
        for krate in chunk_crates {
            let Some(crate_xml) = split_by_crate.get(krate) else {
                continue;
            };
            if self.record_one_nextest_journal_target(
                step,
                suite,
                nextest_profile,
                krate,
                None,
                crate_xml,
                exit_status,
                interrupted,
                refs_text.as_deref(),
                &records_by_crate,
                now,
            )? {
                recorded += 1;
            }
        }
        Ok(recorded)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "journaling one non-Rust package takes step coordinates, runner, package, JUnit/docs paths, exit/interrupt state, and clock"
    )]
    fn record_one_non_rust_package_journal(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        runner: Runner,
        pkg_opt: Option<String>,
        docs_site_prebuilt: Option<bool>,
        xml_path: &Path,
        exit_status: i32,
        interrupted: bool,
        docs_counts_dir: &Path,
        now: u64,
    ) -> Result<()> {
        let stage = tempfile::tempdir().context("creating non-rust journal stage dir")?;
        let counts_stage =
            stage_non_rust_docs_counts(stage.path(), runner, pkg_opt.as_deref(), docs_counts_dir)?;
        let spec = self
            .spec_for(
                step,
                non_rust_kind(runner, pkg_opt),
                suite,
                Some(nextest_profile),
            )
            .with_docs_site_prebuilt(docs_site_prebuilt);
        let computed = compute_subblock_key_detailed(&self.key_context(), &spec)?;
        let jkey = JournalKey::new(&self.head, &self.host, step, computed.subblock_id)?;
        let _ = self.record_subblock_junit_attempt(
            &spec,
            &jkey,
            &computed.content_key,
            JournalRunner::from(runner),
            xml_path,
            exit_status,
            interrupted,
            AttemptSideFragments {
                insta_refs: None,
                test_records_dir: None,
                docs_samples_counts_dir: counts_stage.as_deref(),
            },
            now,
        )?;
        Ok(())
    }

    /// Splits a non-Rust (`vitest`, `playwright`, `pytest`) JUnit XML by owning
    /// workspace package and records each package's attempt into `JournalStore`
    /// (safe on PASS, FAIL, and `SIGTERM` partial runs).
    #[expect(
        clippy::too_many_arguments,
        reason = "journaling non-Rust attempts takes step coordinates, runner, scope packages, JUnit/docs paths, exit/interrupt state, and clock"
    )]
    pub(super) fn record_non_rust_journal(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        runner: Runner,
        packages: Option<&[String]>,
        docs_site_prebuilt: Option<bool>,
        xml_path: &Path,
        exit_status: i32,
        interrupted: bool,
        docs_counts_dir: &Path,
        now: u64,
    ) -> Result<usize> {
        if !xml_path.is_file() {
            return Ok(0);
        }
        let Ok(xml_text) = std::fs::read_to_string(xml_path) else {
            return Ok(0);
        };
        if xml_text.trim().is_empty() {
            return Ok(0);
        }
        if let Some(pkg_name) = single_concrete_non_rust_package(packages) {
            let has_cases =
                junit::test_case_outcomes(runner.name(), &xml_text).is_ok_and(|c| !c.is_empty());
            let suite_failed = junit::has_suite_level_failure(&xml_text).unwrap_or(false);
            if has_cases || suite_failed {
                let pkg_exit = if suite_failed && exit_status == 0 {
                    1
                } else {
                    exit_status
                };
                self.record_one_non_rust_package_journal(
                    step,
                    suite,
                    nextest_profile,
                    runner,
                    Some(pkg_name),
                    docs_site_prebuilt,
                    xml_path,
                    pkg_exit,
                    interrupted,
                    docs_counts_dir,
                    now,
                )?;
                return Ok(1);
            }
            return Ok(0);
        }

        let Ok(split) = split_non_rust_junit_by_package(runner, &xml_text, &self.workspace) else {
            return Ok(0);
        };
        let listed_concrete_pkgs: BTreeSet<String> = match packages {
            Some(explicit) => explicit
                .iter()
                .filter(|p| !is_unowned_sentinel(p))
                .map(|p| strip_runner_prefix(p).to_owned())
                .collect(),
            None => self.ecosystem_packages(runner).into_iter().collect(),
        };
        let mut parsed_entries: Vec<(Option<String>, String, bool)> =
            Vec::with_capacity(split.len());
        let mut concrete_listed_failed = false;
        let mut unowned_failed = false;
        for (pkg_opt, pkg_xml) in split {
            let Ok(cases) = junit::test_case_outcomes(runner.name(), &pkg_xml) else {
                continue;
            };
            let suite_failed = junit::has_suite_level_failure(&pkg_xml).unwrap_or(true);
            if cases.is_empty() && !suite_failed {
                continue;
            }
            let pkg_failed = suite_failed || cases.iter().any(|c| c.ending == Ending::Failed);
            if pkg_failed {
                match pkg_opt.as_deref() {
                    Some(pkg) if listed_concrete_pkgs.contains(pkg) => {
                        concrete_listed_failed = true;
                    }
                    _ => {
                        unowned_failed = true;
                    }
                }
            }
            parsed_entries.push((pkg_opt, pkg_xml, pkg_failed));
        }
        let exit_accounting = NonRustExitAccounting {
            exit_one_explained: concrete_listed_failed && !unowned_failed,
            unowned_failed,
        };

        let mut recorded = 0_usize;
        for (pkg_opt, pkg_xml, pkg_failed) in parsed_entries {
            let stage = tempfile::tempdir().context("creating split non-rust journal stage dir")?;
            let tmp_xml = stage.path().join("attempt.xml");
            std::fs::write(&tmp_xml, &pkg_xml)?;
            let pkg_exit =
                non_rust_package_exit(pkg_failed, exit_status, interrupted, exit_accounting);
            self.record_one_non_rust_package_journal(
                step,
                suite,
                nextest_profile,
                runner,
                pkg_opt,
                docs_site_prebuilt,
                &tmp_xml,
                pkg_exit,
                interrupted,
                docs_counts_dir,
                now,
            )?;
            recorded += 1;
        }
        Ok(recorded)
    }

    /// Merges all verified attempts of a Level 2 journal into `out_dir`
    /// (`<runner>.xml`, `manifest.json`, and `raw-attempts/<runner>-attempt-<n>.xml`)
    /// and unions optional side-fragments.
    #[expect(
        clippy::too_many_arguments,
        reason = "merging journal evidence forwards journal key, content key, runner, output dir, invocation/chunk labels, and side-fragment destinations"
    )]
    pub(super) fn merge_subblock_journal(
        &self,
        jkey: &JournalKey,
        content_key: &ContentKey,
        runner: JournalRunner,
        out_dir: &Path,
        invocation_id: Option<&str>,
        chunk: Option<&str>,
        insta_refs_out: Option<&Path>,
        test_records_out: Option<&Path>,
        docs_samples_counts_out: Option<&Path>,
    ) -> Result<MergeJunitReport> {
        self.journal_store.merge_junit_into_evidence(
            &self.key,
            &MergeEvidenceInput {
                id: jkey,
                content_key,
                runner,
                out_dir,
                invocation_id,
                chunk,
                insta_refs_out,
                test_records_out,
                docs_samples_counts_out,
            },
        )
    }

    /// Plans Level 2 per-test resume for `rustdoc:<crate>` when a valid prior
    /// journal exists on this `(head, host, step, content_key)`.
    pub(super) fn plan_l2_rustdoc(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        krate: &str,
    ) -> Result<L2Plan> {
        let spec = self.spec_for(
            step,
            SubblockKind::Rustdoc {
                krate: krate.to_owned(),
            },
            suite,
            Some(nextest_profile),
        );
        let Some((jkey, content_key, prior)) =
            self.load_valid_prior_journal(&spec, JournalRunner::Rustdoc)?
        else {
            return Ok(L2Plan::RunFresh);
        };
        let list_out = crate::child_cargo::command(&self.cargo)
            .args([
                "test",
                "-p",
                krate,
                "--doc",
                "--profile",
                self.cargo_profile(),
                "--",
                "--list",
            ])
            .current_dir(&self.root)
            .output();
        let Ok(out) = list_out else {
            return Ok(L2Plan::RunFresh);
        };
        if !out.status.success() {
            return Ok(L2Plan::RunFresh);
        }
        let expected: BTreeSet<String> =
            journal::parse_rustdoc_list_output(&String::from_utf8_lossy(&out.stdout))
                .into_iter()
                .collect();
        if expected.is_empty() {
            return Ok(L2Plan::RunFresh);
        }
        let sets = journal::compute_resume_sets(&expected, Some(&prior));
        if sets.is_complete() {
            return Ok(L2Plan::Complete {
                jkey,
                content_key,
                l1_promotion_allowed: prior.allows_l1_promotion(),
                earliest_at: prior.earliest_at(),
            });
        }
        if !sets.unexpected_failed.is_empty()
            || sets.blocked_by_unexplained_non_zero
            || sets.remaining.is_empty()
            || (sets.passed.is_empty() && sets.failed.is_empty())
        {
            return Ok(L2Plan::RunFresh);
        }
        let filter_plan = journal::build_rustdoc_filters(
            &sets.remaining,
            Some(krate),
            Limits::of_host(self.variables_bytes)?,
        )?;
        Ok(L2Plan::Resume(Box::new(L2ResumePlan {
            spec,
            jkey,
            content_key,
            passed_count: sets.passed.len(),
            remaining_count: sets.remaining.len(),
            filter_plan,
        })))
    }

    /// Records `rustdoc:<crate>` outcomes parsed from a `_test-doctests` log
    /// into `JournalStore`.
    #[expect(
        clippy::too_many_arguments,
        reason = "recording rustdoc journal attempts takes step coordinates, crate name, log text, exit/interrupt state, and clock"
    )]
    pub(super) fn record_rustdoc_journal_from_log(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        krate: &str,
        log_text: &str,
        exit_status: i32,
        interrupted: bool,
        now: u64,
    ) -> Result<Option<RecordAttemptReport>> {
        let outcomes = parse_rustdoc_outcomes_for_crate(log_text, krate);
        if outcomes.is_empty() {
            return Ok(None);
        }
        let spec = self.spec_for(
            step,
            SubblockKind::Rustdoc {
                krate: krate.to_owned(),
            },
            suite,
            Some(nextest_profile),
        );
        let computed = compute_subblock_key_detailed(&self.key_context(), &spec)?;
        let jkey = JournalKey::new(&self.head, &self.host, step, computed.subblock_id)?;
        let report = self.journal_store.record_attempt(
            &self.key,
            &RecordAttemptInput {
                id: &jkey,
                content_key: &computed.content_key,
                tree: &self.tree,
                order_seed: None,
                runner: JournalRunner::Rustdoc,
                exit_status,
                interrupted,
                source: AttemptOutcomeSource::ExplicitOutcomes(outcomes),
                side_fragments: AttemptSideFragments::default(),
                at: now,
            },
        )?;
        Ok(Some(report))
    }

    fn read_known_failures(&self) -> Option<Vec<crate::known_failures::Entry>> {
        crate::known_failures::read(&self.root).ok()
    }

    fn read_quarantined_for(&self, runner: JournalRunner) -> Result<BTreeSet<String>> {
        let Some(suite_runner) = runner.to_suite_runner() else {
            return Ok(BTreeSet::new());
        };
        if !self.root.join(quarantine::LIST).is_file() {
            return Ok(BTreeSet::new());
        }
        Ok(quarantine::read(&self.root)?
            .into_iter()
            .filter(|entry| entry.runner == suite_runner)
            .map(|entry| entry.test.as_str().to_owned())
            .collect())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "building an isolated retry filter plan binds spec, runner, passed/failed IDs, package coords, and filter dir"
    )]
    fn build_isolated_retry_plan(
        &self,
        spec: SubblockSpec,
        runner: JournalRunner,
        passed_tests: &BTreeSet<String>,
        new_failures: Vec<String>,
        package: Option<&str>,
        package_paths: &[String],
        filter_dir: &Path,
    ) -> Result<IsolatedRetryPlan> {
        let computed = compute_subblock_key_detailed(&self.key_context(), &spec)?;
        let jkey = JournalKey::new(&self.head, &self.host, &spec.step, computed.subblock_id)?;
        let quarantined = self.read_quarantined_for(runner)?;
        let empty_locations = BTreeMap::new();
        let expected: BTreeSet<String> = passed_tests
            .iter()
            .chain(new_failures.iter())
            .cloned()
            .collect();
        std::fs::create_dir_all(filter_dir).with_context(|| {
            format!(
                "creating isolated retry filter dir {}",
                filter_dir.display()
            )
        })?;
        let empty_passed = BTreeSet::new();
        let filter_passed = if runner == JournalRunner::Playwright {
            passed_tests
        } else {
            &empty_passed
        };
        let filter_plan = journal::build_resume_filters(&FilterBuildContext {
            runner,
            expected: &expected,
            passed: filter_passed,
            remaining: &new_failures,
            quarantined: &quarantined,
            package,
            package_paths,
            vitest_locations: &empty_locations,
            filter_dir: Some(filter_dir),
            limits: Limits::of_host(self.variables_bytes)?,
        })?;
        Ok(IsolatedRetryPlan {
            spec,
            jkey,
            content_key: computed.content_key,
            new_failures,
            filter_plan,
        })
    }

    /// Inspects a failed `t2-suite` nextest chunk's JUnit XML and returns an
    /// isolated `1×` targeted retry plan iff total `new_failures` across the
    /// chunk is in `1..=2` and no failing crate has already spent its in-run
    /// retry.
    #[expect(
        clippy::too_many_arguments,
        reason = "inspecting a nextest chunk for isolated retry binds step coordinates, crates, XML path, filter root, and spent-retry set"
    )]
    pub(super) fn inspect_nextest_chunk_isolated_retries(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        chunk_crates: &[String],
        xml_path: &Path,
        filter_root: &Path,
        retried_subblocks: &BTreeSet<String>,
    ) -> Result<Option<NextestChunkRetryPlan>> {
        if !Step::is_t2_suite_name(step) || chunk_crates.is_empty() || !xml_path.is_file() {
            return Ok(None);
        }
        let Some(known) = self.read_known_failures() else {
            return Ok(None);
        };
        let Ok(xml_text) = std::fs::read_to_string(xml_path) else {
            return Ok(None);
        };
        let Ok(split) = junit::split_nextest_by_crate(&xml_text) else {
            return Ok(None);
        };

        let mut total_new_failures = 0_usize;
        let mut retry_targets: Vec<(String, BTreeSet<String>, Vec<String>)> = Vec::new();
        let mut siblings = Vec::new();

        for krate in chunk_crates {
            let crate_xml = split.get(krate).cloned().unwrap_or_else(empty_junit_xml);
            let Ok(cases) = junit::test_case_outcomes("nextest", &crate_xml) else {
                return Ok(None);
            };
            let mut failed = Vec::new();
            let mut passed = BTreeSet::new();
            for case in cases {
                match case.ending {
                    Ending::Failed => failed.push(case.test),
                    Ending::Passed => {
                        passed.insert(case.test);
                    }
                    Ending::Skipped => {}
                }
            }
            let subblock_key = format!("nextest:{krate}");
            let already = retried_subblocks.contains(&subblock_key);
            if let Some(new_fails) =
                select_isolated_new_failures(JournalRunner::Nextest, &failed, &known, already)
            {
                total_new_failures += new_fails.len();
                retry_targets.push((krate.clone(), passed, new_fails));
            } else {
                // If this crate had new failures (either >2 or already retried), fail closed: no retry for the chunk.
                let new_count = count_new_failures(JournalRunner::Nextest, &failed, &known);
                if new_count > 0 {
                    return Ok(None);
                }
                siblings.push(SiblingCrateEvidence {
                    krate: krate.clone(),
                    xml: crate_xml,
                    had_failure: !failed.is_empty(),
                });
            }
        }

        if total_new_failures == 0
            || total_new_failures > ISOLATED_RETRY_MAX_NEW_FAILURES
            || retry_targets.is_empty()
        {
            return Ok(None);
        }

        let mut retries = Vec::with_capacity(retry_targets.len());
        for (krate, passed, new_fails) in retry_targets {
            let spec = self.spec_for(
                step,
                SubblockKind::Nextest {
                    krate: krate.clone(),
                    binary: None,
                },
                suite,
                Some(nextest_profile),
            );
            let filter_dir = filter_root.join(format!("retry-nextest-{}", krate.replace('/', "_")));
            let plan = self.build_isolated_retry_plan(
                spec,
                JournalRunner::Nextest,
                &passed,
                new_fails,
                Some(krate.as_str()),
                &[],
                &filter_dir,
            )?;
            retries.push((krate, plan));
        }

        Ok(Some(NextestChunkRetryPlan { retries, siblings }))
    }

    /// Inspects a failed `t2-suite` non-Rust (`vitest`, `playwright`, `pytest`)
    /// JUnit XML and returns an isolated `1×` targeted retry plan iff total
    /// `new_failures` is in `1..=2` and no failing package has already spent its
    /// in-run retry.
    #[expect(
        clippy::too_many_arguments,
        reason = "inspecting non-Rust JUnit for isolated retry binds step coordinates, runner, packages, XML path, filter root, and spent-retry set"
    )]
    pub(super) fn inspect_non_rust_isolated_retries(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        runner: Runner,
        packages: Option<&[String]>,
        docs_site_prebuilt: Option<bool>,
        xml_path: &Path,
        filter_root: &Path,
        retried_subblocks: &BTreeSet<String>,
    ) -> Result<Option<NonRustRetryPlan>> {
        if !Step::is_t2_suite_name(step) || !xml_path.is_file() {
            return Ok(None);
        }
        let Some(known) = self.read_known_failures() else {
            return Ok(None);
        };
        let Ok(xml_text) = std::fs::read_to_string(xml_path) else {
            return Ok(None);
        };
        if xml_text.trim().is_empty() {
            return Ok(None);
        }
        let jrunner = JournalRunner::from(runner);
        let split: BTreeMap<Option<String>, String> =
            if let Some(pkg_name) = single_concrete_non_rust_package(packages) {
                BTreeMap::from([(Some(pkg_name), xml_text)])
            } else {
                let Ok(map) = split_non_rust_junit_by_package(runner, &xml_text, &self.workspace)
                else {
                    return Ok(None);
                };
                map
            };

        let mut total_new_failures = 0_usize;
        let mut retry_targets: Vec<(Option<String>, BTreeSet<String>, Vec<String>)> = Vec::new();
        let mut siblings = Vec::new();

        for (pkg_opt, pkg_xml) in split {
            let Ok(cases) = junit::test_case_outcomes(runner.name(), &pkg_xml) else {
                return Ok(None);
            };
            if junit::has_suite_level_failure(&pkg_xml).unwrap_or(false)
                && !cases.iter().any(|c| c.ending == Ending::Failed)
            {
                return Ok(None);
            }
            let mut failed = Vec::new();
            let mut passed = BTreeSet::new();
            for case in cases {
                match case.ending {
                    Ending::Failed => failed.push(case.test),
                    Ending::Passed => {
                        passed.insert(case.test);
                    }
                    Ending::Skipped => {}
                }
            }
            let subblock_key = format!(
                "{}:{}",
                runner.name(),
                pkg_opt.as_deref().unwrap_or("::unowned")
            );
            let already = retried_subblocks.contains(&subblock_key);
            if let Some(new_fails) = select_isolated_new_failures(jrunner, &failed, &known, already)
            {
                total_new_failures += new_fails.len();
                retry_targets.push((pkg_opt, passed, new_fails));
            } else {
                if count_new_failures(jrunner, &failed, &known) > 0 {
                    return Ok(None);
                }
                siblings.push(SiblingPackageEvidence {
                    package: pkg_opt,
                    xml: pkg_xml,
                    had_failure: !failed.is_empty(),
                });
            }
        }

        if total_new_failures == 0
            || total_new_failures > ISOLATED_RETRY_MAX_NEW_FAILURES
            || retry_targets.is_empty()
        {
            return Ok(None);
        }

        let mut retries = Vec::with_capacity(retry_targets.len());
        for (pkg_opt, passed, new_fails) in retry_targets {
            let spec = self
                .spec_for(
                    step,
                    non_rust_kind(runner, pkg_opt.clone()),
                    suite,
                    Some(nextest_profile),
                )
                .with_docs_site_prebuilt(docs_site_prebuilt);
            let pkg_slug = pkg_opt.as_deref().unwrap_or("unowned").replace('/', "_");
            let filter_dir = filter_root.join(format!("retry-{}-{pkg_slug}", runner.name()));
            let pkg_paths: Vec<String> = pkg_opt.iter().cloned().collect();
            let plan = self.build_isolated_retry_plan(
                spec,
                jrunner,
                &passed,
                new_fails,
                pkg_opt.as_deref(),
                &pkg_paths,
                &filter_dir,
            )?;
            retries.push((pkg_opt, plan));
        }

        Ok(Some(NonRustRetryPlan { retries, siblings }))
    }

    /// Inspects a single already-journaled `t2-suite` sub-block (used after a
    /// resumed L2 batch fails) for `1..=2` isolated `new_failures`.
    #[expect(
        clippy::too_many_arguments,
        reason = "inspecting a journaled sub-block for isolated retry binds spec, journal keys, runner, package coords, filter dir, and spent-retry flag"
    )]
    pub(super) fn inspect_journal_isolated_retry(
        &self,
        spec: SubblockSpec,
        jkey: &JournalKey,
        content_key: &ContentKey,
        runner: JournalRunner,
        package: Option<&str>,
        package_paths: &[String],
        filter_dir: &Path,
        already_retried: bool,
    ) -> Result<Option<IsolatedRetryPlan>> {
        if !Step::is_t2_suite_name(&spec.step) || already_retried {
            return Ok(None);
        }
        let Some(known) = self.read_known_failures() else {
            return Ok(None);
        };
        let seed = self.journal_order_seed(spec.suite, runner);
        let JournalLoad::Valid(journal) = self.journal_store.load_for_content_key(
            &self.key,
            jkey,
            content_key,
            seed,
            Self::current_unix_secs(),
        ) else {
            return Ok(None);
        };
        let mut failed = Vec::new();
        let mut passed = BTreeSet::new();
        for (id, outcome) in journal.latest_outcomes() {
            match outcome {
                TestOutcome::Fail => failed.push(id.to_owned()),
                TestOutcome::Pass => {
                    passed.insert(id.to_owned());
                }
                TestOutcome::Skip => {}
            }
        }
        let Some(new_fails) =
            select_isolated_new_failures(runner, &failed, &known, already_retried)
        else {
            return Ok(None);
        };
        let plan = self.build_isolated_retry_plan(
            spec,
            runner,
            &passed,
            new_fails,
            package,
            package_paths,
            filter_dir,
        )?;
        Ok(Some(plan))
    }

    /// Inspects a failed `t2-suite` rustdoc log and returns isolated `1×`
    /// targeted retry plans iff no compile error occurred, total `new_failures`
    /// across `crates` is in `1..=2`, and no failing crate was already retried.
    pub(super) fn inspect_rustdoc_isolated_retries(
        &self,
        step: &str,
        suite: SubblockSuite,
        nextest_profile: &str,
        crates: &[String],
        log_text: &str,
        retried_subblocks: &BTreeSet<String>,
    ) -> Result<Option<Vec<(String, IsolatedRetryPlan)>>> {
        if !Step::is_t2_suite_name(step)
            || crates.is_empty()
            || log_text.contains("could not compile")
            || log_text.contains("error: could not compile")
        {
            return Ok(None);
        }
        let Some(known) = self.read_known_failures() else {
            return Ok(None);
        };
        let mut total_new_failures = 0_usize;
        let mut targets: Vec<(String, Vec<String>)> = Vec::new();
        for krate in crates {
            let outcomes = parse_rustdoc_outcomes_for_crate(log_text, krate);
            let failed: Vec<String> = outcomes
                .into_iter()
                .filter(|o| o.outcome == TestOutcome::Fail)
                .map(|o| o.test_id)
                .collect();
            let subblock_key = format!("rustdoc:{krate}");
            let already = retried_subblocks.contains(&subblock_key);
            if let Some(new_fails) =
                select_isolated_new_failures(JournalRunner::Rustdoc, &failed, &known, already)
            {
                total_new_failures += new_fails.len();
                targets.push((krate.clone(), new_fails));
            } else if count_new_failures(JournalRunner::Rustdoc, &failed, &known) > 0 {
                return Ok(None);
            }
        }
        if total_new_failures == 0
            || total_new_failures > ISOLATED_RETRY_MAX_NEW_FAILURES
            || targets.is_empty()
        {
            return Ok(None);
        }
        let limits = Limits::of_host(self.variables_bytes)?;
        let mut out = Vec::with_capacity(targets.len());
        for (krate, new_fails) in targets {
            let spec = self.spec_for(
                step,
                SubblockKind::Rustdoc {
                    krate: krate.clone(),
                },
                suite,
                Some(nextest_profile),
            );
            let computed = compute_subblock_key_detailed(&self.key_context(), &spec)?;
            let jkey = JournalKey::new(&self.head, &self.host, step, computed.subblock_id)?;
            let filter_plan = journal::build_rustdoc_filters(&new_fails, Some(&krate), limits)?;
            out.push((
                krate,
                IsolatedRetryPlan {
                    spec,
                    jkey,
                    content_key: computed.content_key,
                    new_failures: new_fails,
                    filter_plan,
                },
            ));
        }
        Ok(Some(out))
    }
}

fn count_new_failures(
    runner: JournalRunner,
    failed_tests: &[String],
    known_failures: &[crate::known_failures::Entry],
) -> usize {
    let runner_name = runner.as_str();
    let known: BTreeSet<&str> = known_failures
        .iter()
        .filter(|entry| entry.runner == runner_name)
        .map(|entry| entry.id.as_str())
        .collect();
    failed_tests
        .iter()
        .filter(|id| !id.trim().is_empty() && !known.contains(id.as_str()))
        .collect::<BTreeSet<_>>()
        .len()
}

/// Writes one [`FilterBatch`]'s filter/args files under `batch_dir` and returns
/// the `GOODFETCH_GATE_RUNTIME_*` environment variables for that invocation.
///
/// For `nextest`, splits multi-expression batches into one filter file per
/// expression so each single `-E` flag passed by shell wrappers stays strictly
/// within `Limits::of_host().argument`.
pub(super) fn materialize_filter_invocations(
    runner: JournalRunner,
    plan: &ResumeFilterPlan,
    batch_dir: &Path,
) -> Result<Vec<Vec<(String, String)>>> {
    std::fs::create_dir_all(batch_dir)
        .with_context(|| format!("creating L2 batch dir {}", batch_dir.display()))?;
    let mut invocations = Vec::new();
    for (idx, batch) in plan.batches.iter().enumerate() {
        match runner {
            JournalRunner::Nextest => {
                let exprs: Vec<String> = if let Some(content) = &batch.filter_file_content {
                    content
                        .lines()
                        .map(str::trim)
                        .filter(|line| !line.is_empty())
                        .map(str::to_owned)
                        .collect()
                } else {
                    batch
                        .args
                        .iter()
                        .filter_map(|arg| arg.strip_prefix("--filterset="))
                        .map(str::to_owned)
                        .collect()
                };
                for (sub, expr) in exprs.iter().enumerate() {
                    let path = batch_dir.join(format!("nextest-resume-{idx}-{sub}.filter"));
                    std::fs::write(&path, format!("{expr}\n"))
                        .with_context(|| format!("writing {}", path.display()))?;
                    invocations.push(vec![(
                        ENV_RESUME_FILTER_FILE.to_owned(),
                        path.display().to_string(),
                    )]);
                }
            }
            JournalRunner::Vitest => {
                let path = batch_dir.join(format!("vitest-resume-{idx}.args"));
                write_args_lines(&path, &batch.args)?;
                let mut env = vec![(ENV_VITEST_ARGS_FILE.to_owned(), path.display().to_string())];
                if plan.omit_quarantine_pattern {
                    env.push((ENV_VITEST_OMIT_QUARANTINE.to_owned(), "1".to_owned()));
                }
                invocations.push(env);
            }
            JournalRunner::Playwright => {
                write_optional_filter_file(batch)?;
                let path = batch_dir.join(format!("playwright-resume-{idx}.args"));
                write_args_lines(&path, &batch.args)?;
                invocations.push(vec![(
                    ENV_PLAYWRIGHT_ARGS_FILE.to_owned(),
                    path.display().to_string(),
                )]);
            }
            JournalRunner::Pytest => {
                write_optional_filter_file(batch)?;
                let path = batch_dir.join(format!("pytest-resume-{idx}.args"));
                write_args_lines(&path, &batch.args)?;
                invocations.push(vec![(
                    ENV_PYTEST_ARGS_FILE.to_owned(),
                    path.display().to_string(),
                )]);
            }
            JournalRunner::Rustdoc => {
                let path = batch_dir.join(format!("rustdoc-resume-{idx}.args"));
                write_args_lines(&path, &batch.args)?;
                invocations.push(vec![(
                    ENV_RUSTDOC_ARGS_FILE.to_owned(),
                    path.display().to_string(),
                )]);
            }
        }
    }
    Ok(invocations)
}

fn write_optional_filter_file(batch: &FilterBatch) -> Result<()> {
    if let (Some(path), Some(content)) = (&batch.filter_file, &batch.filter_file_content) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(path, content).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

fn write_args_lines(path: &Path, args: &[String]) -> Result<()> {
    let mut text = args.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// Parses `cargo test --doc` output lines (`test <name> ... ok|FAILED|ignored`)
/// under the `Doc-tests <crate_ident>` section for `krate`.
pub(super) fn parse_rustdoc_outcomes_for_crate(
    log_text: &str,
    krate: &str,
) -> Vec<RecordedTestOutcome> {
    let expected_ident = krate.replace('-', "_");
    let mut in_section = false;
    let mut any_section_header = false;
    let mut out = Vec::new();
    for raw in log_text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("Doc-tests ") {
            any_section_header = true;
            in_section = rest.trim() == expected_ident;
            continue;
        }
        if any_section_header && !in_section {
            continue;
        }
        let Some(rest) = line.strip_prefix("test ") else {
            continue;
        };
        let Some((name, status)) = rest.rsplit_once(" ... ") else {
            continue;
        };
        let outcome = if status.starts_with("ok") {
            TestOutcome::Pass
        } else if status.starts_with("FAILED") {
            TestOutcome::Fail
        } else if status.starts_with("ignored") {
            TestOutcome::Skip
        } else {
            continue;
        };
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            out.push(RecordedTestOutcome {
                test_id: trimmed.to_owned(),
                outcome,
                duration_ms: 0,
            });
        }
    }
    out
}

/// Maps a gate step + form to its canonical [`SubblockSuite`].
pub(super) fn subblock_suite_for(step: &str, form: Form, layer: Layer) -> SubblockSuite {
    if matches!(layer, Layer::Release) {
        return SubblockSuite::Release;
    }
    match Step::from_name(step) {
        Some(Step::Quick) => SubblockSuite::Quick,
        Some(Step::T2Suite) => SubblockSuite::T2,
        Some(Step::PreMerge) => SubblockSuite::PreMerge,
        _ => match form {
            Form::Quick => SubblockSuite::Quick,
            Form::T2 => SubblockSuite::T2,
            Form::All | Form::Batch | Form::Changed | Form::Docs | Form::Preflight => {
                SubblockSuite::PreMerge
            }
        },
    }
}

fn fail_to_pass_subblock_matches(
    entry_id: &str,
    entry_key: &str,
    subblock_id: &str,
    content_key: &str,
) -> bool {
    if entry_id == subblock_id && entry_key == content_key {
        return true;
    }
    // Multi-binary crates (e.g. `xtask`, `goodfetch-kennel`) log crate-level
    // `nextest:<krate>` in L2/`resume-audit.tsv` while L1 promotes binary-level
    // `nextest:<krate>::<bin>` (or vice versa). Because crate-level and
    // binary-level keys differ, match across that granularity boundary on the
    // same `(head, step)` (ADR 0064).
    for prefix in ["nextest:", "t3-nextest:"] {
        let (Some(entry_rest), Some(target_rest)) = (
            entry_id.strip_prefix(prefix),
            subblock_id.strip_prefix(prefix),
        ) else {
            continue;
        };
        match (entry_rest.split_once("::"), target_rest.split_once("::")) {
            (None, Some((target_krate, _))) if entry_rest == target_krate => return true,
            (Some((entry_krate, _)), None) if entry_krate == target_rest => return true,
            _ => {}
        }
    }
    false
}

pub(super) fn audit_entries_block_subblock(
    audit_entries: &[journal::ResumeAuditEntry],
    head: &str,
    step: &str,
    subblock_id: &SubblockId,
    content_key: &ContentKey,
) -> bool {
    audit_entries.iter().any(|entry| {
        entry.head == head
            && entry.step == step
            && fail_to_pass_subblock_matches(
                &entry.subblock_id,
                &entry.content_key,
                subblock_id.as_str(),
                content_key.as_str(),
            )
    })
}

pub(super) use super::subblock_key::is_unowned_sentinel;

/// Returns `Some(bare_package)` only when `packages` names a single concrete
/// package (never an unowned sentinel, whose full-runner XML must be split).
fn single_concrete_non_rust_package(packages: Option<&[String]>) -> Option<String> {
    match packages {
        Some([single]) if !is_unowned_sentinel(single) => {
            Some(strip_runner_prefix(single).to_owned())
        }
        _ => None,
    }
}

#[derive(Default)]
struct SplitNextestXmls {
    by_crate: BTreeMap<String, String>,
    by_binary: BTreeMap<String, String>,
    duplicate_crates: BTreeSet<String>,
    duplicate_binaries: BTreeSet<String>,
}

impl SplitNextestXmls {
    fn is_duplicate(&self, krate: &str, binary: Option<&str>) -> bool {
        match binary {
            Some(bin) => self
                .duplicate_binaries
                .contains(&junit::nextest_binary_id(krate, bin)),
            None => self.duplicate_crates.contains(krate),
        }
    }

    fn get(&self, krate: &str, binary: Option<&str>) -> Option<&String> {
        match binary {
            Some(bin) => self.by_binary.get(&junit::nextest_binary_id(krate, bin)),
            None => self.by_crate.get(krate),
        }
    }
}

fn split_nextest_xmls_unique(
    nextest_paths: &[PathBuf],
    needs_crate_split: bool,
    needs_binary_split: bool,
) -> Result<SplitNextestXmls> {
    let mut split = SplitNextestXmls::default();
    for xml_path in nextest_paths {
        let text = std::fs::read_to_string(xml_path)
            .with_context(|| format!("reading {}", xml_path.display()))?;
        if needs_crate_split {
            for (krate, xml) in junit::split_nextest_by_crate(&text)
                .with_context(|| format!("splitting {} by crate", xml_path.display()))?
            {
                insert_unique_xml(&mut split.by_crate, &mut split.duplicate_crates, krate, xml);
            }
        }
        if needs_binary_split {
            for (binary_id, xml) in junit::split_nextest_by_binary(&text)
                .with_context(|| format!("splitting {} by binary", xml_path.display()))?
            {
                insert_unique_xml(
                    &mut split.by_binary,
                    &mut split.duplicate_binaries,
                    binary_id,
                    xml,
                );
            }
        }
    }
    Ok(split)
}

/// Inserts `(key, xml)` unless `key` already appeared in an earlier XML file;
/// collisions mark `key` in `duplicates` so callers fail closed rather than
/// silently overwriting earlier outcomes.
fn insert_unique_xml(
    map: &mut BTreeMap<String, String>,
    duplicates: &mut BTreeSet<String>,
    key: String,
    xml: String,
) {
    match map.entry(key) {
        std::collections::btree_map::Entry::Occupied(entry) => {
            duplicates.insert(entry.key().clone());
        }
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert(xml);
        }
    }
}

/// Builds the canonical [`SubblockKind`] for a non-Rust runner + optional package.
pub(super) fn non_rust_kind(runner: Runner, package: Option<String>) -> SubblockKind {
    match runner {
        Runner::Vitest => SubblockKind::Vitest { package },
        Runner::Playwright => SubblockKind::Playwright { package },
        Runner::Pytest => SubblockKind::Pytest { package },
        Runner::Nextest => SubblockKind::Nextest {
            krate: package.unwrap_or_default(),
            binary: None,
        },
    }
}

/// Parses `selection.tsv` lines (`<runner>\t<argument>`) grouped by [`Runner`]
/// together with each runner's owning workspace members.
///
/// Fails closed: if any selection line for a runner cannot be mapped to a
/// concrete owned workspace member (e.g. nextest `--filterset=test(...)`,
/// vitest `--tags-filter=...`, pytest `-m`/`journey(...)`, or an unowned test
/// file) or if `owning_members` is empty, expands to every workspace member of
/// that runner's ecosystem (preserving `ts:`/`pytest:` prefixes) plus
/// [`affected::UNOWNED`] for non-Rust runners.
pub(super) fn parse_smoke_selection_by_runner(
    selection_text: &str,
    workspace: &WorkspaceMembers,
) -> BTreeMap<Runner, (Vec<String>, BTreeSet<String>)> {
    let mut grouped: BTreeMap<Runner, (Vec<String>, BTreeSet<String>)> = BTreeMap::new();
    let mut unmapped_runners: BTreeSet<Runner> = BTreeSet::new();
    for raw in selection_text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((runner_raw, arg)) = trimmed.split_once('\t') else {
            continue;
        };
        let Some(runner) = Runner::from_name(runner_raw.trim()) else {
            continue;
        };
        let entry = grouped.entry(runner).or_default();
        entry.0.push(trimmed.to_owned());
        if let Some(owner) = infer_member_from_selection_arg(runner, arg.trim(), workspace) {
            entry.1.insert(owner);
        } else {
            unmapped_runners.insert(runner);
        }
    }
    for (&runner, (_, owners)) in &mut grouped {
        if unmapped_runners.contains(&runner) || owners.is_empty() {
            let target_kind = match runner {
                Runner::Nextest => affected::Kind::Crate,
                Runner::Vitest | Runner::Playwright => affected::Kind::TypeScript,
                Runner::Pytest => affected::Kind::Python,
            };
            for (name, kind) in workspace.all() {
                if kind == target_kind {
                    owners.insert(name);
                }
            }
            if runner != Runner::Nextest {
                owners.insert(affected::UNOWNED.to_owned());
            }
        }
    }
    grouped
}

/// Parses `xtask stress select` output (`<count>\t<runner>\t<test_id>`) grouped
/// by `(runner, member)` for Level 1 `stress:<tier>:<runner>:<member>` caching.
pub(super) fn parse_stress_selection_by_group(
    selection_text: &str,
    workspace: &WorkspaceMembers,
) -> BTreeMap<(Runner, String), Vec<(u32, String)>> {
    let mut grouped: BTreeMap<(Runner, String), Vec<(u32, String)>> = BTreeMap::new();
    for raw in selection_text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(3, '\t');
        let (Some(count_raw), Some(runner_raw), Some(test_id)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let Ok(count) = count_raw.trim().parse::<u32>() else {
            continue;
        };
        let Some(runner) = Runner::from_name(runner_raw.trim()) else {
            continue;
        };
        let test_id = test_id.trim();
        let member = infer_member_from_test_id(runner, test_id, workspace);
        grouped
            .entry((runner, member))
            .or_default()
            .push((count, test_id.to_owned()));
    }
    grouped
}

fn infer_member_from_selection_arg(
    runner: Runner,
    arg: &str,
    workspace: &WorkspaceMembers,
) -> Option<String> {
    match runner {
        Runner::Nextest => {
            // Nextest filterset or `binary::test` prefix, e.g. `package(goodfetch-foxhound)` or `goodfetch-foxhound::it`.
            if let Some(start) = arg.find("package(")
                && let Some(end) = arg[start + 8..].find(')')
            {
                let inner = arg[start + 8..start + 8 + end].trim_start_matches('=');
                if workspace.folder(inner).is_some() {
                    return Some(inner.to_owned());
                }
            }
            if let Some(start) = arg.find("binary_id(")
                && let Some(end) = arg[start + 10..].find(')')
            {
                let bin = arg[start + 10..start + 10 + end].trim_start_matches('=');
                let krate = bin.split("::").next().unwrap_or(bin);
                if workspace.folder(krate).is_some() {
                    return Some(krate.to_owned());
                }
            }
            let first = arg.split("::").next().unwrap_or(arg);
            workspace.folder(first).map(|_| first.to_owned())
        }
        Runner::Vitest | Runner::Playwright | Runner::Pytest => {
            let path = arg.split("::").next().unwrap_or(arg);
            let owner = workspace.owner(path)?;
            let prefix_hint = if runner == Runner::Pytest {
                "pytest:"
            } else {
                "ts:"
            };
            let bare = strip_runner_prefix(&owner);
            let prefixed = format!("{prefix_hint}{bare}");
            if workspace.kind(&prefixed).is_some() {
                Some(prefixed)
            } else {
                Some(owner)
            }
        }
    }
}

fn infer_member_from_test_id(
    runner: Runner,
    test_id: &str,
    workspace: &WorkspaceMembers,
) -> String {
    match runner {
        Runner::Nextest => {
            let binary = test_id.split_whitespace().next().unwrap_or(test_id);
            binary.split("::").next().unwrap_or(binary).to_owned()
        }
        Runner::Vitest | Runner::Playwright | Runner::Pytest => {
            let path = test_id
                .split("::")
                .next()
                .unwrap_or(test_id)
                .split(" > ")
                .next()
                .unwrap_or(test_id)
                .trim();
            let Some(owner) = workspace.owner(path) else {
                return affected::UNOWNED.to_owned();
            };
            if owner.starts_with("ts:") || owner.starts_with("pytest:") {
                let prefix_hint = if runner == Runner::Pytest {
                    "pytest:"
                } else {
                    "ts:"
                };
                format!("{prefix_hint}{}", strip_runner_prefix(&owner))
            } else {
                owner
            }
        }
    }
}

/// Maps a T2 nextest chunk exit code onto one split crate/binary's journal
/// attempt exit status (`R-6a` strict allowlist): only clean pass (`0`) or
/// normal sibling test failure (`100`) yields `0` for an all-passing target;
/// abnormal chunk exits (compiler/metadata failure `101`/`102`, setup failure
/// `105`, deadline `124`, OOM `137`, etc.) stay non-zero verbatim so L1
/// promotion and merged-evidence verdicts remain fail-closed.
fn nextest_target_exit(target_failed: bool, chunk_exit: i32, interrupted: bool) -> i32 {
    if target_failed {
        if chunk_exit != 0 { chunk_exit } else { 100 }
    } else if interrupted {
        chunk_exit
    } else if chunk_exit == 0 || chunk_exit == 100 {
        0
    } else {
        chunk_exit
    }
}

/// Per-runner failure accounting across split non-Rust packages (`X-02`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NonRustExitAccounting {
    exit_one_explained: bool,
    unowned_failed: bool,
}

/// Maps a non-Rust multi-package runner exit code onto one split package's
/// journal attempt exit status (`L-05` + `X-02` strict allowlist): only normal
/// pass (`0`) with zero `::unowned` failures, or normal sibling test failure
/// (`1`) *explained* by at least one failure owned by a concrete listed package
/// with zero `::unowned` failures, yields `0` for an all-passing package. Any
/// `::unowned` failure (even with runner exit `0`), unexplained exit `1`, or
/// fatal/abnormal runner exit (e.g. pytest `2..=5`, panic `101`, timeout `124`,
/// OOM `137`) stays non-zero so partial passing XML is never masked as `0`.
fn non_rust_package_exit(
    pkg_failed: bool,
    exit_status: i32,
    interrupted: bool,
    accounting: NonRustExitAccounting,
) -> i32 {
    if pkg_failed {
        if exit_status != 0 { exit_status } else { 1 }
    } else if interrupted {
        exit_status
    } else if accounting.unowned_failed {
        if exit_status != 0 { exit_status } else { 1 }
    } else if exit_status == 0 || (exit_status == 1 && accounting.exit_one_explained) {
        0
    } else {
        exit_status
    }
}

/// Splits a non-Rust (`vitest`, `playwright`, `pytest`) JUnit XML document by
/// owning workspace package (`Some(pkg)` vs `None` for unowned tests),
/// verifying round-trip test-case count, `(test, suite, ending)` parity, and
/// exact aggregate suite-level `failures` and `errors` parity (`X-10`).
pub(super) fn split_non_rust_junit_by_package(
    runner: Runner,
    xml_text: &str,
    workspace: &WorkspaceMembers,
) -> Result<BTreeMap<Option<String>, String>> {
    let input_cases = junit::test_case_outcomes(runner.name(), xml_text)?;
    let input_suite_totals = junit::suite_failure_error_totals(xml_text)?;
    let mut by_pkg: BTreeMap<Option<String>, NonRustSplitAcc> = BTreeMap::new();
    let mut reader = Reader::from_str(xml_text);
    let mut active_suite: Option<ActiveNonRustSuite> = None;

    loop {
        let before = usize::try_from(reader.buffer_position())
            .expect("invariant: XML buffer offset fits in usize");
        let event = reader
            .read_event()
            .context("parsing non-Rust JUnit XML for package split")?;
        let after = usize::try_from(reader.buffer_position())
            .expect("invariant: XML buffer offset fits in usize");
        if matches!(event, Event::Eof) {
            break;
        }
        process_non_rust_split_event(
            runner,
            workspace,
            xml_text.as_bytes(),
            &event,
            ByteSpan { before, after },
            &mut active_suite,
            &mut by_pkg,
        )?;
    }

    finalize_non_rust_split(runner, &input_cases, input_suite_totals, by_pkg)
}

#[derive(Clone, Copy)]
struct ByteSpan {
    before: usize,
    after: usize,
}

fn process_non_rust_split_event(
    runner: Runner,
    workspace: &WorkspaceMembers,
    input_bytes: &[u8],
    event: &Event<'_>,
    span: ByteSpan,
    active_suite: &mut Option<ActiveNonRustSuite>,
    by_pkg: &mut BTreeMap<Option<String>, NonRustSplitAcc>,
) -> Result<()> {
    let ByteSpan { before, after } = span;
    match event {
        Event::Start(element) => match active_suite.as_mut() {
            None if element.local_name().as_ref() == b"testsuite" => {
                let pkg = suite_package_owner(element, workspace);
                if runner == Runner::Pytest && pkg.is_none() {
                    *active_suite = Some(ActiveNonRustSuite::PytestCases(PytestSuiteSplit::new(
                        element, before,
                    )));
                } else {
                    let acc = by_pkg.entry(pkg.clone()).or_default();
                    acc.record_suite_attrs(element);
                    Writer::new(&mut acc.suites_xml)
                        .write_event(Event::Start(element.to_owned()))
                        .context("writing split non-Rust <testsuite>")?;
                    *active_suite = Some(ActiveNonRustSuite::Whole { pkg, depth: 1 });
                }
            }
            None => {}
            Some(ActiveNonRustSuite::Whole { pkg, depth }) => {
                *depth += 1;
                let acc = by_pkg
                    .get_mut(pkg)
                    .expect("invariant: active suite package exists");
                Writer::new(&mut acc.suites_xml)
                    .write_event(Event::Start(element.to_owned()))
                    .context("writing split non-Rust element")?;
            }
            Some(ActiveNonRustSuite::PytestCases(split)) => {
                split.handle_start(element, before, workspace);
            }
        },
        Event::Empty(element) => match active_suite.as_mut() {
            None if element.local_name().as_ref() == b"testsuite" => {
                let pkg = suite_package_owner(element, workspace);
                let acc = by_pkg.entry(pkg).or_default();
                acc.record_suite_attrs(element);
                Writer::new(&mut acc.suites_xml)
                    .write_event(Event::Empty(element.to_owned()))
                    .context("writing empty non-Rust <testsuite>")?;
            }
            None => {}
            Some(ActiveNonRustSuite::Whole { pkg, .. }) => {
                let acc = by_pkg
                    .get_mut(pkg)
                    .expect("invariant: active suite package exists");
                Writer::new(&mut acc.suites_xml)
                    .write_event(Event::Empty(element.to_owned()))
                    .context("writing split non-Rust empty element")?;
            }
            Some(ActiveNonRustSuite::PytestCases(split)) => {
                split.handle_empty(element, before, after, workspace);
            }
        },
        Event::End(element) => {
            let mut finished_pytest = None;
            let mut close_whole = false;
            match active_suite.as_mut() {
                Some(ActiveNonRustSuite::Whole { pkg, depth }) => {
                    let acc = by_pkg
                        .get_mut(pkg)
                        .expect("invariant: active suite package exists");
                    Writer::new(&mut acc.suites_xml)
                        .write_event(Event::End(element.to_owned()))
                        .context("writing split non-Rust end element")?;
                    *depth -= 1;
                    if *depth == 0 {
                        acc.suites_xml.push(b'\n');
                        close_whole = true;
                    }
                }
                Some(ActiveNonRustSuite::PytestCases(split)) => {
                    if split.handle_end(after) {
                        finished_pytest = active_suite.take();
                    }
                }
                None => {}
            }
            if close_whole {
                *active_suite = None;
            }
            if let Some(ActiveNonRustSuite::PytestCases(split)) = finished_pytest {
                split.flush_into(input_bytes, by_pkg)?;
            }
        }
        other => {
            if let Some(ActiveNonRustSuite::Whole { pkg, .. }) = active_suite.as_ref() {
                let acc = by_pkg
                    .get_mut(pkg)
                    .expect("invariant: active suite package exists");
                Writer::new(&mut acc.suites_xml)
                    .write_event(other.borrow())
                    .context("writing split non-Rust content event")?;
            }
        }
    }
    Ok(())
}

fn finalize_non_rust_split(
    runner: Runner,
    input_cases: &[junit::TestCaseOutcome],
    (input_suite_failures, input_suite_errors): (usize, usize),
    by_pkg: BTreeMap<Option<String>, NonRustSplitAcc>,
) -> Result<BTreeMap<Option<String>, String>> {
    let mut out = BTreeMap::new();
    let mut split_total = 0_usize;
    let mut split_suite_failures = 0_usize;
    let mut split_suite_errors = 0_usize;
    let mut split_outcomes: BTreeMap<(String, String, Ending), usize> = BTreeMap::new();
    for (pkg, acc) in by_pkg {
        let xml = wrap_testsuites_xml(acc.tests, acc.failures, acc.errors, &acc.suites_xml)?;
        let cases = junit::test_case_outcomes(runner.name(), &xml)?;
        let (f, e) = junit::suite_failure_error_totals(&xml)?;
        split_suite_failures += f;
        split_suite_errors += e;
        split_total += cases.len();
        for case in cases {
            *split_outcomes
                .entry((case.test, case.suite, case.ending))
                .or_insert(0) += 1;
        }
        out.insert(pkg, xml);
    }
    let mut input_outcomes: BTreeMap<(String, String, Ending), usize> = BTreeMap::new();
    for case in input_cases {
        *input_outcomes
            .entry((case.test.clone(), case.suite.clone(), case.ending))
            .or_insert(0) += 1;
    }
    ensure!(
        split_total == input_cases.len() && split_outcomes == input_outcomes,
        "split {} JUnit XML lost/duplicated or altered test cases: input={}, split={split_total}",
        runner.name(),
        input_cases.len()
    );
    ensure!(
        split_suite_failures == input_suite_failures && split_suite_errors == input_suite_errors,
        "split {} JUnit XML altered suite-level failure/error totals: input=({input_suite_failures}/{input_suite_errors}), split=({split_suite_failures}/{split_suite_errors})",
        runner.name()
    );
    Ok(out)
}

enum ActiveNonRustSuite {
    Whole { pkg: Option<String>, depth: usize },
    PytestCases(PytestSuiteSplit),
}

struct ActivePytestCase {
    pkg: Option<String>,
    start_byte: usize,
    depth: usize,
    has_failure: bool,
    has_error: bool,
    has_skipped: bool,
}

#[derive(Default)]
struct PytestPkgAcc {
    tests: usize,
    failures: usize,
    errors: usize,
    skipped: usize,
    case_ranges: Vec<(usize, usize)>,
}

struct PytestSuiteSplit {
    suite_name: String,
    suite_start_byte: usize,
    suite_end_byte: usize,
    suite_tests: usize,
    suite_failures: usize,
    suite_errors: usize,
    suite_depth: usize,
    active_case: Option<ActivePytestCase>,
    by_pkg: BTreeMap<Option<String>, PytestPkgAcc>,
}

impl PytestSuiteSplit {
    fn new(element: &BytesStart<'_>, start_byte: usize) -> Self {
        let suite_name = element_attr(element, b"name").unwrap_or_else(|| "pytest".to_owned());
        let suite_tests = element_attr(element, b"tests")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let suite_failures = element_attr(element, b"failures")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let suite_errors = element_attr(element, b"errors")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        Self {
            suite_name,
            suite_start_byte: start_byte,
            suite_end_byte: start_byte,
            suite_tests,
            suite_failures,
            suite_errors,
            suite_depth: 1,
            active_case: None,
            by_pkg: BTreeMap::new(),
        }
    }

    fn handle_start(
        &mut self,
        element: &BytesStart<'_>,
        before: usize,
        workspace: &WorkspaceMembers,
    ) {
        if let Some(case) = self.active_case.as_mut() {
            case.depth += 1;
            match element.local_name().as_ref() {
                b"failure" => case.has_failure = true,
                b"error" => case.has_error = true,
                b"skipped" => case.has_skipped = true,
                _ => {}
            }
        } else if self.suite_depth == 1 && element.local_name().as_ref() == b"testcase" {
            let pkg = pytest_testcase_package_owner(element, workspace);
            self.active_case = Some(ActivePytestCase {
                pkg,
                start_byte: before,
                depth: 1,
                has_failure: false,
                has_error: false,
                has_skipped: false,
            });
        }
        self.suite_depth += 1;
    }

    fn handle_empty(
        &mut self,
        element: &BytesStart<'_>,
        before: usize,
        after: usize,
        workspace: &WorkspaceMembers,
    ) {
        if let Some(case) = self.active_case.as_mut() {
            match element.local_name().as_ref() {
                b"failure" => case.has_failure = true,
                b"error" => case.has_error = true,
                b"skipped" => case.has_skipped = true,
                _ => {}
            }
        } else if self.suite_depth == 1 && element.local_name().as_ref() == b"testcase" {
            let pkg = pytest_testcase_package_owner(element, workspace);
            let acc = self.by_pkg.entry(pkg).or_default();
            acc.tests += 1;
            acc.case_ranges.push((before, after));
        }
    }

    /// Returns `true` when the closing `</testsuite>` tag was consumed.
    fn handle_end(&mut self, after: usize) -> bool {
        self.suite_depth = self.suite_depth.saturating_sub(1);
        if let Some(case) = self.active_case.as_mut() {
            case.depth = case.depth.saturating_sub(1);
            if case.depth == 0
                && let Some(done) = self.active_case.take()
            {
                let acc = self.by_pkg.entry(done.pkg).or_default();
                acc.tests += 1;
                if done.has_failure {
                    acc.failures += 1;
                }
                if done.has_error {
                    acc.errors += 1;
                }
                if done.has_skipped && !done.has_failure && !done.has_error {
                    acc.skipped += 1;
                }
                acc.case_ranges.push((done.start_byte, after));
            }
        }
        if self.suite_depth == 0 {
            self.suite_end_byte = after;
            return true;
        }
        false
    }

    fn flush_into(
        self,
        input_bytes: &[u8],
        out: &mut BTreeMap<Option<String>, NonRustSplitAcc>,
    ) -> Result<()> {
        if self.by_pkg.is_empty() {
            if self.suite_errors > 0 || self.suite_failures > 0 {
                let dest = out.entry(None).or_default();
                dest.tests += self.suite_tests;
                dest.failures += self.suite_failures;
                dest.errors += self.suite_errors;
                dest.suites_xml
                    .extend_from_slice(&input_bytes[self.suite_start_byte..self.suite_end_byte]);
                dest.suites_xml.push(b'\n');
            }
            return Ok(());
        }
        let attributed_failures: usize = self.by_pkg.values().map(|acc| acc.failures).sum();
        let attributed_errors: usize = self.by_pkg.values().map(|acc| acc.errors).sum();
        ensure!(
            self.suite_failures <= attributed_failures && self.suite_errors <= attributed_errors,
            "refusing to split mixed pytest testsuite `{}`: suite-level failures/errors ({}/{}) exceed attributed testcase counts ({attributed_failures}/{attributed_errors})",
            self.suite_name,
            self.suite_failures,
            self.suite_errors
        );
        for (pkg, pkg_acc) in self.by_pkg {
            let dest = out.entry(pkg).or_default();
            dest.tests += pkg_acc.tests;
            dest.failures += pkg_acc.failures;
            dest.errors += pkg_acc.errors;
            let mut suite_el = BytesStart::new("testsuite");
            let t = pkg_acc.tests.to_string();
            let f = pkg_acc.failures.to_string();
            let e = pkg_acc.errors.to_string();
            let s = pkg_acc.skipped.to_string();
            suite_el.push_attribute(("name", self.suite_name.as_str()));
            suite_el.push_attribute(("tests", t.as_str()));
            suite_el.push_attribute(("failures", f.as_str()));
            suite_el.push_attribute(("errors", e.as_str()));
            suite_el.push_attribute(("skipped", s.as_str()));
            Writer::new(&mut dest.suites_xml)
                .write_event(Event::Start(suite_el))
                .context("writing split pytest <testsuite>")?;
            dest.suites_xml.push(b'\n');
            for (start, end) in pkg_acc.case_ranges {
                dest.suites_xml.extend_from_slice(&input_bytes[start..end]);
                dest.suites_xml.push(b'\n');
            }
            Writer::new(&mut dest.suites_xml)
                .write_event(Event::End(BytesEnd::new("testsuite")))
                .context("writing split pytest </testsuite>")?;
            dest.suites_xml.push(b'\n');
        }
        Ok(())
    }
}

fn element_attr(element: &BytesStart<'_>, attr_name: &[u8]) -> Option<String> {
    for attr in element.attributes().flatten() {
        if attr.key.as_ref() == attr_name
            && let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
        {
            return Some(val.into_owned());
        }
    }
    None
}

fn pytest_testcase_package_owner(
    element: &BytesStart<'_>,
    workspace: &WorkspaceMembers,
) -> Option<String> {
    if let Some(classname) = element_attr(element, b"classname")
        && !classname.trim().is_empty()
    {
        let file_path = junit::pytest_module_file_path(classname.trim()).replace('\\', "/");
        if let Some(owner) = workspace.owner(&file_path) {
            return Some(strip_runner_prefix(&owner).to_owned());
        }
    }
    if let Some(file) = element_attr(element, b"file")
        && !file.trim().is_empty()
    {
        let normalized = file.trim().replace('\\', "/");
        let file_path = normalized.trim_start_matches("./");
        if let Some(owner) = workspace.owner(file_path) {
            return Some(strip_runner_prefix(&owner).to_owned());
        }
    }
    if let Some(name) = element_attr(element, b"name")
        && !name.trim().is_empty()
    {
        let trimmed = name.trim();
        let file_path = if trimmed.contains('/') || trimmed.contains('\\') {
            trimmed
                .replace('\\', "/")
                .trim_start_matches("./")
                .to_owned()
        } else {
            junit::pytest_module_file_path(trimmed).replace('\\', "/")
        };
        if let Some(owner) = workspace.owner(&file_path) {
            return Some(strip_runner_prefix(&owner).to_owned());
        }
    }
    None
}

#[derive(Default)]
struct NonRustSplitAcc {
    tests: usize,
    failures: usize,
    errors: usize,
    suites_xml: Vec<u8>,
}

impl NonRustSplitAcc {
    fn record_suite_attrs(&mut self, element: &BytesStart<'_>) {
        for attr in element.attributes().flatten() {
            let key = attr.key.as_ref();
            let val = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .ok();
            let Some(val) = val else {
                continue;
            };
            match key {
                b"tests" => self.tests += val.parse::<usize>().unwrap_or(0),
                b"failures" => self.failures += val.parse::<usize>().unwrap_or(0),
                b"errors" => self.errors += val.parse::<usize>().unwrap_or(0),
                _ => {}
            }
        }
    }
}

fn suite_package_owner(element: &BytesStart<'_>, workspace: &WorkspaceMembers) -> Option<String> {
    for attr_name in [b"file".as_slice(), b"name".as_slice()] {
        for attr in element.attributes().flatten() {
            if attr.key.as_ref() == attr_name
                && let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
            {
                let norm = val.replace('\\', "/");
                if let Some(owner) = workspace.owner(&norm) {
                    return Some(strip_runner_prefix(&owner).to_owned());
                }
            }
        }
    }
    None
}

fn wrap_testsuites_xml(
    tests: usize,
    failures: usize,
    errors: usize,
    inner: &[u8],
) -> Result<String> {
    let mut out = Vec::with_capacity(inner.len() + 128);
    out.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let mut root = BytesStart::new("testsuites");
    let t = tests.to_string();
    let f = failures.to_string();
    let e = errors.to_string();
    root.push_attribute(("tests", t.as_str()));
    root.push_attribute(("failures", f.as_str()));
    root.push_attribute(("errors", e.as_str()));
    Writer::new(&mut out)
        .write_event(Event::Start(root))
        .context("writing <testsuites> start")?;
    if !inner.is_empty() {
        out.push(b'\n');
        out.extend_from_slice(inner);
    }
    Writer::new(&mut out)
        .write_event(Event::End(BytesEnd::new("testsuites")))
        .context("writing <testsuites> end")?;
    out.push(b'\n');
    String::from_utf8(out).context("encoding split non-Rust JUnit XML")
}

/// Stages a verified green single-runner `manifest.json` + `<runner>.xml`
/// directory ready for [`SubblockStore::record`].
pub(super) fn stage_single_runner_evidence(
    dest_dir: &Path,
    step: &str,
    chunk: &str,
    runner: &str,
    xml_text: &str,
) -> Result<()> {
    stage_single_runner_evidence_with_status(dest_dir, step, chunk, runner, xml_text, 0)
}

/// Stages a single-runner `manifest.json` + `<runner>.xml` directory with an
/// explicit `exit_status` (used when preserving sibling crates/packages during
/// isolated `t2-suite` retries).
pub(super) fn stage_single_runner_evidence_with_status(
    dest_dir: &Path,
    step: &str,
    chunk: &str,
    runner: &str,
    xml_text: &str,
    exit_status: i32,
) -> Result<()> {
    std::fs::create_dir_all(dest_dir)
        .with_context(|| format!("creating {}", dest_dir.display()))?;
    let xml_name = format!("{runner}.xml");
    std::fs::write(dest_dir.join(&xml_name), xml_text)
        .with_context(|| format!("writing {}", dest_dir.join(&xml_name).display()))?;
    let manifest = EvidenceManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        invocation_id: format!("l1-{step}-{chunk}"),
        step: step.to_owned(),
        chunk: Some(chunk.to_owned()),
        exit_status,
        runners: vec![RunnerEvidence {
            runner: runner.to_owned(),
            exit_status,
            junit_paths: vec![xml_name],
        }],
        phases: Vec::new(),
        non_test_failures: Vec::new(),
    };
    let json = serde_json::to_string_pretty(&manifest).context("serializing manifest.json")?;
    std::fs::write(dest_dir.join(MANIFEST_FILE), format!("{json}\n"))
        .with_context(|| format!("writing {}", dest_dir.join(MANIFEST_FILE).display()))?;
    Ok(())
}

fn empty_junit_xml() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites tests=\"0\" failures=\"0\" errors=\"0\" time=\"0.000\"></testsuites>\n".to_owned()
}

fn render_stress_summary_xml(selected_tests: &[(u32, String)]) -> String {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let total: usize = selected_tests
        .iter()
        .map(|(count, _)| usize::try_from(*count).unwrap_or(1))
        .sum();
    let _ = writeln!(
        xml,
        "<testsuites tests=\"{total}\" failures=\"0\" errors=\"0\">"
    );
    let _ = writeln!(
        xml,
        "  <testsuite name=\"stress\" tests=\"{total}\" failures=\"0\" errors=\"0\">"
    );
    for (count, test_id) in selected_tests {
        let escaped = escape_xml_attr(test_id);
        for iter in 1..=*count {
            let _ = writeln!(
                xml,
                "    <testcase classname=\"stress\" name=\"{escaped} (iter {iter})\" time=\"0.001\"/>"
            );
        }
    }
    xml.push_str("  </testsuite>\n</testsuites>\n");
    xml
}

fn escape_xml_attr(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn partition_test_records_by_crate(dir: &Path) -> BTreeMap<String, Vec<PathBuf>> {
    let mut out: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(first_line) = raw.lines().next() else {
            continue;
        };
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(first_line)
            && let Some(test) = val.get("test").and_then(|v| v.as_str())
        {
            let binary = test.split_whitespace().next().unwrap_or(test);
            let krate = binary.split("::").next().unwrap_or(binary);
            if !krate.is_empty() {
                out.entry(krate.to_owned()).or_default().push(path);
            }
        }
    }
    out
}

fn stage_non_rust_docs_counts(
    stage_root: &Path,
    runner: Runner,
    package: Option<&str>,
    docs_counts_dir: &Path,
) -> Result<Option<PathBuf>> {
    let Some(pkg) = package else {
        return Ok(None);
    };
    let file_name = match (runner, pkg) {
        (Runner::Vitest, "sdks/typescript/collie") => "vitest-collie.json",
        (Runner::Vitest, "sdks/typescript/foxhound") => "vitest-foxhound.json",
        (Runner::Pytest, "sdks/python/collie") => "pytest-collie.json",
        (Runner::Pytest, "sdks/python/foxhound") => "pytest-foxhound.json",
        _ => return Ok(None),
    };
    let src = docs_counts_dir.join(file_name);
    if !src.is_file() {
        return Ok(None);
    }
    let dest = stage_root.join("docs-samples-counts");
    std::fs::create_dir_all(&dest)?;
    std::fs::copy(&src, dest.join(file_name))?;
    Ok(Some(dest))
}

fn read_docs_samples_count(path: &Path) -> Option<usize> {
    let raw = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    val.get("count")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
}

fn collect_repeat_junit_xmls(target_junit_dir: &Path) -> Vec<(Runner, PathBuf)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(target_junit_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir()
            || !dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("repeat-"))
        {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
            {
                continue;
            }
            let runner = if name.starts_with("nextest") {
                Runner::Nextest
            } else if name.starts_with("vitest") {
                Runner::Vitest
            } else if name.starts_with("playwright") {
                Runner::Playwright
            } else if name.starts_with("pytest") {
                Runner::Pytest
            } else {
                continue;
            };
            out.push((runner, path));
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

fn resolve_target_dir(root: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| root.join("target"), PathBuf::from)
}

/// Computes `GOODFETCH_ORDER_SEED` matching `ci/order-seed.sh` exactly:
/// explicit env value if set, else the first 16 hex chars of `HEAD^{tree}`
/// formatted as an unsigned 64-bit decimal integer.
pub(super) fn resolve_order_seed(explicit: Option<&str>, tree: &str) -> String {
    if let Some(seed) = explicit.filter(|s| !s.trim().is_empty()) {
        return seed.trim().to_owned();
    }
    let prefix = tree.get(..16).unwrap_or(tree);
    let parsed = u64::from_str_radix(prefix, 16).unwrap_or(0);
    parsed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn resolve_order_seed_matches_explicit_override_or_unsigned_tree_prefix() {
        assert_eq!(
            resolve_order_seed(Some("4242"), "ffffffffffffffff000000000000000000000000"),
            "4242"
        );
        assert_eq!(
            resolve_order_seed(None, "0000000000000010abcdef1234567890abcdef12"),
            "16"
        );
        assert_eq!(
            resolve_order_seed(Some("  "), "ffffffffffffffff000000000000000000000000"),
            u64::MAX.to_string()
        );
    }

    #[test]
    fn reused_timestamps_collapses_step_and_per_member_to_minimum() {
        let mut ts = ReusedTimestamps::default();
        assert!(ts.is_empty());
        ts.record_step(1_700_000_500);
        ts.record_step(1_700_000_100);
        ts.record_member("crate-a", 1_700_000_900);
        ts.record_member("crate-a", 1_700_000_200);
        ts.record_member("crate-b", 1_700_000_300);

        let args = ts.to_record_args();
        assert_eq!(
            args,
            vec![
                "--reused-subblock-at",
                "1700000100",
                "--member-reused-at",
                "crate-a=1700000200",
                "--member-reused-at",
                "crate-b=1700000300",
            ]
        );
    }

    #[test]
    fn partition_test_records_by_crate_extracts_crate_from_first_json_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rec-1.jsonl"),
            "{\"test\":\"goodfetch-engine::it net::ok\"}\n{\"line\":1}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("rec-2.jsonl"),
            "{\"test\":\"goodfetch-collie cli::help\"}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("bad.jsonl"), "not-json\n").unwrap();

        let partitioned = partition_test_records_by_crate(dir.path());
        assert_eq!(partitioned["goodfetch-engine"].len(), 1);
        assert_eq!(partitioned["goodfetch-collie"].len(), 1);
        assert_eq!(partitioned.len(), 2);
    }

    #[test]
    fn select_isolated_new_failures_enforces_bounds_known_failures_and_single_retry_cap() {
        let known = crate::known_failures::parse(
            r#"
[[failure]]
runner = "nextest"
id = "crate-a::unit known_red"
issue = 4371
recorded_at = "2026-12-03"
reason = "pre-existing tracked failure"

[[failure]]
runner = "vitest"
id = "crate-a::unit t1"
issue = 4371
recorded_at = "2026-12-03"
reason = "different runner must not exclude nextest"
"#,
        )
        .unwrap();

        // 0 failures (e.g. compile/crash) -> no retry.
        assert_eq!(
            select_isolated_new_failures(JournalRunner::Nextest, &[], &known, false),
            None
        );

        // Known-only failure -> no retry (ratchet already waives it).
        assert_eq!(
            select_isolated_new_failures(
                JournalRunner::Nextest,
                &["crate-a::unit known_red".to_owned()],
                &known,
                false,
            ),
            None
        );

        // 1..=2 new failures (ignoring known failures and deduplicating) -> eligible.
        assert_eq!(
            select_isolated_new_failures(
                JournalRunner::Nextest,
                &[
                    "crate-a::unit t1".to_owned(),
                    "crate-a::unit known_red".to_owned(),
                    "crate-a::unit t1".to_owned(),
                ],
                &known,
                false,
            ),
            Some(vec!["crate-a::unit t1".to_owned()])
        );
        assert_eq!(
            select_isolated_new_failures(
                JournalRunner::Nextest,
                &[
                    "crate-a::unit t2".to_owned(),
                    "crate-a::unit t1".to_owned(),
                    "crate-a::unit known_red".to_owned(),
                ],
                &known,
                false,
            ),
            Some(vec![
                "crate-a::unit t1".to_owned(),
                "crate-a::unit t2".to_owned(),
            ])
        );

        // 3 new failures -> exceeds cap (2), fails immediately with no retry.
        assert_eq!(
            select_isolated_new_failures(
                JournalRunner::Nextest,
                &[
                    "crate-a::unit t1".to_owned(),
                    "crate-a::unit t2".to_owned(),
                    "crate-a::unit t3".to_owned(),
                ],
                &known,
                false,
            ),
            None
        );

        // Prior in-run retry already spent -> never retry more than 1x.
        assert_eq!(
            select_isolated_new_failures(
                JournalRunner::Nextest,
                &["crate-a::unit t1".to_owned()],
                &known,
                true,
            ),
            None
        );
    }

    fn make_pytest_split_fixture_workspace() -> (tempfile::TempDir, WorkspaceMembers) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |rel: &str, body: &str| {
            let p = root.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, body).unwrap();
        };
        write(
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/stub\"]\n",
        );
        write(
            "crates/stub/Cargo.toml",
            "[package]\nname = \"stub\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write("crates/stub/src/lib.rs", "");
        write(
            "pnpm-workspace.yaml",
            "packages:\n  - 'adapters/collie/langchain'\n",
        );
        write(
            "adapters/collie/langchain/package.json",
            r#"{"name":"@goodfetch/collie-langchain","version":"0.0.0"}"#,
        );
        write(
            "pyproject.toml",
            concat!(
                "[tool.uv.workspace]\nmembers = [\n",
                "  \"test-support/python\",\n",
                "  \"sdks/python/collie\",\n",
                "  \"sdks/python/collie-client\",\n",
                "  \"adapters/collie/langchain\",\n",
                "]\n",
            ),
        );
        for (folder, name) in [
            ("test-support/python", "goodfetch-test-support"),
            ("sdks/python/collie", "goodfetch-collie"),
            ("sdks/python/collie-client", "goodfetch-collie-client"),
            ("adapters/collie/langchain", "goodfetch-collie-langchain"),
        ] {
            write(
                &format!("{folder}/pyproject.toml"),
                &format!("[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            );
        }
        let workspace = WorkspaceMembers::read(std::ffi::OsStr::new("cargo"), root).unwrap();
        (dir, workspace)
    }

    #[test]
    fn split_non_rust_junit_by_package_splits_single_pytest_suite_by_testcase_owner() {
        let (_dir, workspace) = make_pytest_split_fixture_workspace();

        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites name="pytest tests">
  <testsuite name="pytest" errors="1" failures="1" skipped="1" tests="6" time="1.234">
    <testcase classname="test-support.python.tests.unit.test_play_script" name="test_play" time="0.010" />
    <testcase classname="sdks.python.collie-client.tests.test_rpc.TestRpc.TestNested" name="test_call[a]" time="0.020">
      <skipped type="pytest.skip" message="env skipped">skipped body</skipped>
      <system-out>stdout line &amp; escaped</system-out>
    </testcase>
    <testcase classname="sdks.python.collie.tests.integration.test_browser_setup.TestBrowserSetupOnProvingGround" name="test_setup@group1" time="0.100">
      <failure message="boom">traceback</failure>
    </testcase>
    <testcase classname="adapters.collie.langchain.tests.test_tools" name="test_tool" time="0.050">
      <properties><property name="k" value="v" /></properties>
    </testcase>
    <testcase classname="adapters.collie.langchain.tests.test_tools" name="test_err" time="0.060">
      <error message="err">error body</error>
    </testcase>
    <testcase classname="adapters.foxhound.llamaindex.tests.test_reader" name="test_unowned" time="0.030" />
  </testsuite>
</testsuites>
"#;

        let split = split_non_rust_junit_by_package(Runner::Pytest, xml, &workspace).unwrap();

        let expected_counts: BTreeMap<Option<String>, usize> = BTreeMap::from([
            (Some("test-support/python".to_owned()), 1),
            (Some("sdks/python/collie-client".to_owned()), 1),
            (Some("sdks/python/collie".to_owned()), 1),
            (Some("adapters/collie/langchain".to_owned()), 2),
            (None, 1),
        ]);
        let actual_counts: BTreeMap<Option<String>, usize> = split
            .iter()
            .map(|(pkg, pkg_xml)| {
                let cases = junit::test_case_outcomes("pytest", pkg_xml).unwrap();
                (pkg.clone(), cases.len())
            })
            .collect();
        assert_eq!(actual_counts, expected_counts);

        // Verify exact identity + ending + suite parity across all split XMLs.
        let mut input_outcomes: Vec<(String, String, Ending)> =
            junit::test_case_outcomes("pytest", xml)
                .unwrap()
                .into_iter()
                .map(|c| (c.test, c.suite, c.ending))
                .collect();
        input_outcomes.sort();

        let mut split_outcomes: Vec<(String, String, Ending)> = split
            .values()
            .flat_map(|pkg_xml| junit::test_case_outcomes("pytest", pkg_xml).unwrap())
            .map(|c| (c.test, c.suite, c.ending))
            .collect();
        split_outcomes.sort();
        assert_eq!(split_outcomes, input_outcomes);

        // Verify skipped/failure/error counts are preserved on each split <testsuite>.
        let client_xml = &split[&Some("sdks/python/collie-client".to_owned())];
        assert!(
            client_xml.contains(r#"skipped="1""#),
            "expected skipped=1 in client xml:\n{client_xml}"
        );
        assert!(
            client_xml.contains("stdout line &amp; escaped"),
            "expected escaped XML text preserved:\n{client_xml}"
        );
        let collie_xml = &split[&Some("sdks/python/collie".to_owned())];
        assert!(
            collie_xml.contains(r#"failures="1""#),
            "expected failures=1 in collie xml:\n{collie_xml}"
        );
        let lc_xml = &split[&Some("adapters/collie/langchain".to_owned())];
        assert!(
            lc_xml.contains(r#"errors="1""#) && lc_xml.contains(r#"tests="2""#),
            "expected tests=2 errors=1 in langchain xml:\n{lc_xml}"
        );
    }

    #[test]
    fn parse_smoke_selection_fails_closed_on_unmapped_unowned_and_dual_manifest_args() {
        let (_dir, workspace) = make_pytest_split_fixture_workspace();

        // Real smoke selection lines: filtersets / tag filters / `-m` expressions
        // cannot be mapped to one concrete workspace member and must fail closed
        // to the full runner ecosystem (preserving `ts:`/`pytest:` prefixes) +
        // `:unowned` for non-Rust runners.
        let real_selection = concat!(
            "nextest\t--filterset=test(/(^|::)journeys::j001::cli$/) | test(/(^|::)journeys::j002::sdk_rust$/)\n",
            "vitest\t--tags-filter=(J-002 && sdk-typescript)\n",
            "vitest\tadapters/collie/langchain/tests/J-002.test.ts\n",
            "pytest\t-m\n",
            "pytest\tjourney(id=\"J-002\", surface=\"sdk-python\")\n",
        );
        let grouped = parse_smoke_selection_by_runner(real_selection, &workspace);

        let (_, nextest_owners) = grouped.get(&Runner::Nextest).expect("nextest group");
        assert!(
            nextest_owners.contains("stub"),
            "unmapped nextest filterset must include all workspace crates: {nextest_owners:?}"
        );

        let (_, vitest_owners) = grouped.get(&Runner::Vitest).expect("vitest group");
        assert!(
            vitest_owners.contains("ts:adapters/collie/langchain"),
            "vitest owners must preserve ts: prefix on dual-manifest member: {vitest_owners:?}"
        );
        assert!(
            vitest_owners.contains(crate::affected::UNOWNED),
            "unmapped vitest --tags-filter must include :unowned: {vitest_owners:?}"
        );

        let (_, pytest_owners) = grouped.get(&Runner::Pytest).expect("pytest group");
        assert!(
            pytest_owners.contains("pytest:adapters/collie/langchain"),
            "unmapped pytest -m must include dual-manifest python member with pytest: prefix: {pytest_owners:?}"
        );
        assert!(
            pytest_owners.contains("sdks/python/collie"),
            "unmapped pytest -m must include all python workspace members: {pytest_owners:?}"
        );
        assert!(
            pytest_owners.contains(crate::affected::UNOWNED),
            "unmapped pytest -m must include :unowned: {pytest_owners:?}"
        );

        // Concrete owned dual-manifest python file keeps its `pytest:` prefix and
        // stays narrowed (no `:unowned` widening needed).
        let owned_dual_py = "pytest\tadapters/collie/langchain/tests/test_j002.py\n";
        let grouped_owned = parse_smoke_selection_by_runner(owned_dual_py, &workspace);
        let (_, py_owned) = grouped_owned.get(&Runner::Pytest).expect("pytest owned");
        assert_eq!(
            py_owned,
            &BTreeSet::from(["pytest:adapters/collie/langchain".to_owned()]),
            "concrete dual-manifest python path must keep pytest: prefix"
        );

        // Unowned journey file (`tests/journeys/test_j081.py`) must fail closed
        // to full python ecosystem + `:unowned`.
        let unowned_py = "pytest\ttests/journeys/test_j081.py\n";
        let grouped_unowned = parse_smoke_selection_by_runner(unowned_py, &workspace);
        let (_, py_unowned) = grouped_unowned
            .get(&Runner::Pytest)
            .expect("pytest unowned");
        assert!(
            py_unowned.contains(crate::affected::UNOWNED)
                && py_unowned.contains("sdks/python/collie")
                && py_unowned.contains("pytest:adapters/collie/langchain"),
            "unowned python journey file must fail closed to full python ecosystem + :unowned: {py_unowned:?}"
        );
    }

    #[test]
    fn fail_to_pass_blocks_cross_granularity_nextest_crate_and_binary() {
        let dir = tempfile::tempdir().unwrap();
        let records = dir.path().join("records");
        std::fs::create_dir_all(&records).unwrap();
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        journal::append_resume_audit(
            &records,
            &key,
            &[
                journal::ResumeAuditEntry {
                    at: 100,
                    head: head.to_owned(),
                    host: "host-a".to_owned(),
                    step: "t2-suite".to_owned(),
                    subblock_id: "nextest:xtask".to_owned(),
                    runner: JournalRunner::Nextest,
                    content_key: "2222222222222222222222222222222222222222222222222222222222222222"
                        .to_owned(),
                    test_id: "xtask::it_gate test_flake".to_owned(),
                    prev_attempt: 1,
                    curr_attempt: 2,
                },
                journal::ResumeAuditEntry {
                    at: 101,
                    head: head.to_owned(),
                    host: "host-a".to_owned(),
                    step: "t2-suite".to_owned(),
                    subblock_id: "nextest:goodfetch-kennel::it_alpha".to_owned(),
                    runner: JournalRunner::Nextest,
                    content_key: "3333333333333333333333333333333333333333333333333333333333333333"
                        .to_owned(),
                    test_id: "goodfetch-kennel::it_alpha test_flake".to_owned(),
                    prev_attempt: 1,
                    curr_attempt: 2,
                },
            ],
        )
        .unwrap();

        let entries = journal::read_resume_audit(&records, &key).unwrap();
        let bin_id = SubblockId::parse("nextest:xtask::it_gate").unwrap();
        let bin_key =
            ContentKey::parse("1111111111111111111111111111111111111111111111111111111111111111")
                .unwrap();
        assert!(
            audit_entries_block_subblock(&entries, head, "t2-suite", &bin_id, &bin_key),
            "crate-level FAIL->PASS audit for nextest:xtask must block binary-level nextest:xtask::it_gate"
        );

        let kennel_crate = SubblockId::parse("nextest:goodfetch-kennel").unwrap();
        assert!(
            audit_entries_block_subblock(&entries, head, "t2-suite", &kennel_crate, &bin_key),
            "binary-level FAIL->PASS audit must block crate-level nextest:goodfetch-kennel"
        );

        let kennel_other_bin = SubblockId::parse("nextest:goodfetch-kennel::it_beta").unwrap();
        assert!(
            !audit_entries_block_subblock(&entries, head, "t2-suite", &kennel_other_bin, &bin_key),
            "unrelated binary of same crate must not be blocked by a different binary's flake"
        );

        let other_crate = SubblockId::parse("nextest:goodfetch-engine::it_gate").unwrap();
        assert!(
            !audit_entries_block_subblock(&entries, head, "t2-suite", &other_crate, &bin_key),
            "unrelated crate must not be blocked"
        );
    }

    #[test]
    fn unowned_sentinel_matches_both_forms_and_skips_single_package_shortcut() {
        assert!(is_unowned_sentinel(crate::affected::UNOWNED));
        assert!(is_unowned_sentinel(":unowned"));
        assert!(is_unowned_sentinel("::unowned"));
        assert!(!is_unowned_sentinel("sdks/ts/collie"));
        assert!(!is_unowned_sentinel("unowned"));

        assert_eq!(
            single_concrete_non_rust_package(Some(&[":unowned".to_owned()])),
            None
        );
        assert_eq!(
            single_concrete_non_rust_package(Some(&["::unowned".to_owned()])),
            None
        );
        assert_eq!(
            single_concrete_non_rust_package(Some(&["ts:adapters/collie/langchain".to_owned()])),
            Some("adapters/collie/langchain".to_owned())
        );
        assert_eq!(
            single_concrete_non_rust_package(Some(&[
                "sdks/ts/collie".to_owned(),
                ":unowned".to_owned(),
            ])),
            None
        );
        assert_eq!(single_concrete_non_rust_package(None), None);
    }

    #[test]
    fn insert_unique_xml_marks_duplicate_keys_without_overwriting() {
        let mut by_crate = BTreeMap::new();
        let mut dupes = BTreeSet::new();

        insert_unique_xml(
            &mut by_crate,
            &mut dupes,
            "crate-a".to_owned(),
            "<first/>".to_owned(),
        );
        insert_unique_xml(
            &mut by_crate,
            &mut dupes,
            "crate-b".to_owned(),
            "<only/>".to_owned(),
        );
        insert_unique_xml(
            &mut by_crate,
            &mut dupes,
            "crate-a".to_owned(),
            "<second/>".to_owned(),
        );

        assert!(dupes.contains("crate-a"));
        assert!(!dupes.contains("crate-b"));
        assert_eq!(by_crate["crate-a"], "<first/>");
        assert_eq!(by_crate["crate-b"], "<only/>");
    }

    #[test]
    fn parse_stress_selection_preserves_unowned_sentinel_and_dual_manifest_prefixes() {
        let (_dir, workspace) = make_pytest_split_fixture_workspace();
        let selection = concat!(
            "3\tvitest\tadapters/collie/langchain/tests/foo.test.ts > suite > test\n",
            "3\tpytest\tadapters/collie/langchain/tests/test_bar.py::test_bar\n",
            "2\tpytest\tsdks/python/collie/tests/test_ok.py::test_ok\n",
            "2\tvitest\ttests/unowned_helper.test.ts > suite > test\n",
            "2\tpytest\ttests/test_unowned.py::test_x\n",
            "2\tplaywright\ttests/unowned.spec.ts > suite > test\n",
        );
        let grouped = parse_stress_selection_by_group(selection, &workspace);

        assert!(
            grouped.contains_key(&(Runner::Vitest, "ts:adapters/collie/langchain".to_owned())),
            "vitest dual-manifest owner must preserve ts: prefix: {grouped:?}"
        );
        assert!(
            grouped.contains_key(&(
                Runner::Pytest,
                "pytest:adapters/collie/langchain".to_owned()
            )),
            "pytest dual-manifest owner must preserve pytest: prefix: {grouped:?}"
        );
        assert!(
            grouped.contains_key(&(Runner::Pytest, "sdks/python/collie".to_owned())),
            "single-manifest owner must remain bare: {grouped:?}"
        );
        for runner in [Runner::Vitest, Runner::Pytest, Runner::Playwright] {
            assert!(
                grouped.contains_key(&(runner, crate::affected::UNOWNED.to_owned())),
                "{runner:?} unowned stress tests must use affected::UNOWNED (`:unowned`): {grouped:?}"
            );
            assert!(
                !grouped.contains_key(&(runner, "unowned".to_owned())),
                "{runner:?} must never use bare `unowned`: {grouped:?}"
            );
        }
    }

    #[test]
    fn split_non_rust_junit_routes_empty_classname_and_preserves_empty_error_testsuite() {
        let (_dir, workspace) = make_pytest_split_fixture_workspace();

        // Collection errors emit `classname=""` with module path in `file` or `name`
        // (including leading `./` relative paths).
        let collection_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites name="pytest tests">
  <testsuite name="pytest" errors="2" failures="0" skipped="0" tests="2" time="0.1">
    <testcase classname="" file="./sdks/python/collie/tests/test_broken.py" name="test_broken" time="0.0">
      <error message="collection failure">ImportError</error>
    </testcase>
    <testcase classname="" name="adapters.collie.langchain.tests.test_collect" time="0.0">
      <error message="collection failure">SyntaxError</error>
    </testcase>
  </testsuite>
</testsuites>
"#;
        let split =
            split_non_rust_junit_by_package(Runner::Pytest, collection_xml, &workspace).unwrap();
        assert!(
            split.contains_key(&Some("sdks/python/collie".to_owned())),
            "empty classname must fall back to file attribute: {:?}",
            split.keys().collect::<Vec<_>>()
        );
        assert!(
            split.contains_key(&Some("adapters/collie/langchain".to_owned())),
            "empty classname must fall back to name module path: {:?}",
            split.keys().collect::<Vec<_>>()
        );
        assert!(
            !split.contains_key(&None),
            "owned collection errors must not fall through to unowned: {:?}",
            split.keys().collect::<Vec<_>>()
        );

        // Non-self-closing `<testsuite>` with 0 `<testcase>` children and non-zero
        // `errors` or `failures` must not be silently dropped.
        let empty_err_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites name="pytest tests">
  <testsuite name="pytest" errors="1" failures="0" skipped="0" tests="0" time="0.0">
    <system-err>fatal internal error</system-err>
  </testsuite>
</testsuites>
"#;
        let split_err =
            split_non_rust_junit_by_package(Runner::Pytest, empty_err_xml, &workspace).unwrap();
        let preserved = split_err
            .get(&None)
            .expect("empty error-bearing non-self-closing testsuite must be preserved under None");
        assert!(
            preserved.contains(r#"errors="1""#) && preserved.contains("fatal internal error"),
            "preserved suite must keep errors=1 and inner diagnostics:\n{preserved}"
        );

        let empty_fail_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites name="pytest tests">
  <testsuite name="pytest" errors="0" failures="1" skipped="0" tests="0" time="0.0"></testsuite>
</testsuites>
"#;
        let split_fail =
            split_non_rust_junit_by_package(Runner::Pytest, empty_fail_xml, &workspace).unwrap();
        let preserved_fail = split_fail.get(&None).expect(
            "empty failure-bearing non-self-closing testsuite must be preserved under None",
        );
        assert!(
            preserved_fail.contains(r#"failures="1""#),
            "preserved suite must keep failures=1:\n{preserved_fail}"
        );
    }

    #[test]
    fn non_rust_package_exit_blocks_fatal_codes_from_zero() {
        let clean = NonRustExitAccounting::default();
        let explained = NonRustExitAccounting {
            exit_one_explained: true,
            unowned_failed: false,
        };
        let unowned_fail = NonRustExitAccounting {
            exit_one_explained: false,
            unowned_failed: true,
        };
        assert_eq!(non_rust_package_exit(false, 0, false, clean), 0);
        assert_eq!(non_rust_package_exit(false, 1, false, explained), 0);
        assert_eq!(
            non_rust_package_exit(false, 1, false, clean),
            1,
            "unexplained exit=1 (e.g. ::unowned failure) must NOT downgrade to 0"
        );
        assert_eq!(
            non_rust_package_exit(false, 0, false, unowned_fail),
            1,
            "exit=0 with ::unowned failure must NOT map to 0"
        );
        assert_eq!(non_rust_package_exit(true, 0, false, clean), 1);
        assert_eq!(non_rust_package_exit(true, 1, false, explained), 1);
        assert_eq!(non_rust_package_exit(true, 2, false, clean), 2);
        assert_eq!(non_rust_package_exit(false, 143, true, explained), 143);
        for blocked in [2, 3, 4, 5, 101, 124, 125, 126, 127, 137] {
            assert_eq!(
                non_rust_package_exit(false, blocked, false, explained),
                blocked,
                "fatal non-Rust exit={blocked} must not be masked as 0"
            );
        }
    }

    #[rstest]
    #[case::clean_pass(false, 0, false, 0)]
    #[case::sibling_test_failure(false, 100, false, 0)]
    #[case::target_failed_with_zero_chunk_exit(true, 0, false, 100)]
    #[case::target_failed_with_100_chunk_exit(true, 100, false, 100)]
    #[case::interrupted_preserves_exit(false, 143, true, 143)]
    #[case::abnormal_exit_1(false, 1, false, 1)]
    #[case::abnormal_exit_101(false, 101, false, 101)]
    #[case::abnormal_exit_102(false, 102, false, 102)]
    #[case::abnormal_exit_105(false, 105, false, 105)]
    #[case::abnormal_exit_124(false, 124, false, 124)]
    #[case::abnormal_exit_137(false, 137, false, 137)]
    fn nextest_target_exit_preserves_abnormal_chunk_exit_codes(
        #[case] target_failed: bool,
        #[case] chunk_exit: i32,
        #[case] interrupted: bool,
        #[case] expected: i32,
    ) {
        assert_eq!(
            nextest_target_exit(target_failed, chunk_exit, interrupted),
            expected,
            "target_failed={target_failed} chunk_exit={chunk_exit} interrupted={interrupted}"
        );
    }

    #[test]
    fn split_non_rust_junit_rejects_mixed_pytest_excess_suite_errors_and_failures() {
        let (_dir, workspace) = make_pytest_split_fixture_workspace();
        let mixed_errors_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites name="pytest tests">
  <testsuite name="pytest" tests="2" errors="1" failures="0" skipped="0" time="0.2">
    <testcase classname="sdks.python.collie.tests.test_a" name="test_one" time="0.1"/>
    <testcase classname="sdks.python.collie.tests.test_a" name="test_two" time="0.1"/>
  </testsuite>
</testsuites>
"#;
        let err = split_non_rust_junit_by_package(Runner::Pytest, mixed_errors_xml, &workspace)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("mixed pytest testsuite"),
            "mixed pytest excess errors must be rejected, got: {err:#}"
        );

        let mixed_failures_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites name="pytest tests">
  <testsuite name="pytest" tests="2" errors="0" failures="1" skipped="0" time="0.2">
    <testcase classname="sdks.python.collie.tests.test_a" name="test_one" time="0.1"/>
    <testcase classname="sdks.python.collie.tests.test_a" name="test_two" time="0.1"/>
  </testsuite>
</testsuites>
"#;
        let err2 = split_non_rust_junit_by_package(Runner::Pytest, mixed_failures_xml, &workspace)
            .unwrap_err();
        assert!(
            format!("{err2:#}").contains("mixed pytest testsuite"),
            "mixed pytest excess failures must be rejected, got: {err2:#}"
        );
    }

    #[rstest]
    #[case::exit_101(101)]
    #[case::exit_102(102)]
    #[case::exit_124(124)]
    fn record_nextest_chunk_journal_preserves_abnormal_exit_and_blocks_l1_promotion(
        #[case] abnormal_exit: i32,
    ) {
        let (dir, session) = make_pytest_subblock_session();
        let xml_path = dir.path().join("nextest.xml");
        let passing_crate_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="0" errors="0" time="0.100">
  <testsuite name="goodfetch-engine::unit" tests="1" failures="0" errors="0" time="0.100">
    <testcase classname="goodfetch-engine::unit" name="ok" time="0.100"/>
  </testsuite>
</testsuites>
"#;
        std::fs::write(&xml_path, passing_crate_xml).expect("write nextest.xml");

        let step = format!("t2-suite-{abnormal_exit}");
        let recorded = session
            .record_nextest_chunk_journal(
                &step,
                SubblockSuite::T2,
                "t2",
                &["goodfetch-engine".to_owned()],
                &xml_path,
                abnormal_exit,
                false,
                None,
                None,
                1_800_000_000,
            )
            .expect("record_nextest_chunk_journal");
        assert_eq!(recorded, 1);

        let spec = session.spec_for(
            &step,
            SubblockKind::Nextest {
                krate: "goodfetch-engine".to_owned(),
                binary: None,
            },
            SubblockSuite::T2,
            Some("t2"),
        );
        let computed = compute_subblock_key_detailed(&session.key_context(), &spec).expect("key");
        let jkey = JournalKey::new(&session.head, &session.host, &step, computed.subblock_id)
            .expect("jkey");
        let journal = session
            .journal_store
            .read_strict(&session.key, &jkey)
            .expect("journal");
        assert_eq!(journal.attempts[0].exit_status, abnormal_exit);
        assert!(
            !journal.allows_l1_promotion(),
            "abnormal nextest chunk exit={abnormal_exit} must block L1 promotion"
        );
    }

    #[test]
    fn record_non_rust_journal_blocks_concrete_packages_when_vitest_unowned_fails() {
        let (dir, session) = make_pytest_subblock_session();
        let xml_path = dir.path().join("vitest.xml");
        let vitest_unowned_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="1" errors="0">
  <testsuite name="sdks/python/collie/tests/ok.test.ts" tests="1" failures="0" errors="0">
    <testcase classname="sdks/python/collie/tests/ok.test.ts" name="passes" time="0.1"/>
  </testsuite>
  <testsuite name="vitest unhandled errors" tests="1" failures="1" errors="0">
    <testcase classname="vitest unhandled errors" name="unhandled rejection" time="0.0">
      <failure message="boom">boom</failure>
    </testcase>
  </testsuite>
</testsuites>
"#;
        std::fs::write(&xml_path, vitest_unowned_xml).expect("write vitest.xml");
        let docs_counts_dir = dir.path().join("docs-counts");
        std::fs::create_dir_all(&docs_counts_dir).expect("create docs-counts");

        let recorded = session
            .record_non_rust_journal(
                "t2-suite",
                SubblockSuite::T2,
                "t2",
                Runner::Vitest,
                Some(&[
                    "vitest:sdks/python/collie".to_owned(),
                    "vitest::unowned".to_owned(),
                ]),
                Some(false),
                &xml_path,
                1,
                false,
                &docs_counts_dir,
                1_800_000_000,
            )
            .expect("record_non_rust_journal");
        assert_eq!(recorded, 2);

        let concrete_spec = session
            .spec_for(
                "t2-suite",
                non_rust_kind(Runner::Vitest, Some("sdks/python/collie".to_owned())),
                SubblockSuite::T2,
                Some("t2"),
            )
            .with_docs_site_prebuilt(Some(false));
        let computed =
            compute_subblock_key_detailed(&session.key_context(), &concrete_spec).expect("key");
        let jkey = JournalKey::new(
            &session.head,
            &session.host,
            "t2-suite",
            computed.subblock_id,
        )
        .expect("jkey");
        let concrete_journal = session
            .journal_store
            .read_strict(&session.key, &jkey)
            .expect("concrete journal");
        assert_eq!(
            concrete_journal.attempts[0].exit_status, 1,
            "concrete package must keep exit_status=1 when ::unowned fails"
        );
        assert!(
            !concrete_journal.allows_l1_promotion(),
            "concrete package must be barred from L1 promotion when ::unowned fails"
        );
    }

    fn make_pytest_subblock_session() -> (tempfile::TempDir, SubblockSession) {
        let (dir, workspace) = make_pytest_split_fixture_workspace();
        let root = dir.path();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(root)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .args(args)
                .output()
                .expect("run git");
            assert!(out.status.success(), "git {args:?} failed");
            String::from_utf8(out.stdout)
                .expect("utf8 git")
                .trim()
                .to_owned()
        };
        run_git(&["init", "-q"]);
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "-m", "init"]);
        let head = run_git(&["rev-parse", "HEAD"]);
        let tree = run_git(&["rev-parse", "HEAD^{tree}"]);
        let records = dir.path().join("records");
        let host = "3333333333333333333333333333333333333333333333333333333333333333".to_owned();
        let key =
            Key::new(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec());
        let tree_index = GitTreeIndex::from_git(root, &tree).expect("tree index");
        let precomputed = PrecomputedKeyData::build(root, &workspace, &tree_index, None)
            .expect("precomputed key data");
        let session = SubblockSession {
            root: root.to_path_buf(),
            cargo: OsString::from("cargo"),
            records: records.clone(),
            head,
            tree,
            host,
            layer: Layer::Merge,
            policy: SubblockCachePolicy::standard(Layer::Merge),
            key,
            store: SubblockStore::new(records.clone()),
            journal_store: JournalStore::new(records),
            listing_cache: None,
            workspace,
            tree_index,
            tests_read_elsewhere: BTreeSet::new(),
            rust_inputs: None,
            precomputed,
            order_seed: "seed-1".to_owned(),
            vitest_t2_tags_filter: None,
            pytest_t2_attached: false,
            mcp_conformance_t2: false,
            docs_samples_expected_products: None,
            ci: false,
            variables_bytes: 65_536,
        };
        (dir, session)
    }

    #[test]
    fn record_non_rust_journal_records_empty_failure_testsuite_and_blocks_l1_promotion() {
        let (dir, session) = make_pytest_subblock_session();
        let xml_path = dir.path().join("pytest.xml");
        let empty_fail_xml = concat!(
            r#"<?xml version="1.0" encoding="utf-8"?>"#,
            "\n<testsuites name=\"pytest tests\">\n",
            r#"  <testsuite name="pytest" errors="0" failures="1" skipped="0" tests="0" time="0.0"></testsuite>"#,
            "\n</testsuites>\n",
        );
        std::fs::write(&xml_path, empty_fail_xml).expect("write pytest.xml");
        let docs_counts_dir = dir.path().join("docs-counts");
        std::fs::create_dir_all(&docs_counts_dir).expect("create docs-counts");

        let recorded = session
            .record_non_rust_journal(
                "t2-suite",
                SubblockSuite::T2,
                "ci",
                Runner::Pytest,
                None,
                Some(false),
                &xml_path,
                1,
                false,
                &docs_counts_dir,
                1_800_000_000,
            )
            .expect("record_non_rust_journal");
        assert_eq!(
            recorded, 1,
            "empty failure-bearing <testsuite> must NOT be silently dropped by record_non_rust_journal"
        );

        let spec = session
            .spec_for(
                "t2-suite",
                non_rust_kind(Runner::Pytest, None),
                SubblockSuite::T2,
                Some("ci"),
            )
            .with_docs_site_prebuilt(Some(false));
        let computed = compute_subblock_key_detailed(&session.key_context(), &spec).expect("key");
        let jkey = JournalKey::new(
            &session.head,
            &session.host,
            "t2-suite",
            computed.subblock_id,
        )
        .expect("jkey");
        let journal = session
            .journal_store
            .read_strict(&session.key, &jkey)
            .expect("journal recorded");
        assert_eq!(journal.attempts.len(), 1);
        assert_eq!(journal.attempts[0].exit_status, 1);
        assert!(
            !journal.allows_l1_promotion(),
            "recorded empty failure-bearing <testsuite> attempt must block L1 promotion"
        );
    }

    #[rstest]
    #[case::failures(
        r#"<?xml version="1.0" encoding="utf-8"?><testsuites tests="0" failures="1" errors="0"><testsuite name="pytest" tests="0" failures="1" errors="0"/></testsuites>"#
    )]
    #[case::errors(
        r#"<?xml version="1.0" encoding="utf-8"?><testsuites tests="0" failures="0" errors="1"><testsuite name="pytest" tests="0" failures="0" errors="1"/></testsuites>"#
    )]
    fn record_passing_non_rust_refuses_suite_level_failure_in_multi_package_run_with_exit_zero(
        #[case] failing_xml: &str,
    ) {
        let (dir, session) = make_pytest_subblock_session();
        let ev_dir = dir.path().join("ev");
        let docs_counts_dir = dir.path().join("docs-counts");
        std::fs::create_dir_all(&ev_dir).expect("create ev dir");
        std::fs::create_dir_all(&docs_counts_dir).expect("create docs-counts");
        std::fs::write(ev_dir.join("pytest.xml"), failing_xml).expect("write pytest.xml");
        let manifest = crate::junit::manifest::EvidenceManifest {
            schema_version: crate::junit::manifest::MANIFEST_SCHEMA_VERSION,
            invocation_id: "inv-suite-fail".to_owned(),
            step: "t2-suite".to_owned(),
            chunk: None,
            exit_status: 0,
            runners: vec![crate::junit::manifest::RunnerEvidence {
                runner: "pytest".to_owned(),
                exit_status: 0,
                junit_paths: vec!["pytest.xml".to_owned()],
            }],
            phases: Vec::new(),
            non_test_failures: Vec::new(),
        };
        std::fs::write(
            ev_dir.join(crate::junit::manifest::MANIFEST_FILE),
            serde_json::to_string_pretty(&manifest).expect("encode manifest"),
        )
        .expect("write manifest");

        let recorded = session
            .record_passing_non_rust(
                "t2-suite",
                SubblockSuite::T2,
                "ci",
                Runner::Pytest,
                None,
                Some(false),
                &ev_dir,
                &docs_counts_dir,
                1_800_000_000,
            )
            .expect("record_passing_non_rust");
        assert_eq!(
            recorded, 0,
            "multi-package record_passing_non_rust must never record L1 entries on suite-level failure"
        );
        let ledger = session
            .store
            .read_ledger(&session.key)
            .expect("read L1 ledger");
        assert!(
            ledger.is_empty(),
            "L1 ledger must remain empty after multi-package suite-level failure with exit 0, got {ledger:?}"
        );
    }

    #[test]
    fn record_non_rust_journal_blocks_concrete_packages_when_unowned_fails_with_exit_zero() {
        let (dir, session) = make_pytest_subblock_session();
        let xml_path = dir.path().join("vitest.xml");
        let vitest_unowned_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="1" errors="0">
  <testsuite name="sdks/python/collie/tests/ok.test.ts" tests="1" failures="0" errors="0">
    <testcase classname="sdks/python/collie/tests/ok.test.ts" name="passes" time="0.1"/>
  </testsuite>
  <testsuite name="vitest unhandled errors" tests="1" failures="1" errors="0">
    <testcase classname="vitest unhandled errors" name="unhandled rejection" time="0.0">
      <failure message="boom">boom</failure>
    </testcase>
  </testsuite>
</testsuites>
"#;
        std::fs::write(&xml_path, vitest_unowned_xml).expect("write vitest.xml");
        let docs_counts_dir = dir.path().join("docs-counts");
        std::fs::create_dir_all(&docs_counts_dir).expect("create docs-counts");

        let recorded = session
            .record_non_rust_journal(
                "t2-suite",
                SubblockSuite::T2,
                "t2",
                Runner::Vitest,
                Some(&[
                    "vitest:sdks/python/collie".to_owned(),
                    "vitest::unowned".to_owned(),
                ]),
                Some(false),
                &xml_path,
                0,
                false,
                &docs_counts_dir,
                1_800_000_000,
            )
            .expect("record_non_rust_journal");
        assert_eq!(recorded, 2);

        let concrete_spec = session
            .spec_for(
                "t2-suite",
                non_rust_kind(Runner::Vitest, Some("sdks/python/collie".to_owned())),
                SubblockSuite::T2,
                Some("t2"),
            )
            .with_docs_site_prebuilt(Some(false));
        let computed =
            compute_subblock_key_detailed(&session.key_context(), &concrete_spec).expect("key");
        let jkey = JournalKey::new(
            &session.head,
            &session.host,
            "t2-suite",
            computed.subblock_id,
        )
        .expect("jkey");
        let concrete_journal = session
            .journal_store
            .read_strict(&session.key, &jkey)
            .expect("concrete journal");
        assert_eq!(
            concrete_journal.attempts[0].exit_status, 1,
            "concrete package must get exit_status=1 when ::unowned fails even if runner exited 0"
        );
        assert!(
            !concrete_journal.allows_l1_promotion(),
            "concrete package must be barred from L1 promotion when ::unowned fails with exit 0"
        );
    }
}
