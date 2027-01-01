//! Freeze the work, peer boundaries and complete block inventory before the
//! first warmup. No adapter result participates in peer selection.

use std::collections::{BTreeMap, BTreeSet};

use super::cache::CachePlan;
use super::{
    AdapterTrialSpec, CanonicalChrome, ClaimsManifest, CompareRequest, CompileAxis, GuaranteeAxis,
    LoadedCompetitor, MicroError, PlannedBlockJoinKey, PreRegisteredClaim, PrimaryMetric,
    ProvingGroundHandle, ShippedBinariesMetadata, apply_collie_scenario_spec,
    apply_competitor_controls, build_smoke_spec_with_w8_options, collie,
    inject_canonical_chrome_env, inject_expected_chrome_version_spec, workload, write_pretty_json,
};
use crate::competitor::{
    CompetitorManifest, DeclaredGuarantee, LifecycleKind, ProfileMapping, RowClass,
};
use crate::types::is_first_party_arm_name;
use crate::validate::{scenario_concurrency, uses_chrome};
use crate::witness::rendered::expected_lifetime_condition;

pub(super) struct CampaignPlan<'a> {
    pub cells: Vec<Cell<'a>>,
    pub manifest: ClaimsManifest,
    pub selection: super::CampaignSelection,
    pub unsupported_rivals: Vec<super::UnsupportedRivalRecord>,
}

pub(super) struct Cell<'a> {
    pub compile: CompileAxis,
    pub guarantee: GuaranteeAxis,
    pub scenario: String,
    pub rows: Vec<PlannedRow<'a>>,
}

#[derive(Clone)]
pub(super) struct PlannedRow<'a> {
    pub comp: &'a LoadedCompetitor,
    pub arm: String,
    pub profile: ProfileMapping,
    pub spec: AdapterTrialSpec,
    pub cache: CachePlan,
    pub descriptive_reason: Option<String>,
}

impl PlannedRow<'_> {
    pub(super) fn attempt_id(&self, suffix: &str) -> String {
        format!(
            "{}-{}-{}-{}-{}-c{}-{suffix}",
            self.arm,
            self.profile.allocator,
            self.spec.scenario,
            self.spec.compile_axis.label(),
            self.spec.guarantee_axis.label(),
            self.spec.concurrency
        )
    }

    fn reference(&self) -> bool {
        is_first_party_arm_name(&self.arm)
    }

    fn key(&self) -> (&str, &str, u32) {
        (&self.arm, &self.profile.allocator, self.spec.concurrency)
    }
}

pub(super) struct PlanningContext<'a> {
    pub req: &'a CompareRequest,
    pub pg: &'a ProvingGroundHandle,
    pub shipped: &'a ShippedBinariesMetadata,
    pub chrome: Option<&'a CanonicalChrome>,
    pub host: &'a str,
    pub commit: &'a str,
}

pub(super) fn supports(
    comp: &LoadedCompetitor,
    req: &CompareRequest,
    scenario: &str,
    compile: CompileAxis,
    guarantee: GuaranteeAxis,
) -> bool {
    comp.manifest.lifecycles.contains(&req.lifecycle)
        && comp.manifest.profiles.get(compile, guarantee).is_some()
        && comp
            .manifest
            .scenarios
            .get(scenario)
            .is_some_and(|cap| cap.supported)
}

pub(crate) fn required_guarantees(scenario: &str, product: &str) -> &'static [DeclaredGuarantee] {
    use DeclaredGuarantee::{
        ExecutesJavaScript, ExtractsMainContent, NoBrowserOnHttp, RespectsRobotsTxt,
    };
    match scenario {
        "raw" | "realistic" | "handled" => &[NoBrowserOnHttp],
        "polite" => &[NoBrowserOnHttp, RespectsRobotsTxt],
        "extraction" if product == "collie" => &[ExtractsMainContent],
        "extraction" => &[NoBrowserOnHttp, ExtractsMainContent],
        "browser" | "rendered" | "collie" | "w8-antibot" => &[ExecutesJavaScript],
        _ => &[],
    }
}

/// Starting a worker does not prime the product. A first dispatch can still
/// initialize a browser, a runtime, an engine or the connection pools.
pub(crate) fn warmup_exclusion(lifecycle: LifecycleKind, count: u32) -> Option<String> {
    (lifecycle == LifecycleKind::Warm && count == 0)
        .then(|| "warm jobs require a prior warmup dispatch".to_owned())
}

/// Use the same eligibility boundary at planning time and on replay.
pub(crate) fn exclusion(
    manifest: &CompetitorManifest,
    scenario: &str,
    profile: &ProfileMapping,
    guarantee_axis: GuaranteeAxis,
) -> Option<String> {
    let name = manifest.name.as_str();
    let Some(cap) = manifest.scenarios.get(scenario).filter(|cap| cap.supported) else {
        return Some(format!("unsupported scenario {scenario}"));
    };
    for guarantee in required_guarantees(scenario, name) {
        if !cap.guarantees.contains(guarantee) {
            return Some(format!("missing required guarantee {}", guarantee.label()));
        }
    }
    let reason = match scenario {
        "auto" => "adaptive sampling is a single-product control",
        "w8-antibot" => "access checks have tool-specific policies and waits",
        "collie" => "action outcomes and forced dispatch require the per-action report",
        "extraction" if name == "collie" => "browser URL list, outside HTTP link discovery",
        _ if manifest.container.is_some() => {
            "service API with a separate process and delivery boundary"
        }
        _ if profile.row_class != RowClass::Main => "supplementary build",
        _ if guarantee_axis == GuaranteeAxis::Default => {
            "scenario-constrained defaults do not certify equal non-pacing controls"
        }
        "browser" | "rendered" => match name {
            "camoufox" => "different browser engine",
            "agent-browser"
            | "browser-use"
            | "playwright-cli"
            | "playwright-mcp"
            | "chrome-devtools-mcp" => "external command or server round trips",
            "patchright" => "modified browser automation stack",
            _ => return None,
        },
        _ => return None,
    };
    Some(reason.to_owned())
}

fn arms(
    comp: &LoadedCompetitor,
    scenario: &str,
    req: &CompareRequest,
) -> Vec<(String, Option<collie::CollieGuardMode>)> {
    let name = &comp.manifest.name;
    if scenario == collie::COLLIE_SCENARIO_NAME {
        collie::expand_collie_competitor_rows(name)
            .into_iter()
            .map(|(arm, mode)| (arm, Some(mode)))
            .collect()
    } else if crate::antibot_w8::is_w8_scenario(scenario) {
        crate::antibot_w8::expand_w8_competitor_rows(name, &req.competitors)
            .into_iter()
            .map(|arm| (arm, None))
            .collect()
    } else {
        vec![(name.clone(), None)]
    }
}

impl PlanningContext<'_> {
    pub(super) fn prepare<'a>(
        &self,
        selected: &'a [LoadedCompetitor],
        axes: &[(CompileAxis, GuaranteeAxis)],
        scenarios: &[String],
        configuration_digests: BTreeMap<String, String>,
    ) -> Result<CampaignPlan<'a>, MicroError> {
        let (mut profiles, unsupported_rivals) =
            super::collect_rival_profiles(selected, axes, scenarios, self.req.lifecycle);
        profiles.sort();
        let mut campaign = CampaignPlan {
            cells: Vec::new(),
            manifest: ClaimsManifest::default(),
            selection: super::CampaignSelection {
                profiles,
                configuration_digests,
                descriptive_blocks: Vec::new(),
            },
            unsupported_rivals,
        };
        for scenario in scenarios {
            if !selected.iter().any(|comp| {
                axes.iter()
                    .any(|&(c, g)| supports(comp, self.req, scenario, c, g))
            }) {
                continue;
            }
            // Discover a dynamic task inventory once, including for all builds.
            let mut template = build_smoke_spec_with_w8_options(
                scenario,
                self.pg,
                self.req.pages.max(1),
                CompileAxis::Base,
                GuaranteeAxis::Matched,
                self.req.trial_timeout,
                self.req.online_config.is_some(),
            );
            if template.expected_pages == 0 || template.seed_url.is_empty() {
                return Err(MicroError::InvalidArgument(format!(
                    "no verified workload advertised by the Proving ground for {scenario}"
                )));
            }
            crate::validate::prepare_fixture_route(&mut template, self.pg)?;
            for &(compile, guarantee) in axes {
                let mut spec = template.clone();
                spec.compile_axis = compile;
                spec.guarantee_axis = guarantee;
                spec.profile_name = format!("{}-{}", compile.label(), guarantee.label());
                crate::validate::apply_profile_controls(&mut spec);
                let base = axes.contains(&(CompileAxis::Base, guarantee));
                let rows = self.rows(selected, &spec, base)?;
                campaign.schedule(self, rows)?;
            }
        }
        campaign.manifest.claims.sort();
        campaign.manifest.planned_blocks.sort();
        campaign.selection.descriptive_blocks.sort();
        campaign.persist(self.req)?;
        Ok(campaign)
    }

    fn rows<'a>(
        &self,
        selected: &'a [LoadedCompetitor],
        template: &AdapterTrialSpec,
        base: bool,
    ) -> Result<Vec<PlannedRow<'a>>, MicroError> {
        let mut rows = Vec::new();
        let scenario = &template.scenario;
        let compile = template.compile_axis;
        let guarantee = template.guarantee_axis;
        for comp in selected
            .iter()
            .filter(|c| supports(c, self.req, scenario, compile, guarantee))
        {
            for profile in comp
                .manifest
                .resolve_cell_profiles(compile, guarantee, base)
            {
                for (arm, guard) in arms(comp, scenario, self.req) {
                    let mut spec = template.clone();
                    let shipped = self
                        .shipped
                        .for_axis(compile)
                        .filter(|_| is_first_party_arm_name(&arm));
                    if let Some(bin) = shipped {
                        spec.extra
                            .insert("shipped_bin".into(), bin.path.display().to_string().into());
                    }
                    let profile = comp.scenario_profile(&profile, scenario);
                    let cache = CachePlan::for_trial(self.req, comp, &profile, &mut spec, shipped)?;
                    let mut row = PlannedRow {
                        comp,
                        arm,
                        profile,
                        spec,
                        cache,
                        descriptive_reason: None,
                    };
                    let spec = &mut row.spec;
                    apply_competitor_controls(spec, &comp.manifest.name);
                    spec.concurrency = scenario_concurrency(
                        scenario,
                        self.req.concurrency,
                        comp.manifest.scenarios.get(scenario),
                    );
                    if uses_chrome(comp, scenario, guarantee)
                        && let Some(chrome) = self.chrome
                    {
                        inject_canonical_chrome_env(&mut row.profile.env, chrome);
                        inject_expected_chrome_version_spec(&mut row.spec.extra, chrome);
                    }
                    if let Some(mode) = guard {
                        apply_collie_scenario_spec(&mut row.spec, mode);
                    }
                    if crate::antibot_w8::is_w8_scenario(scenario) {
                        row.spec
                            .extra
                            .insert("w8_arm".into(), row.arm.clone().into());
                        let dims = crate::antibot_w8::resolve_dimensions_from_extra(
                            &row.arm,
                            guarantee,
                            &row.spec.extra,
                        );
                        if let Ok(value) = serde_json::to_value(dims) {
                            row.spec.extra.insert("w8_access_dimensions".into(), value);
                        }
                    }
                    row.descriptive_reason =
                        exclusion(&comp.manifest, scenario, &row.profile, guarantee).or_else(
                            || warmup_exclusion(self.req.lifecycle, self.req.warmup_iterations),
                        );
                    rows.push(row);
                }
            }
        }
        Ok(rows)
    }
}

impl<'a> CampaignPlan<'a> {
    fn schedule(
        &mut self,
        ctx: &PlanningContext<'_>,
        rows: Vec<PlannedRow<'a>>,
    ) -> Result<(), MicroError> {
        let mut keys = BTreeSet::new();
        if let Some(row) = rows.iter().find(|r| !keys.insert(r.key())) {
            return Err(MicroError::InvalidArgument(format!(
                "duplicate arm and allocator for {}: {}/{}",
                row.spec.scenario, row.arm, row.profile.allocator
            )));
        }
        let mut scheduled = BTreeSet::new();
        let mut blocks = BTreeSet::new();
        for (i, candidate) in rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.reference() && row.descriptive_reason.is_none())
        {
            for (j, rival) in rows
                .iter()
                .enumerate()
                .filter(|(_, row)| !row.reference() && row.descriptive_reason.is_none())
            {
                let Some(claim) = pair(ctx, candidate, rival) else {
                    continue;
                };
                scheduled.insert((i, claim.concurrency));
                scheduled.insert((j, claim.concurrency));
                self.manifest.claims.push(claim);
            }
        }
        // Keep the requested work for each tool. Add the reference at a serial
        // rival's ceiling when needed, once per level across all matching peers.
        let mut cells = BTreeMap::<(u32, bool), Vec<PlannedRow<'a>>>::new();
        for (i, mut row) in rows.into_iter().enumerate() {
            for &(_, concurrency) in scheduled.range((i, 0)..=(i, u32::MAX)) {
                let mut peer = row.clone();
                peer.spec.concurrency = concurrency;
                if peer.reference() {
                    blocks.extend(planned_blocks(ctx, &peer));
                }
                cells.entry((concurrency, false)).or_default().push(peer);
            }
            if !scheduled.contains(&(i, row.spec.concurrency)) {
                row.descriptive_reason.get_or_insert_with(|| {
                    "no peer with the same task, guarantees and lifecycle at this concurrency"
                        .into()
                });
                self.selection
                    .descriptive_blocks
                    .extend(
                        planned_blocks(ctx, &row).map(|slot| super::DescriptiveBlock {
                            slot,
                            arm: row.arm.clone(),
                            product: row.comp.manifest.name.clone(),
                            allocator: Some(row.profile.allocator.clone()),
                        }),
                    );
                cells
                    .entry((row.spec.concurrency, true))
                    .or_default()
                    .push(row);
            }
        }
        self.manifest.planned_blocks.extend(blocks);
        for rows in cells.into_values() {
            if let Some(first) = rows.first() {
                self.cells.push(Cell {
                    compile: first.spec.compile_axis,
                    guarantee: first.spec.guarantee_axis,
                    scenario: first.spec.scenario.clone(),
                    rows,
                });
            }
        }
        Ok(())
    }

    fn persist(&self, req: &CompareRequest) -> Result<(), MicroError> {
        if let Some(ledger) = &req.redo_ledger {
            let path = ledger.with_extension("claims.json");
            let raw = std::fs::read(&path).map_err(|source| MicroError::Io {
                context: format!("reading original campaign plan `{}`", path.display()),
                source,
            })?;
            let original: ClaimsManifest =
                serde_json::from_slice(&raw).map_err(|source| MicroError::Json {
                    context: "reading original campaign plan".into(),
                    source,
                })?;
            if self.manifest != original {
                return Err(MicroError::InvalidArgument(
                    "redo would change the predeclared comparison or its planned blocks".into(),
                ));
            }
            let path = ledger.with_extension("profiles.json");
            let raw = std::fs::read(&path).map_err(|source| MicroError::Io {
                context: format!("reading original profile selection `{}`", path.display()),
                source,
            })?;
            let original: super::CampaignSelection =
                serde_json::from_slice(&raw).map_err(|source| MicroError::Json {
                    context: "reading original profile selection".into(),
                    source,
                })?;
            if self.selection != original {
                return Err(MicroError::InvalidArgument(
                    "redo would change the predeclared profile selection".into(),
                ));
            }
        }
        if let Some(out) = req.evidence_path() {
            let path = out.with_extension("claims.json");
            if req
                .redo_ledger
                .as_ref()
                .is_some_and(|p| p.with_extension("claims.json") == path)
            {
                return Ok(());
            }
            write_pretty_json(Some(&path), &self.manifest, "campaign plan")?;
            write_pretty_json(
                Some(&out.with_extension("profiles.json")),
                &self.selection,
                "profile selection",
            )?;
        }
        Ok(())
    }
}

fn pair(
    ctx: &PlanningContext<'_>,
    candidate: &PlannedRow<'_>,
    rival: &PlannedRow<'_>,
) -> Option<PreRegisteredClaim> {
    let lifecycle = ctx.req.lifecycle;
    if matches!(candidate.spec.scenario.as_str(), "browser" | "rendered")
        && expected_lifetime_condition(&candidate.arm, lifecycle)
            != expected_lifetime_condition(&rival.arm, lifecycle)
    {
        return None;
    }
    let concurrency = candidate.spec.concurrency.min(rival.spec.concurrency);
    let at_common_limit = |row: &PlannedRow<'_>| {
        let mut spec = row.spec.clone();
        spec.concurrency = concurrency;
        workload::digest(ctx.req, &spec, lifecycle)
    };
    let digest = at_common_limit(candidate);
    if digest != at_common_limit(rival) {
        return None;
    }
    let spec = &candidate.spec;
    Some(PreRegisteredClaim {
        id: None,
        candidate_arm: candidate.arm.clone(),
        rival_arm: rival.arm.clone(),
        family: spec.scenario.clone(),
        compile_axis: spec.compile_axis,
        guarantee_axis: spec.guarantee_axis,
        concurrency,
        primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
        workload_size: Some(spec.expected_pages),
        workload_digest: Some(digest),
        lifecycle: Some(lifecycle),
        host_hard_hash: Some(ctx.host.to_owned()),
        settings_profile: Some(spec.guarantee_axis.label().to_owned()),
        candidate_allocator: Some(candidate.profile.allocator.clone()),
        rival_allocator: Some(rival.profile.allocator.clone()),
        candidate_build: Some(ctx.commit.to_owned()),
        rival_build: Some(rival.comp.manifest.version.clone()),
    })
}

fn planned_blocks<'a>(
    ctx: &'a PlanningContext<'_>,
    row: &'a PlannedRow<'_>,
) -> impl Iterator<Item = PlannedBlockJoinKey> + 'a {
    let spec = &row.spec;
    let digest = workload::digest(ctx.req, spec, ctx.req.lifecycle);
    let label = spec.guarantee_axis.label();
    let profile = if row.descriptive_reason.is_some() {
        crate::types::descriptive_profile(label)
    } else {
        label.to_owned()
    };
    (0..ctx.req.blocks.max(1)).map(move |block| PlannedBlockJoinKey {
        experiment: ctx.req.campaign.clone(),
        family: Some(spec.scenario.clone()),
        host_hard_hash: ctx.host.to_owned(),
        lifecycle: ctx.req.lifecycle,
        workload_digest: digest.clone(),
        workload_size: Some(spec.expected_pages),
        compile_axis: spec.compile_axis,
        guarantee_axis: spec.guarantee_axis,
        settings_profile: Some(profile.clone()),
        concurrency: spec.concurrency,
        block,
        task_id: "primary".to_owned(),
    })
}
