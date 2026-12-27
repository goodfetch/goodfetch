//! Authoritative input matching for `xtask codegen` (`xtask codegen
//! --matching-inputs`, ADR 0135's note of 2026-11-29).
//!
//! `ci/merge-pr.sh` feeds the deduplicated repository-relative paths changed on
//! both sides of a clean merge with the base's tip to `xtask codegen
//! --matching-inputs`. When nothing matches, `just merge` skips `just codegen`
//! (and `xtask codegen --check` in `gate lint` still enforces the invariant).
//!
//! Path constants defined by codegen modules are imported directly so this
//! predicate cannot drift from `xtask codegen`. When a rule is uncertain,
//! prefer matching (false positive -> runs `just codegen`) over missing a real
//! input (false negative -> `gate lint` fails).

use std::io::{self, BufRead};

use anyhow::{Context as _, Result};

use crate::{compat, deploy_templates, features, license_allowlist, products, register, wording};

/// Fixed files and folders `xtask codegen` reads directly or builds through
/// Cargo, besides the per-module slices and structural rules checked in
/// [`is_input`].
const FIXED_INPUTS: [&str; 51] = [
    // Workspace manifests, lockfiles, toolchain, cargo-deny, license allowlist
    // and typed Quality register.
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "pnpm-lock.yaml",
    "uv.lock",
    super::DENY,
    super::deny::COLLIE,
    license_allowlist::PATH,
    register::MANIFEST,
    wording::LIST,
    // `xtask` codegen implementation and the helpers it imports.
    "xtask/Cargo.toml",
    "xtask/src/main.rs",
    "xtask/src/advisories.rs",
    "xtask/src/codegen.rs",
    "xtask/src/codegen",
    "xtask/src/features.rs",
    "xtask/src/features",
    "xtask/src/compat.rs",
    "xtask/src/compat",
    "xtask/src/deploy_templates.rs",
    "xtask/src/docs_samples.rs",
    "xtask/src/docs_samples",
    "xtask/src/journeys.rs",
    "xtask/src/journeys",
    "xtask/src/license_allowlist.rs",
    "xtask/src/markdown.rs",
    "xtask/src/product_version.rs",
    "xtask/src/products.rs",
    "xtask/src/register.rs",
    "xtask/src/register",
    "xtask/src/release_suite.rs",
    "xtask/src/release_suite",
    "xtask/src/rust_source.rs",
    "xtask/src/rust_source",
    "xtask/src/tree.rs",
    "xtask/src/wording.rs",
    "xtask/src/wording",
    // Protocol, counted work, test support (`goodfetch-test-env`), CDP,
    // lent commands, launch arguments, identity profile, IANA special-purpose
    // registries.
    "crates/goodfetch-protocol",
    "crates/goodfetch-counted-work",
    "crates/goodfetch-test-support",
    "crates/goodfetch-identity-profile",
    super::cdp::PROTOCOL,
    "crates/goodfetch-cdp/Cargo.toml",
    super::lent_commands::TABLE,
    super::launch_args::EXAMPLE_SOURCE,
    "crates/goodfetch-page/Cargo.toml",
    super::special_purpose::FOLDER,
    super::rust::MANIFEST,
    deploy_templates::DIGESTS_FILE,
    super::adapters::DATASET_PAGE,
    super::adapters::LANGCHAIN_TOOLS,
];

/// Executable CLI sources (`goodfetch-foxhound`'s `command-lines` example) and
/// Product manifests read by `product_version` and `codegen::executables`.
const EXECUTABLE_INPUTS: [&str; 7] = [
    concat!(products::collie_folder!(), "/Cargo.toml"),
    concat!(products::collie_folder!(), "/src/executable.rs"),
    concat!(products::collie_folder!(), "/src/executable"),
    super::rust::FOXHOUND_MANIFEST,
    concat!(products::foxhound_folder!(), "/src/executable.rs"),
    concat!(products::foxhound_folder!(), "/src/executable"),
    concat!(products::foxhound_folder!(), "/examples/command-lines.rs"),
];

/// Feature inventory, skills and compatibility inputs outside crates.
const CATALOG_AND_COMPAT_INPUTS: [&str; 9] = [
    super::skills::SOURCES,
    features::AREAS,
    features::ROWS,
    features::STORIES,
    features::MATRIX,
    features::SINKS_FILE,
    compat::RELEASES,
    compat::jobs::CHECKS,
    compat::jobs::EXCLUSIONS,
];

/// Whether `path` (relative to the repository root) is an input of
/// `xtask codegen`.
pub(crate) fn is_input(path: &str) -> bool {
    // Git C-quotes paths containing `"`, `\`, or control characters even under
    // `core.quotePath=false`; treat any C-quoted path as a conservative match
    // so the gate fails open rather than skipping `just codegen`.
    if path.starts_with('"') {
        return true;
    }
    let normalized = path.replace('\\', "/");
    let path = normalized
        .strip_prefix("./")
        .unwrap_or(&normalized)
        .trim_end_matches('/');
    if path.is_empty() {
        return false;
    }

    if FIXED_INPUTS
        .iter()
        .chain(EXECUTABLE_INPUTS.iter())
        .chain(CATALOG_AND_COMPAT_INPUTS.iter())
        .chain(super::launch_args::ENGINE_SOURCES.iter())
        .copied()
        .chain(
            deploy_templates::COMPOSE_SOURCES
                .iter()
                .map(|(_, src)| *src),
        )
        .chain(super::facts::source_paths())
        .any(|input| matches_path_or_folder(path, input))
    {
        return true;
    }

    // `deny::foxhound_crates` walks `crates/foxhound/` for subdirectories
    // holding a `Cargo.toml`.
    if matches_path_or_folder(path, super::deny::FOXHOUND_CRATES) && file_name(path) == "Cargo.toml"
    {
        return true;
    }

    // `plugin_suites` embeds every `conformance/<suite>/cases.toml`.
    if is_conformance_cases(path) {
        return true;
    }

    // `features::adapter` scans `adapters/{collie,foxhound}/*/{package.json,pyproject.toml}`.
    if matches_path_or_folder(path, features::ADAPTERS)
        && features::ADAPTER_MANIFESTS.contains(&file_name(path))
    {
        return true;
    }

    // `features::integration` scans `integrations/{collie,foxhound}/*/integration.toml`.
    if matches_path_or_folder(path, features::INTEGRATIONS)
        && file_name(path) == features::INTEGRATION_MANIFEST
    {
        return true;
    }

    false
}

/// Filters repository-relative paths read line-by-line from `reader` down to
/// those matching [`is_input`].
fn matching(reader: impl BufRead) -> Result<Vec<String>> {
    let mut matched = Vec::new();
    for line in reader.lines() {
        let line = line.context("reading paths from stdin")?;
        if !line.is_empty() && is_input(&line) {
            matched.push(line);
        }
    }
    Ok(matched)
}

/// Reads repository-relative paths from stdin and returns those matching
/// [`is_input`].
pub(crate) fn matching_stdin() -> Result<Vec<String>> {
    let stdin = io::stdin();
    matching(stdin.lock())
}

fn matches_path_or_folder(path: &str, entry: &str) -> bool {
    let entry = entry.trim_end_matches('/');
    path == entry
        || path
            .strip_prefix(entry)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn is_conformance_cases(path: &str) -> bool {
    let Some(rest) = path
        .strip_prefix(super::plugin_suites::CONFORMANCE_DIR)
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return false;
    };
    let Some((suite, file)) = rest.split_once('/') else {
        return false;
    };
    !suite.is_empty() && file == super::plugin_suites::CASES_FILE
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use rstest::rstest;

    use super::{is_input, matching};

    #[rstest]
    #[case::protocol_source("crates/goodfetch-protocol/src/catalog.rs", true)]
    #[case::counted_work("crates/goodfetch-counted-work/src/lib.rs", true)]
    #[case::test_support("crates/goodfetch-test-support/src/canaries.rs", true)]
    #[case::cdp_protocol("crates/goodfetch-cdp/protocol.json", true)]
    #[case::lent_command_table("crates/goodfetch-page/src/lending/command_table.json", true)]
    #[case::launch_args_example("crates/goodfetch-page/examples/launch-arguments.rs", true)]
    #[case::launch_args_engine("crates/goodfetch-page/src/cdp/launch/arguments.rs", true)]
    #[case::fingerprint_method("crates/goodfetch-page/src/fingerprint_method.rs", true)]
    #[case::launch_args_pinned_download("crates/goodfetch-engine/src/pinned_download.rs", true)]
    #[case::iana_registry("crates/goodfetch-engine/iana/iana-ipv4-special-registry-1.csv", true)]
    #[case::fact_dispatch_target("crates/goodfetch-engine/src/rpc.rs", true)]
    #[case::fact_collie_pins("crates/goodfetch-collie/src/pins.json", true)]
    #[case::fact_lightpanda_pins(
        "crates/foxhound/goodfetch-fetch-tier/src/light_browser/pins.json",
        true
    )]
    #[case::collie_executable("crates/goodfetch-collie/src/executable/daemon.rs", true)]
    #[case::foxhound_executable(
        "crates/foxhound/goodfetch-foxhound/src/executable/crawl_start.rs",
        true
    )]
    #[case::foxhound_new_crate_manifest("crates/foxhound/goodfetch-new-crate/Cargo.toml", true)]
    #[case::foxhound_sink_manifest("crates/foxhound/sinks/goodfetch-sink-foo/Cargo.toml", true)]
    #[case::sinks_toml("crates/foxhound/goodfetch-sink/sinks.toml", true)]
    #[case::deploy_digests("packaging/deploy/image-digests.toml", true)]
    #[case::deploy_seccomp("packaging/oci/seccomp-profile.json", true)]
    #[case::conformance_cases("conformance/two-copies/cases.toml", true)]
    #[case::skills_file("skills/collie/SKILL.md", true)]
    #[case::scope_matrix("docs/adr/0037-v1-scope-matrix.md", true)]
    #[case::features_story("features/stories/01.toml", true)]
    #[case::adapter_manifest("adapters/collie/langchain/package.json", true)]
    #[case::foxhound_dataset_page("adapters/foxhound/shared/_dataset_page.py", true)]
    #[case::langchain_tools("adapters/shared/_langchain_tools.py", true)]
    #[case::integration_manifest("integrations/foxhound/n8n/integration.toml", true)]
    #[case::compat_releases("compat/releases.toml", true)]
    #[case::compat_skew_checks("compat/skew-checks.toml", true)]
    #[case::deny_toml("deny.toml", true)]
    #[case::collie_deny("ci/deny/collie.toml", true)]
    #[case::license_allowlist("license-allowlist.toml", true)]
    #[case::pnpm_lock("pnpm-lock.yaml", true)]
    #[case::uv_lock("uv.lock", true)]
    #[case::xtask_codegen("xtask/src/codegen/typescript.rs", true)]
    #[case::xtask_release_suite("xtask/src/release_suite/skew.rs", true)]
    #[case::xtask_markdown("xtask/src/markdown.rs", true)]
    #[case::xtask_journeys("xtask/src/journeys/variants.rs", true)]
    #[case::wording_list("wording.toml", true)]
    #[case::identity_profile("crates/goodfetch-identity-profile/src/lib.rs", true)]
    #[case::git_c_quoted_path("\"skills/a\\\"b.md\"", true)]
    #[case::path_with_spaces("skills/my skill/SKILL.md", true)]
    #[case::leading_space_not_trimmed(" crates/goodfetch-protocol/src/lib.rs", false)]
    #[case::unrelated_adr("docs/adr/0135-while-the-repository-is-private.md", false)]
    #[case::unrelated_engine_file("crates/goodfetch-engine/src/scheduler.rs", false)]
    #[case::unrelated_page_file("crates/goodfetch-page/src/navigation.rs", false)]
    #[case::unrelated_foxhound_source("crates/foxhound/goodfetch-fetch-tier/src/lib.rs", false)]
    #[case::unrelated_sdk_source("sdks/typescript/collie-client/src/caller.ts", false)]
    #[case::unrelated_adapter_source("adapters/collie/langchain/src/index.ts", false)]
    #[case::unrelated_conformance_test("conformance/mcp/tests/conformance.test.ts", false)]
    #[case::unrelated_ci_script("ci/merge-pr.sh", false)]
    #[case::unrelated_xtask_file("xtask/src/dco.rs", false)]
    #[case::similar_prefix_not_a_match("skills-extra/foo.md", false)]
    fn classifies_codegen_inputs(#[case] path: &str, #[case] expected: bool) {
        assert_eq!(is_input(path), expected, "{path}");
    }

    #[test]
    fn matching_filters_stdin_lines() {
        let input = Cursor::new(concat!(
            "\n",
            "ci/merge-pr.sh\n",
            "crates/goodfetch-protocol/src/lib.rs\n",
            " crates/goodfetch-protocol/src/lib.rs\n",
            "crates/goodfetch-engine/src/scheduler.rs\n",
            "skills/collie/SKILL.md\n",
            "skills/my skill/SKILL.md\n",
            "\"skills/a\\\"b.md\"\n",
        ));
        let matched = matching(input).unwrap();
        assert_eq!(
            matched,
            vec![
                "crates/goodfetch-protocol/src/lib.rs".to_owned(),
                "skills/collie/SKILL.md".to_owned(),
                "skills/my skill/SKILL.md".to_owned(),
                "\"skills/a\\\"b.md\"".to_owned(),
            ]
        );
    }
}
