//! Vitest `T2` cost-tier selection rules (`N6`, spec `#4339`): maps changed
//! paths onto the Vitest cost tiers (`hermetic`, `browser`, `container`,
//! `registry`) executed in `T2`. Heavy tiers trigger only on their dedicated
//! path rules (or `everything`), not on Rust executable build-closure changes.

use std::collections::BTreeSet;

use super::RepoPath;
use crate::test_tiers::CostTier;

/// Path triggers that activate the Vitest `browser` cost tier in `T2`
/// (browser/component/Playwright/pin inputs, docs site, or browser-tier tests;
/// spec `#4339` / N6).
fn is_vitest_browser_trigger(path: &RepoPath) -> bool {
    let raw = path.as_str();
    raw == "playwright.config.ts"
        || raw.starts_with("ci/chrome-for-testing")
        || path.is_in("ci/visual")
        || path.is_in("website")
        || raw.ends_with(".test.tsx")
        || raw.starts_with("test-support/typescript/src/vitest-browser")
        || path.is_in("test-support/typescript/tests/fixtures/hover-reset")
        || matches!(
            raw,
            "test-support/typescript/src/browser-state.ts"
                | "test-support/typescript/src/clipped-text.ts"
                | "test-support/typescript/src/cost-tags.ts"
                | "test-support/typescript/src/cost-tags.test.ts"
                | "test-support/typescript/src/docs-samples.ts"
                | "test-support/typescript/src/fixtures.ts"
                | "test-support/typescript/src/journey.ts"
                | "test-support/typescript/src/playwright.ts"
                | "test-support/typescript/src/screen-reader.ts"
                | "test-support/typescript/src/test-env.ts"
                | "test-support/typescript/src/text-spacing.ts"
                | "test-support/typescript/src/visual-config.ts"
                | "test-support/typescript/tests/browser-state-reset.test.ts"
                | "test-support/typescript/tests/fixture-failures.test.ts"
                | "test-support/typescript/tests/hover-reset.test.ts"
                | "test-support/typescript/tests/repeatability.test.ts"
                | "test-support/typescript/tests/trace.test.ts"
                | "test-support/typescript/tests/visual-runs.test.ts"
                | "test-support/typescript/tests/vitest-visual-runs.test.ts"
                | "sdks/typescript/collie/tests/browser-setup.test.ts"
                | "sdks/typescript/collie/tests/cookies-and-storage.test.ts"
                | "sdks/typescript/collie/tests/docs-samples.test.ts"
                | "sdks/typescript/collie/tests/events.test.ts"
                | "sdks/typescript/collie/tests/page.test.ts"
                | "sdks/typescript/collie/tests/product-and-provisioning-errors.test.ts"
                | "sdks/typescript/collie/tests/proxy-and-credentials.test.ts"
                | "sdks/typescript/collie/tests/response-recordings.test.ts"
                | "sdks/typescript/collie/tests/test-engine.test.ts"
                | "sdks/typescript/collie/tests/journeys/J-013.test.ts"
                | "sdks/typescript/collie/tests/journeys/J-043.test.ts"
                | "sdks/typescript/collie/tests/journeys/J-046.test.ts"
                | "sdks/typescript/foxhound/tests/attempt-run.test.ts"
                | "sdks/typescript/foxhound/tests/code-free.test.ts"
                | "sdks/typescript/foxhound/tests/crawl.test.ts"
                | "sdks/typescript/foxhound/tests/datasets.test.ts"
                | "sdks/typescript/foxhound/tests/docs-samples.test.ts"
                | "adapters/collie/ai-sdk/tests/ai-sdk.test.ts"
                | "adapters/collie/ai-sdk/tests/journeys/J-060.test.ts"
                | "adapters/collie/langchain/tests/langchain.test.ts"
                | "adapters/collie/langchain/tests/journeys/J-060.test.ts"
                | "adapters/collie/mastra/tests/mastra.test.ts"
                | "adapters/collie/mastra/tests/journeys/J-060.test.ts"
                | "integrations/collie/core/tests/integration.test.ts"
                | "integrations/foxhound/core/tests/integration.test.ts"
        )
}

/// Path triggers that activate the Vitest `container` cost tier in `T2`
/// (container image pins, n8n/Activepieces harnesses, or container-tier tests;
/// spec `#4339` / N6).
fn is_vitest_container_trigger(path: &RepoPath) -> bool {
    let raw = path.as_str();
    path.is_in("ci/integrations")
        || path.is_in("integrations")
        || matches!(
            raw,
            "test-support/typescript/src/cost-tags.ts"
                | "test-support/typescript/src/cost-tags.test.ts"
                | "test-support/typescript/src/integrations.ts"
                | "test-support/typescript/tests/integrations.test.ts"
        )
}

/// Path triggers that activate the Vitest `registry` cost tier in `T2`
/// (install harnesses, release-age exclusions, Verdaccio registry helpers,
/// package manifests, or lockfile/packaging config; spec `#4339` / N6).
fn is_vitest_registry_trigger(path: &RepoPath) -> bool {
    let raw = path.as_str();
    raw.ends_with(".install.test.ts")
        || path.is_in("ci/release")
        || matches!(
            raw,
            "test-support/typescript/src/cost-tags.ts"
                | "test-support/typescript/src/cost-tags.test.ts"
                | "test-support/typescript/src/install.ts"
                | "docs/release-age-exclusions.toml"
                | "package.json"
                | "pnpm-lock.yaml"
                | "pnpm-workspace.yaml"
        )
        || (path.is_in("sdks/typescript")
            && (raw.ends_with("/package.json") || raw.contains("/tsdown.config.")))
}

pub(super) fn select_vitest_t2_tiers(
    vitest_packages: &BTreeSet<RepoPath>,
    paths: &[RepoPath],
    everything: bool,
) -> BTreeSet<CostTier> {
    if vitest_packages.is_empty() {
        return BTreeSet::new();
    }
    let mut tiers = BTreeSet::from([CostTier::Hermetic]);
    if everything {
        tiers.extend(CostTier::VITEST_HEAVY_TIERS);
        return tiers;
    }
    if paths.iter().any(is_vitest_browser_trigger) {
        tiers.insert(CostTier::Browser);
    }
    if paths.iter().any(is_vitest_container_trigger) {
        tiers.insert(CostTier::Container);
    }
    if paths.iter().any(is_vitest_registry_trigger) {
        tiers.insert(CostTier::Registry);
    }
    tiers
}
