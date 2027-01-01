//! Build provenance, cache-state independence, browser sandbox parity, declared
//! guarantees, clean-stop accounting, recovery capability exclusion,
//! version-track separation, Default pacing override, and Spider HTTP allocator
//! completeness auditing across raw Layer 3 trials (Spec #4749, #4790).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use crate::competitor::{CompetitorManifest, CompileAxis, GuaranteeAxis, LifecycleKind};
use crate::trial_schema::{Layer3TrialRecord, PlannedBlockJoinKey};
use crate::types::{
    ComparisonVersionTrack, DocumentCacheState, ExcludedRecoveryTool, ExecutableCacheEvidence,
    ExecutionClass, PageCacheMode, ProvenanceAudit, ProvenanceViolation, ProvenanceViolationKind,
    RecoveryCapability, SHIPPED_LINUX_MUSL_TARGET, SandboxCondition, TrialProvenance,
    is_first_party_arm_name,
};

/// Canonical set of Spider HTTP allocators required under identical guarantees
/// for any claimed Spider HTTP row (`#4790`).
pub const SPIDER_REQUIRED_HTTP_ALLOCATORS: [&str; 3] = ["system", "jemalloc", "mimalloc"];

/// Authoritative Spider `competitor.toml` embedded at compile time so workload
/// primary-allocator mappings never drift from the committed manifest.
const SPIDER_MANIFEST_TOML: &str = include_str!("../../competitors/spider/competitor.toml");

static SPIDER_PRIMARY_ALLOCATOR_MAP: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    let manifest: CompetitorManifest = toml::from_str(SPIDER_MANIFEST_TOML)
        .expect("invariant: embedded spider/competitor.toml must deserialize cleanly");
    manifest
        .primary_allocator_by_workload
        .into_iter()
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_ascii_lowercase()))
        .collect()
});

/// Returns the workload-preselected documented primary allocator for Spider HTTP
/// rows derived directly from `competitors/spider/competitor.toml` (`#4790`):
/// - Pure crawl workloads (`raw`, `polite`, `realistic`, `scale`): `"jemalloc"`
/// - Parsing / extraction workloads (`handled`, `extraction`, `auto`): `"mimalloc"`
#[must_use]
pub fn spider_documented_primary_allocator(workload: &str) -> &'static str {
    let normalized = workload.trim().to_ascii_lowercase();
    match SPIDER_PRIMARY_ALLOCATOR_MAP
        .get(&normalized)
        .map(String::as_str)
    {
        Some("mimalloc") => "mimalloc",
        Some("system") => "system",
        _ => "jemalloc",
    }
}

/// Returns `true` when `family` is a Spider HTTP workload declared in
/// `competitors/spider/competitor.toml` requiring the full
/// `{system, jemalloc, mimalloc}` allocator set under identical guarantees.
#[must_use]
pub fn is_spider_http_workload(family: &str) -> bool {
    let normalized = family.trim().to_ascii_lowercase();
    SPIDER_PRIMARY_ALLOCATOR_MAP.contains_key(&normalized)
}

#[derive(Debug, Default)]
struct PairedCaches {
    executables: BTreeSet<Option<PageCacheMode>>,
    documents: BTreeSet<Option<DocumentCacheState>>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SpiderGuaranteeScope<'a> {
    campaign: &'a str,
    version: &'a str,
    commit: &'a str,
    network_profile: crate::types::NetworkLatencyProfile,
    family: &'a str,
    guarantee_axis: GuaranteeAxis,
    lifecycle: LifecycleKind,
    workload_digest: &'a str,
    workload_size: Option<u64>,
    settings_profile: Option<&'a str>,
    host_hard_hash: &'a str,
    concurrency: u32,
}
type VersionTrackScope<'a> = (&'a str, CompileAxis, GuaranteeAxis, u32);

#[derive(Clone, Copy)]
struct BinaryOwnerRecord<'a> {
    first_arm: &'a str,
    first_axis: CompileAxis,
    first_party: bool,
    all_declared: bool,
    seen_distinct_arm: bool,
}

struct AuditAccumulator<'a> {
    violations: Vec<ProvenanceViolation>,
    excluded_tools: Vec<ExcludedRecoveryTool>,
    seen_excluded: BTreeSet<(String, String)>,
    binary_owners: BTreeMap<String, BinaryOwnerRecord<'a>>,
    pair_sandboxes: BTreeMap<PlannedBlockJoinKey, Vec<(&'a str, SandboxCondition)>>,
    pair_matched_guarantees: BTreeMap<PlannedBlockJoinKey, Vec<(&'a str, BTreeSet<String>)>>,
    pair_cache_states: BTreeMap<PlannedBlockJoinKey, PairedCaches>,
    family_version_tracks: BTreeMap<VersionTrackScope<'a>, BTreeSet<ComparisonVersionTrack>>,
    spider_http_allocators: BTreeMap<SpiderGuaranteeScope<'a>, BTreeSet<String>>,
}

impl<'a> AuditAccumulator<'a> {
    fn new() -> Self {
        Self {
            violations: Vec::new(),
            excluded_tools: Vec::new(),
            seen_excluded: BTreeSet::new(),
            binary_owners: BTreeMap::new(),
            pair_sandboxes: BTreeMap::new(),
            pair_matched_guarantees: BTreeMap::new(),
            pair_cache_states: BTreeMap::new(),
            family_version_tracks: BTreeMap::new(),
            spider_http_allocators: BTreeMap::new(),
        }
    }

    fn push_violation(
        &mut self,
        kind: ProvenanceViolationKind,
        arm: impl Into<String>,
        family: impl Into<String>,
        message: String,
    ) {
        self.violations.push(ProvenanceViolation {
            kind,
            arm: arm.into(),
            family: family.into(),
            message,
        });
    }

    fn audit_trial(&mut self, rec: &'a Layer3TrialRecord, execution_class: ExecutionClass) {
        let base_arm = rec
            .key
            .arm
            .strip_suffix("@previous")
            .unwrap_or(rec.key.arm.as_str());
        let first_party = is_first_party_arm_name(base_arm);

        // Check rendered_lifetime page-cache mismatch even when provenance is absent.
        if let Some(lt) = &rec.rendered_lifetime
            && lt.requested_page_cache != PageCacheMode::Unchanged
            && lt.applied_page_cache != lt.requested_page_cache
        {
            self.push_violation(
                ProvenanceViolationKind::MissingExecutableCacheEvidence,
                rec.key.arm.clone(),
                rec.family.clone(),
                format!(
                    "arm `{}` requested executable page cache `{}` but applied `{}`",
                    rec.key.arm,
                    lt.requested_page_cache.label(),
                    lt.applied_page_cache.label()
                ),
            );
        }

        // Track Spider HTTP allocator completeness outside the provenance guard so
        // missing allocators (including `allocator: None`) cannot slip through.
        if base_arm.eq_ignore_ascii_case("spider") && is_spider_http_workload(&rec.family) {
            let entry = self
                .spider_http_allocators
                .entry(SpiderGuaranteeScope {
                    campaign: &rec.key.campaign,
                    version: &rec.key.product_version,
                    commit: &rec.key.commit,
                    network_profile: rec.network_profile,
                    family: rec.family.as_str(),
                    guarantee_axis: rec.key.guarantee_axis,
                    lifecycle: rec.lifecycle,
                    workload_digest: rec.key.workload_digest.as_str(),
                    workload_size: rec.key.workload_size,
                    settings_profile: rec.key.settings_profile.as_deref(),
                    host_hard_hash: rec.key.host_id.as_str(),
                    concurrency: rec.key.concurrency,
                })
                .or_default();
            if let Some(alloc) = rec
                .key
                .allocator
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                entry.insert(alloc.to_ascii_lowercase());
            }
        }

        let Some(prov) = &rec.provenance else {
            if execution_class == ExecutionClass::StrictExclusive {
                self.push_violation(
                    ProvenanceViolationKind::MissingTrialProvenance,
                    rec.key.arm.clone(),
                    rec.family.clone(),
                    format!(
                        "strict-exclusive arm `{}` in `{}` is missing required TrialProvenance evidence",
                        rec.key.arm, rec.family
                    ),
                );
            }
            return;
        };

        if execution_class.publishable() && prov.execution_class != Some(execution_class) {
            self.push_violation(
                ProvenanceViolationKind::ExecutionClass,
                rec.key.arm.clone(),
                rec.family.clone(),
                format!(
                    "arm `{}` does not prove strict-exclusive acquisition",
                    rec.key.arm
                ),
            );
        }
        self.check_binary_identity(rec, base_arm, first_party, prov);
        self.check_executable_cache(rec, prov);
        let join_key = rec.planned_block_join_key();
        self.check_browser_sandbox(rec, prov, &join_key);
        self.check_guarantees_and_clean_stop(rec, prov, &join_key);
        self.check_recovery_version_and_default_pacing(rec, first_party, prov, join_key);
    }

    fn check_binary_identity(
        &mut self,
        rec: &'a Layer3TrialRecord,
        base_arm: &'a str,
        first_party: bool,
        prov: &TrialProvenance,
    ) {
        if first_party {
            match prov.binary_target_triple.as_deref() {
                Some(target) if target == SHIPPED_LINUX_MUSL_TARGET => {}
                Some(target) => {
                    self.push_violation(
                        ProvenanceViolationKind::WrongBinaryTarget,
                        rec.key.arm.clone(),
                        rec.family.clone(),
                        format!(
                            "first-party arm `{}` ran binary target `{target}` instead of shipped Linux musl target `{SHIPPED_LINUX_MUSL_TARGET}`",
                            rec.key.arm
                        ),
                    );
                }
                None => {
                    self.push_violation(
                        ProvenanceViolationKind::WrongBinaryTarget,
                        rec.key.arm.clone(),
                        rec.family.clone(),
                        format!(
                            "first-party arm `{}` omitted required shipped Linux musl `binary_target_triple` (`{SHIPPED_LINUX_MUSL_TARGET}`)",
                            rec.key.arm
                        ),
                    );
                }
            }
        }

        if prov.used_linked_fallback {
            self.push_violation(
                ProvenanceViolationKind::LinkedFallbackDisallowed,
                rec.key.arm.clone(),
                rec.family.clone(),
                format!(
                    "arm `{}` fell back to in-process linked execution instead of the verified shipped binary",
                    rec.key.arm
                ),
            );
        }

        if prov.undeclared_binary_reuse {
            self.push_violation(
                ProvenanceViolationKind::UndeclaredBinaryReuse,
                rec.key.arm.clone(),
                rec.family.clone(),
                format!(
                    "arm `{}` recorded undeclared binary reuse across build axes or products",
                    rec.key.arm
                ),
            );
        }

        let bin_key = prov
            .binary_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                prov.binary_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        if let Some(identity) = bin_key {
            self.check_binary_reuse(rec, base_arm, first_party, prov, identity);
        }
    }

    fn check_binary_reuse(
        &mut self,
        rec: &'a Layer3TrialRecord,
        base_arm: &'a str,
        first_party: bool,
        prov: &TrialProvenance,
        identity: &str,
    ) {
        let violation_msg = if let Some(owner) = self.binary_owners.get_mut(identity) {
            if owner.first_axis != rec.key.compile_axis {
                Some(format!(
                    "undeclared binary reuse across compile axes: `{identity}` was used for both `{}:{}` and `{base_arm}:{}`",
                    owner.first_arm,
                    owner.first_axis.label(),
                    rec.key.compile_axis.label()
                ))
            } else if owner.first_arm != base_arm {
                owner.seen_distinct_arm = true;
                let invalid = owner.first_party != first_party
                    || !owner.all_declared
                    || !prov.declared_shared_binary;
                owner.all_declared &= prov.declared_shared_binary;
                invalid.then(|| {
                    format!(
                        "undeclared binary reuse: `{identity}` was used for both `{}:{}` and `{base_arm}:{}`",
                        owner.first_arm,
                        owner.first_axis.label(),
                        rec.key.compile_axis.label()
                    )
                })
            } else {
                let invalid = owner.seen_distinct_arm && !prov.declared_shared_binary;
                owner.all_declared &= prov.declared_shared_binary;
                invalid.then(|| {
                    format!(
                        "undeclared binary reuse: `{identity}` was shared with another arm on `{}` without `declared_shared_binary` on `{base_arm}:{}`",
                        owner.first_axis.label(),
                        rec.key.compile_axis.label()
                    )
                })
            }
        } else {
            self.binary_owners.insert(
                identity.to_owned(),
                BinaryOwnerRecord {
                    first_arm: base_arm,
                    first_axis: rec.key.compile_axis,
                    first_party,
                    all_declared: prov.declared_shared_binary,
                    seen_distinct_arm: false,
                },
            );
            None
        };
        if let Some(msg) = violation_msg {
            self.push_violation(
                ProvenanceViolationKind::UndeclaredBinaryReuse,
                rec.key.arm.clone(),
                rec.family.clone(),
                msg,
            );
        }
    }

    fn check_executable_cache(&mut self, rec: &Layer3TrialRecord, prov: &TrialProvenance) {
        match &prov.executable_cache_evidence {
            ExecutableCacheEvidence::Missing { reason } => {
                self.push_violation(
                    ProvenanceViolationKind::MissingExecutableCacheEvidence,
                    rec.key.arm.clone(),
                    rec.family.clone(),
                    format!(
                        "arm `{}` is missing executable cache evidence: {reason}",
                        rec.key.arm
                    ),
                );
            }
            ExecutableCacheEvidence::Mismatched { requested, applied } => {
                self.push_violation(
                    ProvenanceViolationKind::MissingExecutableCacheEvidence,
                    rec.key.arm.clone(),
                    rec.family.clone(),
                    format!(
                        "arm `{}` executable cache mismatch: requested `{}`, applied `{}`",
                        rec.key.arm,
                        requested.label(),
                        applied.label()
                    ),
                );
            }
            ExecutableCacheEvidence::Verified { applied, method } => {
                if method.trim().is_empty() {
                    self.push_violation(
                        ProvenanceViolationKind::MissingExecutableCacheEvidence,
                        rec.key.arm.clone(),
                        rec.family.clone(),
                        format!(
                            "arm `{}` reported verified executable cache without naming verification method",
                            rec.key.arm
                        ),
                    );
                } else if let Some(req) = prov.requested_executable_cache
                    && req != PageCacheMode::Unchanged
                    && *applied != req
                {
                    self.push_violation(
                        ProvenanceViolationKind::MissingExecutableCacheEvidence,
                        rec.key.arm.clone(),
                        rec.family.clone(),
                        format!(
                            "arm `{}` requested executable cache `{}`, but evidence verified `{}`",
                            rec.key.arm,
                            req.label(),
                            applied.label()
                        ),
                    );
                }
            }
            ExecutableCacheEvidence::NotRequired => {
                if let Some(req) = prov.requested_executable_cache
                    && req != PageCacheMode::Unchanged
                {
                    self.push_violation(
                        ProvenanceViolationKind::MissingExecutableCacheEvidence,
                        rec.key.arm.clone(),
                        rec.family.clone(),
                        format!(
                            "arm `{}` requested executable cache `{}` without verification evidence",
                            rec.key.arm,
                            req.label()
                        ),
                    );
                }
            }
        }
    }

    fn check_browser_sandbox(
        &mut self,
        rec: &'a Layer3TrialRecord,
        prov: &TrialProvenance,
        join_key: &PlannedBlockJoinKey,
    ) {
        if rec.failed_before_browser_launch() {
            return;
        }
        let observed_sb = prov
            .observed_browser_sandbox
            .clone()
            .or_else(|| rec.rendered_lifetime.as_ref().map(|lt| lt.sandbox.clone()));
        if let Some(expected_sb) = &prov.expected_browser_sandbox {
            match &observed_sb {
                Some(obs) if obs == expected_sb => {}
                Some(obs) => {
                    self.push_violation(
                        ProvenanceViolationKind::MismatchedBrowserSandbox,
                        rec.key.arm.clone(),
                        rec.family.clone(),
                        format!(
                            "arm `{}` browser sandbox mismatch: expected `{expected_sb:?}`, observed `{obs:?}`",
                            rec.key.arm
                        ),
                    );
                }
                None => {
                    self.push_violation(
                        ProvenanceViolationKind::MismatchedBrowserSandbox,
                        rec.key.arm.clone(),
                        rec.family.clone(),
                        format!(
                            "arm `{}` missing observed browser sandbox evidence (expected `{expected_sb:?}`)",
                            rec.key.arm
                        ),
                    );
                }
            }
        }
        if let Some(obs) = observed_sb {
            self.pair_sandboxes
                .entry(join_key.clone())
                .or_default()
                .push((rec.key.arm.as_str(), obs));
        }
    }

    fn check_guarantees_and_clean_stop(
        &mut self,
        rec: &'a Layer3TrialRecord,
        prov: &TrialProvenance,
        join_key: &PlannedBlockJoinKey,
    ) {
        let declared_set: BTreeSet<String> = prov
            .declared_guarantees
            .iter()
            .map(|g| g.trim().to_ascii_lowercase())
            .filter(|g| !g.is_empty())
            .collect();
        for req_g in &prov.required_guarantees {
            let norm = req_g.trim().to_ascii_lowercase();
            if !norm.is_empty() && !declared_set.contains(&norm) {
                self.push_violation(
                    ProvenanceViolationKind::MissingDeclaredGuarantees,
                    rec.key.arm.clone(),
                    rec.family.clone(),
                    format!(
                        "arm `{}` omitted required guarantee `{req_g}` from declared_guarantees",
                        rec.key.arm
                    ),
                );
            }
        }
        if rec.key.guarantee_axis == GuaranteeAxis::Matched {
            self.pair_matched_guarantees
                .entry(join_key.clone())
                .or_default()
                .push((rec.key.arm.as_str(), declared_set));
        }

        if let Some(cs) = &prov.unavoidable_clean_stop_work {
            if !cs.included_in_totals {
                self.push_violation(
                    ProvenanceViolationKind::ExcludedCleanStopWork,
                    rec.key.arm.clone(),
                    rec.family.clone(),
                    format!(
                        "arm `{}` excluded unavoidable clean-stop work ({}) from simple-visit totals",
                        rec.key.arm, cs.reason
                    ),
                );
            } else if cs.extra_wall_ms.is_finite()
                && cs.extra_wall_ms > 0.0
                && rec.wall_ms + 1e-9 < cs.extra_wall_ms
            {
                self.push_violation(
                    ProvenanceViolationKind::ExcludedCleanStopWork,
                    rec.key.arm.clone(),
                    rec.family.clone(),
                    format!(
                        "arm `{}` reported wall_ms={:.3} smaller than unavoidable clean-stop extra_wall_ms={:.3}",
                        rec.key.arm, rec.wall_ms, cs.extra_wall_ms
                    ),
                );
            } else if let Some(cpu) = rec
                .usage
                .cpu
                .measured_value()
                .copied()
                .map(crate::types::CpuUsage::total_seconds)
                && cs.extra_cpu_seconds.is_finite()
                && cs.extra_cpu_seconds > 0.0
                && cpu + 1e-9 < cs.extra_cpu_seconds
            {
                self.push_violation(
                    ProvenanceViolationKind::ExcludedCleanStopWork,
                    rec.key.arm.clone(),
                    rec.family.clone(),
                    format!(
                        "arm `{}` reported cpu_seconds={cpu:.4} smaller than unavoidable clean-stop extra_cpu_seconds={:.4}",
                        rec.key.arm, cs.extra_cpu_seconds
                    ),
                );
            }
        }
    }

    fn check_recovery_version_and_default_pacing(
        &mut self,
        rec: &'a Layer3TrialRecord,
        first_party: bool,
        prov: &TrialProvenance,
        join_key: PlannedBlockJoinKey,
    ) {
        // Rival tools lacking required recovery are transparently excluded from
        // comparative ranking (`excluded_tools`) without vetoing Goodfetch or
        // aborting publication; first-party lacking recovery remains a hard violation.
        if let Some(RecoveryCapability::Lacking { required, reason }) = &prov.recovery_capability {
            if self
                .seen_excluded
                .insert((rec.key.arm.clone(), rec.family.clone()))
            {
                self.excluded_tools.push(ExcludedRecoveryTool {
                    arm: rec.key.arm.clone(),
                    family: rec.family.clone(),
                    required: required.clone(),
                    reason: reason.clone(),
                });
            }
            if first_party {
                self.push_violation(
                    ProvenanceViolationKind::LackingRequiredRecovery,
                    rec.key.arm.clone(),
                    rec.family.clone(),
                    format!(
                        "first-party arm `{}` lacks required recovery `{required}` ({reason})",
                        rec.key.arm
                    ),
                );
            }
        }

        if let Some(track) = prov.version_track {
            self.family_version_tracks
                .entry((
                    rec.family.as_str(),
                    rec.key.compile_axis,
                    rec.key.guarantee_axis,
                    rec.key.concurrency,
                ))
                .or_default()
                .insert(track);
        }

        if rec.key.guarantee_axis == GuaranteeAxis::Default
            && let Some(ovr) = &prov.default_pacing_override
            && (!ovr.normal_work_preserved || !ovr.weakened_non_pacing_controls.is_empty())
        {
            self.push_violation(
                ProvenanceViolationKind::UnauthorizedDefaultWorkWeakening,
                rec.key.arm.clone(),
                rec.family.clone(),
                format!(
                    "arm `{}` at Default weakened non-pacing normal work (normal_work_preserved={}, weakened={:?})",
                    rec.key.arm, ovr.normal_work_preserved, ovr.weakened_non_pacing_controls
                ),
            );
        }

        if prov.requested_executable_cache.is_some() || prov.document_cache_state.is_some() {
            let caches = self.pair_cache_states.entry(join_key).or_default();
            caches.executables.insert(prov.requested_executable_cache);
            // Launch conditioning still applies when an unanswered process
            // never delivered a page or reported a response cache.
            if !rec.unanswered_cold_timeout() {
                caches.documents.insert(prov.document_cache_state);
            }
        }
    }

    fn finalize_cross_arm_checks(&mut self) {
        let pair_sandboxes = std::mem::take(&mut self.pair_sandboxes);
        for (join_key, entries) in pair_sandboxes {
            if let Some((_, first)) = entries.first()
                && let Some((other_arm, other_sb)) = entries.iter().find(|(_, sb)| sb != first)
            {
                self.push_violation(
                    ProvenanceViolationKind::MismatchedBrowserSandbox,
                    (*other_arm).to_owned(),
                    join_key.family.clone().unwrap_or_default(),
                    format!(
                        "paired block {} has mismatched browser sandbox states (`{first:?}` vs `{other_sb:?}`)",
                        join_key.block
                    ),
                );
            }
        }

        let pair_matched_guarantees = std::mem::take(&mut self.pair_matched_guarantees);
        for (join_key, entries) in pair_matched_guarantees {
            if let Some((first_arm, first_set)) = entries.first()
                && let Some((other_arm, other_set)) = entries.iter().find(|(_, s)| s != first_set)
            {
                self.push_violation(
                    ProvenanceViolationKind::MissingDeclaredGuarantees,
                    (*other_arm).to_owned(),
                    join_key.family.clone().unwrap_or_default(),
                    format!(
                        "matched pair block {} has unequal declared guarantees (`{first_arm}`={first_set:?} vs `{other_arm}`={other_set:?})",
                        join_key.block
                    ),
                );
            }
        }

        let pair_cache_states = std::mem::take(&mut self.pair_cache_states);
        for (join_key, states) in pair_cache_states {
            if states.executables.len() > 1 || states.documents.len() > 1 {
                self.push_violation(
                    ProvenanceViolationKind::MixedCacheStates,
                    "pair",
                    join_key.family.clone().unwrap_or_default(),
                    format!(
                        "block {} mixes independent executable/document cache states: {states:?}",
                        join_key.block
                    ),
                );
            }
        }

        let family_version_tracks = std::mem::take(&mut self.family_version_tracks);
        for ((family, compile_axis, guarantee_axis, concurrency), tracks) in family_version_tracks {
            if tracks.len() > 1 {
                self.push_violation(
                    ProvenanceViolationKind::MixedVersionTrack,
                    "all",
                    family,
                    format!(
                        "family `{family}` ({}/{}/c{concurrency}) mixes historical and functional versions: {tracks:?}",
                        compile_axis.label(),
                        guarantee_axis.label()
                    ),
                );
            }
        }

        let spider_http_allocators = std::mem::take(&mut self.spider_http_allocators);
        for (scope, observed) in spider_http_allocators {
            let missing: Vec<&str> = SPIDER_REQUIRED_HTTP_ALLOCATORS
                .iter()
                .copied()
                .filter(|req| !observed.contains(*req))
                .collect();
            if !missing.is_empty() {
                self.push_violation(
                    ProvenanceViolationKind::IncompleteSpiderAllocatorSet,
                    "spider",
                    scope.family,
                    format!(
                        "claimed Spider HTTP row `{}` ({}/{}/c{}, host={}, size={:?}, settings={:?}) must show all of {:?} under identical guarantees; missing {missing:?}",
                        scope.family,
                        scope.guarantee_axis.label(),
                        scope.lifecycle.label(),
                        scope.concurrency,
                        scope.host_hard_hash,
                        scope.workload_size,
                        scope.settings_profile,
                        SPIDER_REQUIRED_HTTP_ALLOCATORS
                    ),
                );
            }
        }
    }
}

/// Audits build provenance, executable and document cache independence, browser
/// sandbox parity, declared guarantees, clean-stop accounting, required recovery
/// exclusions, version-track separation, Default pacing overrides, and Spider
/// HTTP allocator completeness across raw trials (`#4790`).
///
/// Under [`ExecutionClass::StrictExclusive`], any missing provenance or violation
/// makes the claim ineligible (`claim_eligible = false`, `publishable = false`).
/// Rival tools lacking required recovery are recorded in `excluded_tools` without
/// vetoing Goodfetch or aborting publication. Under [`ExecutionClass::DevIsolated`],
/// exploratory trials remain preserved (`preserved_exploratory_trials > 0`,
/// `claim_eligible = false`, `publishable = false`) alongside all findings.
#[must_use]
pub fn audit_trials_provenance(
    trials: &[Layer3TrialRecord],
    execution_class: ExecutionClass,
) -> ProvenanceAudit {
    let active: Vec<&Layer3TrialRecord> = trials
        .iter()
        .filter(|r| r.is_active() && !r.is_descriptive())
        .collect();

    let mut acc = AuditAccumulator::new();
    for rec in &active {
        acc.audit_trial(rec, execution_class);
    }
    acc.finalize_cross_arm_checks();

    let claim_eligible =
        !active.is_empty() && execution_class.publishable() && acc.violations.is_empty();
    let publishable = execution_class.publishable() && claim_eligible;
    let preserved_exploratory_trials = if execution_class == ExecutionClass::DevIsolated {
        active.len()
    } else {
        0
    };

    ProvenanceAudit {
        execution_class,
        publishable,
        claim_eligible,
        preserved_exploratory_trials,
        violations: acc.violations,
        excluded_tools: acc.excluded_tools,
    }
}
