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

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::journey::{FOXHOUND_CLI, JourneyId, Milestone};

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
fn runner(surface: &str) -> Option<Runner> {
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
pub(super) fn filters(variants: &[Variant<'_>]) -> (Vec<(Runner, String)>, Vec<String>) {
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
