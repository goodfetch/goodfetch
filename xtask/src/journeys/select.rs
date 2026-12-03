//! The runners' filters for chosen Journey variants (ADR 0063), which `just
//! journeys` hands to `just test`. Variants are chosen by Journey ID,
//! surface, milestone, area and Product: the values of one flag add
//! variants, and different flags intersect; an excluded variant is never
//! chosen. A retired Journey has no variant to choose.
//!
//! Each surface's runner (ADRs 0063 and 0070) gets one filter that matches
//! exactly the chosen variants, as its tests carry them (see `listings`):
//! - nextest (`cli`, `foxhound-cli`, `sdk-rust`, `http-listener`, `mcp-stdio`,
//!   `mcp-http`, `skills`): a filterset on test paths,
//!   `test(/(^|::)journeys::j001::cli$/) | …`;
//! - Vitest (`sdk-typescript`, TypeScript `adapter-*`, TypeScript
//!   `integration-*`): a tag filter, `(J-003 && sdk-typescript) || …`;
//! - pytest (`sdk-python`, Python `adapter-langchain-python` /
//!   `adapter-llamaindex`, `integration-airbyte`): `-m` on the `journey`
//!   marker's keywords.
//!
//! `integration-make` runs only in Make's cloud and has no automated variant
//! (ADR 0070), so it is reported as skipped.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::journey::{FOXHOUND_CLI, JourneyId, Milestone};
use serde::Deserialize;

use crate::junit::{self, Ending};
use crate::runners::Runner;

use super::variants::{Variant, VariantId};

/// Expands aligned `just test-slice` surface aliases (`sdk-ts`, `sdk-py`,
/// `mcp`) into their canonical ADR 0063 Journey surface names.
pub(super) fn expand_surface_aliases(surfaces: &[String]) -> Vec<String> {
    let mut expanded = Vec::new();
    for surface in surfaces {
        match surface.as_str() {
            "sdk-ts" => expanded.push("sdk-typescript".to_owned()),
            "sdk-py" => expanded.push("sdk-python".to_owned()),
            "mcp" => {
                expanded.push("mcp-stdio".to_owned());
                expanded.push("mcp-http".to_owned());
            }
            other => expanded.push(other.to_owned()),
        }
    }
    expanded
}

/// What chooses the variants: an empty list chooses every value.
pub(super) struct Choice {
    pub(super) ids: Vec<JourneyId>,
    pub(super) surfaces: Vec<String>,
    pub(super) milestones: Vec<Milestone>,
    pub(super) areas: Vec<u8>,
    pub(super) products: Vec<Product>,
    pub(super) excluded: Vec<VariantId>,
    pub(super) smoke_only: bool,
}

impl Choice {
    /// The first exclusion that names none of `variants`.
    pub(super) fn unknown_exclusion(&self, variants: &[Variant<'_>]) -> Option<&VariantId> {
        self.excluded
            .iter()
            .find(|excluded| !variants.iter().any(|variant| excluded.names(variant)))
    }

    fn chooses(&self, variant: &Variant<'_>) -> bool {
        let journey = variant.journey;
        (!self.smoke_only || journey.smoke)
            && (self.ids.is_empty() || self.ids.contains(&journey.id))
            && (self.surfaces.is_empty() || self.surfaces.contains(&variant.surface))
            && (self.milestones.is_empty() || self.milestones.contains(&variant.milestone))
            && (self.areas.is_empty() || self.areas.contains(&journey.area))
            && (self.products.is_empty() || self.products.contains(&variant.product()))
            && !self.excluded.iter().any(|excluded| excluded.names(variant))
    }
}

/// The variants `choice` chooses among `variants`.
pub(super) fn chosen<'a>(variants: Vec<Variant<'a>>, choice: &Choice) -> Vec<Variant<'a>> {
    variants
        .into_iter()
        .filter(|variant| choice.chooses(variant))
        .collect()
}

/// The runner that runs a surface's variants (ADRs 0063 and 0070, #1549).
pub(super) fn runner(surface: &str) -> Option<Runner> {
    match surface {
        "cli" | FOXHOUND_CLI | "sdk-rust" | "http-listener" | "mcp-stdio" | "mcp-http"
        | "skills" => Some(Runner::Nextest),
        "sdk-typescript" => Some(Runner::Vitest),
        "sdk-python"
        | "adapter-langchain-python"
        | "adapter-llamaindex"
        | "integration-airbyte" => Some(Runner::Pytest),
        "integration-make" => None,
        other if other.starts_with("adapter-") || other.starts_with("integration-") => {
            Some(Runner::Vitest)
        }
        _ => None,
    }
}

/// Each runner's arguments, as `(runner, argument)` pairs in the runners'
/// order, and the IDs of the variants no runner runs yet.
///
/// When `carried` (from `--listings`) is provided, Vitest also receives the
/// deduplicated, sorted repo-relative file paths carrying the chosen variants
/// alongside `--tags-filter=...` so Vitest skips scanning unrelated test files
/// (`GE5`, `#4383`).
pub(super) fn filters(
    variants: &[Variant<'_>],
    carried: Option<&BTreeMap<String, Vec<(String, String)>>>,
) -> (Vec<(Runner, String)>, Vec<String>) {
    let unrun = variants
        .iter()
        .filter(|variant| runner(&variant.surface).is_none())
        .map(Variant::id)
        .collect();
    let mut arguments = Vec::new();
    for runner in Runner::ALL {
        let of: Vec<&Variant<'_>> = variants
            .iter()
            .filter(|variant| self::runner(&variant.surface) == Some(runner))
            .collect();
        if of.is_empty() {
            continue;
        }
        let joined = |each: fn(&Variant<'_>) -> String, separator: &str| {
            of.iter()
                .map(|variant| each(variant))
                .collect::<Vec<_>>()
                .join(separator)
        };
        match runner {
            Runner::Nextest => {
                arguments.push((runner, format!("--filterset={}", joined(nextest, " | "))));
            }
            Runner::Vitest => {
                arguments.push((runner, format!("--tags-filter={}", joined(vitest, " || "))));
                if let Some(carried) = carried {
                    let mut files = BTreeSet::new();
                    for variant in &of {
                        for (carried_runner, test_id) in
                            carried.get(&variant.id()).into_iter().flatten()
                        {
                            if carried_runner == Runner::Vitest.name()
                                && let Some((file, _)) = test_id.split_once(" > ")
                                && !file.is_empty()
                            {
                                files.insert(file);
                            }
                        }
                    }
                    for file in files {
                        arguments.push((runner, file.to_owned()));
                    }
                }
            }
            // No surface's variants run on Playwright.
            Runner::Playwright => {}
            Runner::Pytest => {
                arguments.push((runner, "-m".to_owned()));
                arguments.push((runner, joined(pytest, " or ")));
            }
        }
    }
    (arguments, unrun)
}

/// `journeys::j001::cli`, the variant's place in a nextest test's path.
fn nextest(variant: &Variant<'_>) -> String {
    format!(
        "test(/(^|::)journeys::{}::{}$/)",
        variant.journey.id.as_str().to_lowercase().replace('-', ""),
        variant.surface.replace('-', "_")
    )
}

fn vitest(variant: &Variant<'_>) -> String {
    format!("({} && {})", variant.journey.id, variant.surface)
}

fn pytest(variant: &Variant<'_>) -> String {
    format!(
        "journey(id=\"{}\", surface=\"{}\")",
        variant.journey.id, variant.surface
    )
}

/// Verified `t2-suite` provenance written by `ci/pre-merge.sh` after a clean
/// non-Rust `t2-suite` pass on the current head (`#4309` `N2`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct T2SmokeProvenance {
    head: String,
    step: String,
    status: String,
    #[serde(default)]
    waived: bool,
    #[serde(default)]
    inventory_fault: bool,
}

/// One non-Rust smoke runner half proved by `t2-suite` on the current head.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SkippedHalf {
    pub(super) runner: Runner,
    pub(super) head: String,
    pub(super) junit_path: PathBuf,
    pub(super) variants: Vec<String>,
}

/// Outcome of checking `t2-suite` evidence for `smoke-journeys` deduplication.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct DedupReport {
    pub(super) skipped: Vec<SkippedHalf>,
    pub(super) fallbacks: Vec<(Option<Runner>, String)>,
}

/// Evaluates verified `t2-suite` evidence in `evidence_dir` against
/// `current_head`, `chosen` smoke variants, and `carried` listing test IDs.
///
/// Only `Runner::Vitest` and `Runner::Pytest` are eligible for deduplication
/// (`Runner::Nextest` always runs in `smoke-journeys`). Individual passing
/// smoke variants are reused even when unrelated `known-failures.toml` or
/// `--observe-t2` waivers exist (`status` in `pass`/`waived`), while failing
/// closed on absent, malformed, stale, failed, inventory-faulted, skipped,
/// failing, or missing smoke variant proofs (`GE5`, `#4383`).
pub(super) fn evaluate_t2_smoke_evidence(
    evidence_dir: &Path,
    current_head: &str,
    chosen: &[Variant<'_>],
    carried: &BTreeMap<String, Vec<(String, String)>>,
) -> DedupReport {
    let mut report = DedupReport::default();
    let provenance_path = evidence_dir.join("provenance.json");
    let raw = match std::fs::read_to_string(&provenance_path) {
        Ok(raw) => raw,
        Err(error) => {
            report.fallbacks.push((
                None,
                format!("cannot read {}: {error}", provenance_path.display()),
            ));
            return report;
        }
    };
    let provenance: T2SmokeProvenance = match serde_json::from_str(&raw) {
        Ok(provenance) => provenance,
        Err(error) => {
            report.fallbacks.push((
                None,
                format!("malformed {}: {error}", provenance_path.display()),
            ));
            return report;
        }
    };
    if provenance.step != "t2-suite" {
        report.fallbacks.push((
            None,
            format!(
                "provenance step is `{}`, expected `t2-suite`",
                provenance.step
            ),
        ));
        return report;
    }
    if provenance.head != current_head {
        report.fallbacks.push((
            None,
            format!(
                "stale t2-suite evidence for head `{}`, current HEAD is `{current_head}`",
                provenance.head
            ),
        ));
        return report;
    }
    if !matches!(provenance.status.as_str(), "pass" | "waived") || provenance.inventory_fault {
        report.fallbacks.push((
            None,
            format!(
                "t2-suite result is not eligible for smoke reuse (status={}, waived={}, inventory_fault={})",
                provenance.status, provenance.waived, provenance.inventory_fault
            ),
        ));
        return report;
    }

    for candidate in [Runner::Vitest, Runner::Pytest] {
        let runner_variants: Vec<&Variant<'_>> = chosen
            .iter()
            .filter(|variant| self::runner(&variant.surface) == Some(candidate))
            .collect();
        if runner_variants.is_empty() {
            continue;
        }
        match verify_runner_variants(evidence_dir, candidate, &runner_variants, carried) {
            Ok(proof) => {
                if !proof.proved.is_empty() {
                    report.skipped.push(SkippedHalf {
                        runner: candidate,
                        head: provenance.head.clone(),
                        junit_path: proof.junit_path.clone(),
                        variants: proof.proved,
                    });
                }
                if !proof.unproved.is_empty() {
                    report.fallbacks.push((
                        Some(candidate),
                        format!(
                            "{} did not pass smoke variant(s): {}",
                            proof.junit_path.display(),
                            proof.unproved.join(", ")
                        ),
                    ));
                }
            }
            Err(reason) => report.fallbacks.push((Some(candidate), reason)),
        }
    }
    report
}

struct RunnerVariantProof {
    junit_path: PathBuf,
    proved: Vec<String>,
    unproved: Vec<String>,
}

fn verify_runner_variants(
    evidence_dir: &Path,
    runner: Runner,
    runner_variants: &[&Variant<'_>],
    carried: &BTreeMap<String, Vec<(String, String)>>,
) -> Result<RunnerVariantProof, String> {
    let junit_path = evidence_dir.join(format!("{}.xml", runner.name()));
    let xml = std::fs::read_to_string(&junit_path)
        .map_err(|error| format!("missing or unreadable {}: {error}", junit_path.display()))?;
    let cases = junit::test_cases(runner.name(), &xml)
        .map_err(|error| format!("invalid JUnit XML {}: {error:#}", junit_path.display()))?;
    if cases.is_empty() {
        return Err(format!("{} contains zero test cases", junit_path.display()));
    }

    let mut passed = BTreeSet::new();
    let mut non_passed = BTreeSet::new();
    for case in &cases {
        let Some(test_id) = junit_case_listing_id(runner, case) else {
            continue;
        };
        match case.ending {
            Ending::Passed => {
                passed.insert(test_id);
            }
            Ending::Skipped | Ending::Failed => {
                non_passed.insert(test_id);
            }
        }
    }

    let mut proved = Vec::new();
    let mut unproved = Vec::new();
    for variant in runner_variants {
        let id = variant.id();
        let tests: Vec<&str> = carried
            .get(&id)
            .into_iter()
            .flatten()
            .filter(|(carried_runner, _)| carried_runner == runner.name())
            .map(|(_, test_id)| test_id.as_str())
            .collect();
        let all_passed = !tests.is_empty()
            && tests
                .iter()
                .all(|test_id| passed.contains(*test_id) && !non_passed.contains(*test_id));
        if all_passed {
            proved.push(id);
        } else {
            unproved.push(id);
        }
    }

    Ok(RunnerVariantProof {
        junit_path,
        proved,
        unproved,
    })
}

/// Formats a JUnit `TestCase` into the canonical listing test ID produced by
/// `journeys::listings::read` for `runner`.
fn junit_case_listing_id(runner: Runner, case: &junit::TestCase) -> Option<String> {
    match runner {
        Runner::Pytest => Some(case.test.clone()),
        Runner::Vitest => {
            let normalized = case.classname.replace('\\', "/");
            let class = normalized.strip_prefix("./").unwrap_or(&normalized);
            if class.is_empty() {
                None
            } else {
                Some(format!("{class} > {}", case.test))
            }
        }
        Runner::Nextest | Runner::Playwright => None,
    }
}

#[cfg(test)]
mod tests {
    use super::runner;
    use crate::runners::Runner;

    #[test]
    fn maps_mcp_skills_adapter_and_integration_surfaces_to_their_runners() {
        let name = |surface| runner(surface).map(Runner::name);
        assert_eq!(name("mcp-stdio"), Some("nextest"));
        assert_eq!(name("mcp-http"), Some("nextest"));
        assert_eq!(name("skills"), Some("nextest"));
        assert_eq!(name("adapter-ai-sdk"), Some("vitest"));
        assert_eq!(name("adapter-mastra"), Some("vitest"));
        assert_eq!(name("adapter-langchain"), Some("vitest"));
        assert_eq!(name("adapter-langchain-python"), Some("pytest"));
        assert_eq!(name("adapter-llamaindex"), Some("pytest"));
        assert_eq!(name("integration-n8n"), Some("vitest"));
        assert_eq!(name("integration-zapier"), Some("vitest"));
        assert_eq!(name("integration-airbyte"), Some("pytest"));
        assert_eq!(name("integration-make"), None);
    }
}
