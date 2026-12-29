//! The dependency-direction check: `goodfetch-test-support` depends on no
//! Goodfetch crate and is only ever a dev-dependency (ADR 0062);
//! `goodfetch-test-lazyfs` (`publish = false`, ADR 0060) depends on no
//! Goodfetch crate but `goodfetch-test-support` and is only ever a
//! dev-dependency; `goodfetch-test-client` depends on no Goodfetch crate but
//! `goodfetch-protocol` and `goodfetch-test-support`, is only ever a
//! dev-dependency and is never taken by `goodfetch-protocol` (ADR 0062's
//! note of 2026-11-07); a test adapter crate, such as
//! `goodfetch-simulation` (ADR 0060) or `goodfetch-scripted-model`, is only
//! ever a dev-dependency, has `publish = false`, and no crate among its
//! dependencies names it under its `src/`, where its unit tests live, while
//! their integration tests and any other crate's unit tests may (ADR 0125;
//! the fixture's `goodfetch-model-provider` and `goodfetch-repair`); the Proving
//! ground depends on no engine crate, nor on `goodfetch-conformance` or
//! `goodfetch-protocol`; `goodfetch-conformance` depends only on
//! `goodfetch-protocol` (ADR 0032, STYLE.md); `xtask` builds no Goodfetch
//! crate but `goodfetch-protocol` (ADR 0072); `goodfetch-runtime` depends on
//! no Goodfetch crate, and the test helpers and the Proving ground take it
//! (ADR 0081). The fixture's members all take
//! `goodfetch-workspace-hack`, which no rule counts (ADR 0094).
//! Covers: story:1-107
//! Covers: story:1-67

use rstest::rstest;

use crate::common::workspace::{Workspace, finding};

/// The fixture as it is passes, the Scripted model taken by its
/// dependency's integration tests and by another crate's unit tests
/// included.
#[test]
fn test_support_taken_only_as_a_dev_dependency_passes() {
    let workspace = Workspace::from_fixture("dependency-direction");

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::normal_dependency("engine-normal-dependency.toml")]
#[case::build_dependency("engine-build-dependency.toml")]
fn test_support_outside_dev_dependencies_fails(#[case] manifest: &str) {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        &format!("dependency-direction-cases/{manifest}"),
        "crates/goodfetch-engine/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("test-support-not-dev-only", "goodfetch-engine")]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn test_support_depending_on_a_goodfetch_crate_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        "dependency-direction-cases/test-support-depends-on-engine.toml",
        "crates/goodfetch-test-support/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "test-support-depends-on-goodfetch",
            "goodfetch-test-support"
        )]
    );
    assert_eq!(outcome.code, 1);
}

/// Every crate that builds a runtime takes `goodfetch-runtime`, the test
/// helpers and the Proving ground included, so it depends on no Goodfetch
/// crate itself (ADR 0081).
#[test]
fn runtime_depending_on_a_goodfetch_crate_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        "dependency-direction-cases/runtime-depends-on-engine.toml",
        "crates/goodfetch-runtime/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("runtime-depends-on-goodfetch", "goodfetch-runtime")]
    );
    assert_eq!(outcome.code, 1);
}

/// Every crate that needs interrupted-state locks or atomics takes
/// `goodfetch-sync`, the confinement helpers and the Proving ground included,
/// so it depends on no Goodfetch crate itself (ADRs 0060 and 0148).
#[test]
fn sync_depending_on_a_goodfetch_crate_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        "dependency-direction-cases/sync-depends-on-engine.toml",
        "crates/goodfetch-sync/Cargo.toml",
    );
    workspace.write("crates/goodfetch-sync/src/lib.rs", b"");

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("sync-depends-on-goodfetch", "goodfetch-sync")]
    );
    assert_eq!(outcome.code, 1);
}

/// Covers: story:2-42
#[rstest]
#[case::engine("proving-ground-depends-on-engine.toml")]
#[case::conformance("proving-ground-depends-on-conformance.toml")]
#[case::protocol("proving-ground-depends-on-protocol.toml")]
#[case::protocol_as_a_build_dependency("proving-ground-build-depends-on-protocol.toml")]
#[case::engine_as_a_dev_dependency("proving-ground-dev-depends-on-engine.toml")]
#[case::test_client_as_a_dev_dependency("proving-ground-dev-depends-on-test-client.toml")]
fn proving_ground_depending_on_a_goodfetch_crate_fails(#[case] manifest: &str) {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        &format!("dependency-direction-cases/{manifest}"),
        "proving-ground/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "proving-ground-depends-on-goodfetch",
            "goodfetch-proving-ground"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn test_client_depending_on_more_than_the_protocol_and_test_support_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        "dependency-direction-cases/test-client-depends-on-engine.toml",
        "crates/goodfetch-test-client/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "test-client-depends-on-more-than-protocol",
            "goodfetch-test-client"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::normal_dependency("engine-normal-depends-on-test-client.toml")]
#[case::build_dependency("engine-build-depends-on-test-client.toml")]
fn test_client_outside_dev_dependencies_fails(#[case] manifest: &str) {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        &format!("dependency-direction-cases/{manifest}"),
        "crates/goodfetch-engine/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("test-client-not-dev-only", "goodfetch-engine")]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::normal_dependency("engine-normal-depends-on-simulation.toml")]
#[case::build_dependency("engine-build-depends-on-simulation.toml")]
fn simulation_outside_dev_dependencies_fails(#[case] manifest: &str) {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        &format!("dependency-direction-cases/{manifest}"),
        "crates/goodfetch-engine/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("test-adapter-not-dev-only", "goodfetch-engine")]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn scripted_model_outside_dev_dependencies_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        "dependency-direction-cases/protocol-depends-on-scripted-model.toml",
        "crates/goodfetch-protocol/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("test-adapter-not-dev-only", "goodfetch-protocol")]
    );
    assert_eq!(outcome.code, 1);
}

/// A test adapter is never published: `publish = false`, not left unset nor
/// naming a registry.
#[rstest]
#[case::publish_unset("scripted-model-publish-unset.toml")]
#[case::publish_to_a_registry("scripted-model-publish-to-registry.toml")]
fn test_adapter_without_publish_false_fails(#[case] manifest: &str) {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        &format!("dependency-direction-cases/{manifest}"),
        "crates/goodfetch-scripted-model/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "test-adapter-published",
            "goodfetch-scripted-model"
        )]
    );
    assert_eq!(outcome.code, 1);
}

/// A unit test of a crate the adapter depends on, here through
/// `goodfetch-model-provider`, would link two copies of that crate: the
/// crate's `src/` never names the adapter, under its own name or the one
/// its manifest gives it.
#[rstest]
#[case::by_its_name(
    "engine-dev-depends-on-scripted-model.toml",
    "#[cfg(test)]\nmod tests {\n    use goodfetch_scripted_model::ScriptedModel;\n}\n"
)]
#[case::by_its_manifests_name(
    "engine-dev-depends-on-scripted-model-renamed.toml",
    "#[cfg(test)]\nmod tests {\n    use scripted::ScriptedModel;\n}\n"
)]
fn test_adapter_in_a_unit_test_of_its_dependency_fails(
    #[case] manifest: &str,
    #[case] source: &str,
) {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        &format!("dependency-direction-cases/{manifest}"),
        "crates/goodfetch-engine/Cargo.toml",
    );
    workspace.write(
        "crates/goodfetch-engine/src/tests.rs",
        format!("//! Fixture engine tests.\n\n{source}").as_bytes(),
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "test-adapter-in-unit-tests-of-its-dependency",
            "crates/goodfetch-engine/src/tests.rs"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn protocol_taking_test_client_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        "dependency-direction-cases/protocol-dev-depends-on-test-client.toml",
        "crates/goodfetch-protocol/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("protocol-takes-test-client", "goodfetch-protocol")]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn conformance_depending_on_more_than_the_protocol_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        "dependency-direction-cases/conformance-depends-on-engine.toml",
        "crates/goodfetch-conformance/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "conformance-depends-on-more-than-protocol",
            "goodfetch-conformance"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::normal_dependency("xtask-depends-on-engine.toml")]
#[case::build_dependency("xtask-build-depends-on-engine.toml")]
fn xtask_building_a_goodfetch_crate_fails(#[case] manifest: &str) {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.add_fixture_file(
        &format!("dependency-direction-cases/{manifest}"),
        "xtask/Cargo.toml",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("xtask-builds-a-goodfetch-crate", "xtask")]
    );
    assert_eq!(outcome.code, 1);
}

const ENGINE_ROOT: &str = "crates/goodfetch-engine/src/lib.rs";

/// Outside `crates/foxhound/`, only `goodfetch-protocol` and `xtask` name
/// the protocol's `foxhound` module (ADR 0099), in product code, tests and
/// benches alike.
#[rstest]
#[case::through_use(ENGINE_ROOT, "use goodfetch_protocol::foxhound::crawl::CRAWL_START;\n")]
#[case::inside_a_use_group(ENGINE_ROOT, "use goodfetch_protocol::{catalog::Product, foxhound};\n")]
#[case::through_a_qualified_path(
    ENGINE_ROOT,
    "pub fn name() -> &'static str {\n    goodfetch_protocol::foxhound::crawl::CRAWL_START.name\n}\n"
)]
#[case::inside_a_macro(
    ENGINE_ROOT,
    "pub fn log() {\n    tracing::info!(name = goodfetch_protocol::foxhound::crawl::CRAWL_START.name);\n}\n"
)]
#[case::under_the_crates_other_name(
    ENGINE_ROOT,
    "use goodfetch_protocol as protocol;\n\npub fn name() -> &'static str {\n    protocol::foxhound::crawl::CRAWL_START.name\n}\n"
)]
#[case::under_the_other_name_a_use_group_gives(
    ENGINE_ROOT,
    "use goodfetch_protocol::{self as protocol, catalog::Product};\n\npub fn name() -> &'static str {\n    protocol::foxhound::crawl::CRAWL_START.name\n}\n"
)]
#[case::through_a_glob_of_the_crates_root(ENGINE_ROOT, "use goodfetch_protocol::*;\n")]
#[case::through_a_glob_inside_a_use_group(
    ENGINE_ROOT,
    "use goodfetch_protocol::{catalog::Product, *};\n"
)]
#[case::in_a_test(
    "crates/goodfetch-engine/tests/it/main.rs",
    "use goodfetch_protocol::foxhound::settings::PROVENANCE_LOG;\n"
)]
#[case::in_a_bench(
    "crates/goodfetch-engine/benches/messages.rs",
    "use goodfetch_protocol::foxhound::crawl::CRAWL_START;\n"
)]
fn crate_outside_foxhound_naming_the_foxhound_module_fails(
    #[case] file: &str,
    #[case] source: &str,
) {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        file,
        format!("//! Fixture engine crate.\n\n{source}").as_bytes(),
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("names-foxhound-module", file)]
    );
    assert_eq!(outcome.code, 1);
}

/// A name the crate's root gives the protocol's crate is a way to the module
/// from every file of the crate.
#[test]
fn crate_outside_foxhound_naming_the_foxhound_module_under_a_name_another_file_gives_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        ENGINE_ROOT,
        b"//! Fixture engine crate.\n\npub(crate) use goodfetch_protocol as protocol;\n\nmod other;\n",
    );
    workspace.write(
        "crates/goodfetch-engine/src/other.rs",
        b"//! Fixture module.\n\nuse crate::protocol::foxhound::crawl::CRAWL_START;\n",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "names-foxhound-module",
            "crates/goodfetch-engine/src/other.rs"
        )],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

/// A manifest may rename the dependency (`package = "goodfetch-protocol"`):
/// the name it gives is the crate's in that package's code.
#[test]
fn crate_outside_foxhound_naming_the_foxhound_module_under_its_manifests_name_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        "crates/goodfetch-engine/Cargo.toml",
        b"[package]\nname = \"goodfetch-engine\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\ngoodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\nwire-types = { package = \"goodfetch-protocol\", path = \"../goodfetch-protocol\" }\n",
    );
    workspace.write(
        ENGINE_ROOT,
        b"//! Fixture engine crate.\n\nuse wire_types::foxhound::crawl::CRAWL_START;\n",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("names-foxhound-module", ENGINE_ROOT)],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

/// The generated names of what only Foxhound carries are how a Collie
/// engine refuses them (ADR 0087): they are not the module.
#[test]
fn crate_outside_foxhound_naming_the_generated_names_passes() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        ENGINE_ROOT,
        b"//! Fixture engine crate.\n\nuse goodfetch_protocol::catalog::*;\nuse goodfetch_protocol::foxhound_names;\n\n/// Foxhound's, a word and no path.\npub fn foxhound() -> usize {\n    foxhound_names::OPERATIONS.len()\n}\n",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

/// `goodfetch-protocol` defines the module, `xtask` reads it for codegen and
/// Foxhound's crates are whom it is for.
#[rstest]
#[case::the_protocol("crates/goodfetch-protocol/tests/it/main.rs")]
#[case::xtask("xtask/src/lib.rs")]
#[case::a_crate_of_foxhound("crates/foxhound/goodfetch-crawl/src/lib.rs")]
fn crate_that_may_name_the_foxhound_module_passes(#[case] file: &str) {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\"crates/goodfetch-*\", \"crates/foxhound/goodfetch-*\", \"proving-ground\", \"xtask\"]\n",
    );
    workspace.write(
        "crates/foxhound/goodfetch-crawl/Cargo.toml",
        b"[package]\nname = \"goodfetch-crawl\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\ngoodfetch-workspace-hack = { path = \"../../goodfetch-workspace-hack\" }\n",
    );
    workspace.write(
        "crates/foxhound/goodfetch-crawl/src/lib.rs",
        b"//! Fixture crate of Foxhound.\n",
    );
    workspace.write(
        file,
        b"//! Fixture.\n\nuse goodfetch_protocol::foxhound::crawl::CRAWL_START;\n",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

/// `goodfetch-dev-workspace-hack` unifies dev/test code-side features (ADR
/// 0094): every non-protocol member may take it in `[dev-dependencies]`,
/// including `goodfetch-runtime`, which takes no other Goodfetch crate.
#[test]
fn dev_workspace_hack_in_dev_dependencies_of_runtime_passes() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        "crates/goodfetch-dev-workspace-hack/Cargo.toml",
        b"[package]\nname = \"goodfetch-dev-workspace-hack\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n",
    );
    workspace.write(
        "crates/goodfetch-dev-workspace-hack/src/lib.rs",
        b"//! Fixture dev workspace-hack.\n",
    );
    workspace.write(
        "crates/goodfetch-runtime/Cargo.toml",
        b"[package]\nname = \"goodfetch-runtime\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\ngoodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\n\n[dev-dependencies]\ngoodfetch-dev-workspace-hack = { path = \"../goodfetch-dev-workspace-hack\" }\n",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[test]
fn dev_workspace_hack_outside_dev_dependencies_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        "crates/goodfetch-dev-workspace-hack/Cargo.toml",
        b"[package]\nname = \"goodfetch-dev-workspace-hack\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n",
    );
    workspace.write(
        "crates/goodfetch-dev-workspace-hack/src/lib.rs",
        b"//! Fixture dev workspace-hack.\n",
    );
    workspace.write(
        "crates/goodfetch-engine/Cargo.toml",
        b"[package]\nname = \"goodfetch-engine\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\ngoodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\ngoodfetch-dev-workspace-hack = { path = \"../goodfetch-dev-workspace-hack\" }\ngoodfetch-protocol = { path = \"../goodfetch-protocol\" }\n",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "dev-workspace-hack-not-dev-only",
            "goodfetch-engine"
        )],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn protocol_taking_dev_workspace_hack_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        "crates/goodfetch-dev-workspace-hack/Cargo.toml",
        b"[package]\nname = \"goodfetch-dev-workspace-hack\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n",
    );
    workspace.write(
        "crates/goodfetch-dev-workspace-hack/src/lib.rs",
        b"//! Fixture dev workspace-hack.\n",
    );
    workspace.write(
        "crates/goodfetch-protocol/Cargo.toml",
        b"[package]\nname = \"goodfetch-protocol\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\ngoodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\n\n[dev-dependencies]\ngoodfetch-dev-workspace-hack = { path = \"../goodfetch-dev-workspace-hack\" }\n",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "protocol-takes-dev-workspace-hack",
            "goodfetch-protocol"
        )],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn shipped_crate_depending_on_mcp_fixture_server_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\n  \"crates/goodfetch-*\",\n  \"conformance/mcp/fixture-server\",\n  \"proving-ground\",\n  \"xtask\",\n]\n",
    );
    workspace.write(
        "conformance/mcp/fixture-server/Cargo.toml",
        b"[package]\nname = \"goodfetch-mcp-fixture-server\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n",
    );
    workspace.write(
        "conformance/mcp/fixture-server/src/lib.rs",
        b"//! Fixture MCP conformance server.\n",
    );
    workspace.write(
        "crates/goodfetch-engine/Cargo.toml",
        b"[package]\nname = \"goodfetch-engine\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\ngoodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\ngoodfetch-protocol = { path = \"../goodfetch-protocol\" }\ngoodfetch-mcp-fixture-server = { path = \"../../conformance/mcp/fixture-server\" }\n",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "mcp-fixture-server-not-dev-only",
            "goodfetch-engine"
        )],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn published_mcp_fixture_server_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\n  \"crates/goodfetch-*\",\n  \"conformance/mcp/fixture-server\",\n  \"proving-ground\",\n  \"xtask\",\n]\n",
    );
    workspace.write(
        "conformance/mcp/fixture-server/Cargo.toml",
        b"[package]\nname = \"goodfetch-mcp-fixture-server\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    );
    workspace.write(
        "conformance/mcp/fixture-server/src/lib.rs",
        b"//! Fixture MCP conformance server.\n",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "mcp-fixture-server-published",
            "goodfetch-mcp-fixture-server"
        )],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn goodfetch_bench_may_name_foxhound_module_while_product_crates_still_fail() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\n  \"crates/goodfetch-*\",\n  \"goodfetch-bench\",\n  \"proving-ground\",\n  \"xtask\",\n]\n",
    );
    workspace.write(
        "goodfetch-bench/Cargo.toml",
        b"[package]\nname = \"goodfetch-bench\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\ngoodfetch-protocol = { path = \"../crates/goodfetch-protocol\" }\n",
    );
    workspace.write(
        "goodfetch-bench/src/lib.rs",
        b"//! Fixture bench crate.\n\npub fn uses_foxhound_protocol() { let _ = goodfetch_protocol::foxhound::MARKER; }\n",
    );

    let clean = workspace.xtask(&["dependency-direction"]);
    assert_eq!(clean.findings(), vec![], "{}", clean.stderr);
    assert_eq!(clean.code, 0);

    workspace.write(
        "crates/goodfetch-engine/src/leak.rs",
        b"//! Product crate leaking foxhound protocol.\n\npub fn leak() { let _ = goodfetch_protocol::foxhound::MARKER; }\n",
    );
    let violated = workspace.xtask(&["dependency-direction"]);
    assert_eq!(
        violated.findings(),
        vec![finding(
            "names-foxhound-module",
            "crates/goodfetch-engine/src/leak.rs"
        )],
        "{}",
        violated.stderr
    );
    assert_eq!(violated.code, 1);
}

#[test]
fn product_crate_depending_on_goodfetch_bench_or_publishing_it_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\n  \"crates/goodfetch-*\",\n  \"goodfetch-bench\",\n  \"proving-ground\",\n  \"xtask\",\n]\n",
    );
    workspace.write(
        "goodfetch-bench/Cargo.toml",
        b"[package]\nname = \"goodfetch-bench\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    );
    workspace.write("goodfetch-bench/src/lib.rs", b"//! Fixture bench crate.\n");
    workspace.write(
        "crates/goodfetch-engine/Cargo.toml",
        b"[package]\nname = \"goodfetch-engine\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\ngoodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\ngoodfetch-protocol = { path = \"../goodfetch-protocol\" }\ngoodfetch-bench = { path = \"../../goodfetch-bench\" }\n",
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding("bench-not-shipped", "goodfetch-engine"),
            finding("bench-published", "goodfetch-bench"),
        ],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

fn write_test_lazyfs(workspace: &Workspace, manifest: &str) {
    workspace.write(
        "crates/goodfetch-test-lazyfs/Cargo.toml",
        manifest.as_bytes(),
    );
    workspace.write(
        "crates/goodfetch-test-lazyfs/src/lib.rs",
        b"//! Fixture LazyFS test helper.\n",
    );
}

const VALID_TEST_LAZYFS_MANIFEST: &str = concat!(
    "[package]\n",
    "name = \"goodfetch-test-lazyfs\"\n",
    "version = \"0.0.0\"\n",
    "edition = \"2024\"\n",
    "publish = false\n",
    "\n",
    "[dependencies]\n",
    "goodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\n",
    "goodfetch-test-support = { path = \"../goodfetch-test-support\" }\n",
);

/// `goodfetch-test-lazyfs` (`publish = false`, ADR 0060) may take
/// `goodfetch-test-support` as a normal dependency and be taken by product
/// crates in `[dev-dependencies]`.
#[test]
fn goodfetch_test_lazyfs_with_test_support_and_as_dev_dependency_passes() {
    let workspace = Workspace::from_fixture("dependency-direction");
    write_test_lazyfs(&workspace, VALID_TEST_LAZYFS_MANIFEST);
    workspace.write(
        "crates/goodfetch-engine/Cargo.toml",
        concat!(
            "[package]\n",
            "name = \"goodfetch-engine\"\n",
            "version = \"0.0.0\"\n",
            "edition = \"2024\"\n",
            "publish = false\n",
            "\n",
            "[dependencies]\n",
            "goodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\n",
            "\n",
            "[dev-dependencies]\n",
            "goodfetch-test-client = { path = \"../goodfetch-test-client\" }\n",
            "goodfetch-test-lazyfs = { path = \"../goodfetch-test-lazyfs\" }\n",
            "goodfetch-test-support = { path = \"../goodfetch-test-support\" }\n",
        )
        .as_bytes(),
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

/// `goodfetch-test-lazyfs` is never published: `publish = false`, not left
/// unset nor naming a registry (ADR 0060).
#[rstest]
#[case::publish_unset("")]
#[case::publish_to_a_registry("publish = [\"crates-io\"]\n")]
fn goodfetch_test_lazyfs_without_publish_false_fails(#[case] publish: &str) {
    let workspace = Workspace::from_fixture("dependency-direction");
    let manifest = format!(
        "[package]\n\
         name = \"goodfetch-test-lazyfs\"\n\
         version = \"0.0.0\"\n\
         edition = \"2024\"\n\
         {publish}\n\
         [dependencies]\n\
         goodfetch-workspace-hack = {{ path = \"../goodfetch-workspace-hack\" }}\n\
         goodfetch-test-support = {{ path = \"../goodfetch-test-support\" }}\n"
    );
    write_test_lazyfs(&workspace, &manifest);

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("test-lazyfs-published", "goodfetch-test-lazyfs")],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn goodfetch_test_lazyfs_depending_on_more_than_test_support_fails() {
    let workspace = Workspace::from_fixture("dependency-direction");
    write_test_lazyfs(
        &workspace,
        concat!(
            "[package]\n",
            "name = \"goodfetch-test-lazyfs\"\n",
            "version = \"0.0.0\"\n",
            "edition = \"2024\"\n",
            "publish = false\n",
            "\n",
            "[dependencies]\n",
            "goodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\n",
            "goodfetch-test-support = { path = \"../goodfetch-test-support\" }\n",
            "goodfetch-engine = { path = \"../goodfetch-engine\" }\n",
        ),
    );

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "test-lazyfs-depends-on-more-than-test-support",
            "goodfetch-test-lazyfs"
        )],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::normal_dependency(concat!(
    "[dependencies]\n",
    "goodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\n",
    "goodfetch-test-lazyfs = { path = \"../goodfetch-test-lazyfs\" }\n",
))]
#[case::build_dependency(concat!(
    "[dependencies]\n",
    "goodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\n",
    "\n",
    "[build-dependencies]\n",
    "goodfetch-test-lazyfs = { path = \"../goodfetch-test-lazyfs\" }\n",
))]
fn goodfetch_test_lazyfs_outside_dev_dependencies_fails(#[case] dependencies: &str) {
    let workspace = Workspace::from_fixture("dependency-direction");
    write_test_lazyfs(&workspace, VALID_TEST_LAZYFS_MANIFEST);
    let manifest = format!(
        "[package]\n\
         name = \"goodfetch-engine\"\n\
         version = \"0.0.0\"\n\
         edition = \"2024\"\n\
         publish = false\n\
         \n\
         {dependencies}"
    );
    workspace.write("crates/goodfetch-engine/Cargo.toml", manifest.as_bytes());

    let outcome = workspace.xtask(&["dependency-direction"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("test-lazyfs-not-dev-only", "goodfetch-engine")],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn goodfetch_rpc_client_allows_protocol_and_dev_test_support_and_rejects_engine() {
    let workspace = Workspace::from_fixture("dependency-direction");
    workspace.write("crates/goodfetch-rpc-client/src/lib.rs", b"");
    workspace.write(
        "crates/goodfetch-rpc-client/Cargo.toml",
        concat!(
            "[package]\n",
            "name = \"goodfetch-rpc-client\"\n",
            "version = \"0.0.0\"\n",
            "edition = \"2024\"\n",
            "\n",
            "[dependencies]\n",
            "goodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\n",
            "goodfetch-protocol = { path = \"../goodfetch-protocol\" }\n",
            "goodfetch-runtime = { path = \"../goodfetch-runtime\" }\n",
            "\n",
            "[dev-dependencies]\n",
            "goodfetch-test-support = { path = \"../goodfetch-test-support\" }\n",
        )
        .as_bytes(),
    );

    let ok = workspace.xtask(&["dependency-direction"]);
    assert_eq!(ok.findings(), vec![], "{}", ok.stderr);
    assert_eq!(ok.code, 0);

    workspace.write(
        "crates/goodfetch-rpc-client/Cargo.toml",
        concat!(
            "[package]\n",
            "name = \"goodfetch-rpc-client\"\n",
            "version = \"0.0.0\"\n",
            "edition = \"2024\"\n",
            "\n",
            "[dependencies]\n",
            "goodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\n",
            "goodfetch-protocol = { path = \"../goodfetch-protocol\" }\n",
            "goodfetch-engine = { path = \"../goodfetch-engine\" }\n",
        )
        .as_bytes(),
    );

    let fail = workspace.xtask(&["dependency-direction"]);
    assert_eq!(
        fail.findings(),
        vec![finding(
            "rpc-client-depends-on-more-than-protocol",
            "goodfetch-rpc-client"
        )],
        "{}",
        fail.stderr
    );
    assert_eq!(fail.code, 1);
}

fn write_endpoint_guard(workspace: &Workspace, manifest: &str) {
    workspace.write("crates/goodfetch-endpoint-guard/src/lib.rs", b"");
    workspace.write(
        "crates/goodfetch-endpoint-guard/Cargo.toml",
        manifest.as_bytes(),
    );
}

#[test]
fn goodfetch_endpoint_guard_allows_protocol_and_rejects_engine() {
    let workspace = Workspace::from_fixture("dependency-direction");
    write_endpoint_guard(
        &workspace,
        concat!(
            "[package]\n",
            "name = \"goodfetch-endpoint-guard\"\n",
            "version = \"0.0.0\"\n",
            "edition = \"2024\"\n",
            "publish = false\n",
            "\n",
            "[dependencies]\n",
            "goodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\n",
            "goodfetch-protocol = { path = \"../goodfetch-protocol\" }\n",
        ),
    );

    let ok = workspace.xtask(&["dependency-direction"]);
    assert_eq!(ok.findings(), vec![], "{}", ok.stderr);
    assert_eq!(ok.code, 0);

    write_endpoint_guard(
        &workspace,
        concat!(
            "[package]\n",
            "name = \"goodfetch-endpoint-guard\"\n",
            "version = \"0.0.0\"\n",
            "edition = \"2024\"\n",
            "publish = false\n",
            "\n",
            "[dependencies]\n",
            "goodfetch-workspace-hack = { path = \"../goodfetch-workspace-hack\" }\n",
            "goodfetch-protocol = { path = \"../goodfetch-protocol\" }\n",
            "goodfetch-engine = { path = \"../goodfetch-engine\" }\n",
        ),
    );

    let fail = workspace.xtask(&["dependency-direction"]);
    assert_eq!(
        fail.findings(),
        vec![finding(
            "endpoint-guard-depends-on-more-than-protocol",
            "goodfetch-endpoint-guard"
        )],
        "{}",
        fail.stderr
    );
    assert_eq!(fail.code, 1);
}

#[rstest]
#[case::publish_unset("")]
#[case::publish_to_a_registry("publish = [\"crates-io\"]\n")]
fn goodfetch_endpoint_guard_without_publish_false_fails(#[case] publish: &str) {
    let workspace = Workspace::from_fixture("dependency-direction");
    let manifest = format!(
        "[package]\n\
         name = \"goodfetch-endpoint-guard\"\n\
         version = \"0.0.0\"\n\
         edition = \"2024\"\n\
         {publish}\n\
         [dependencies]\n\
         goodfetch-workspace-hack = {{ path = \"../goodfetch-workspace-hack\" }}\n\
         goodfetch-protocol = {{ path = \"../goodfetch-protocol\" }}\n"
    );
    write_endpoint_guard(&workspace, &manifest);

    let outcome = workspace.xtask(&["dependency-direction"]);
    assert_eq!(
        outcome.findings(),
        vec![finding(
            "endpoint-guard-published",
            "goodfetch-endpoint-guard"
        )],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::tokio("tokio = \"1\"")]
#[case::tokio_util("tokio-util = \"0.7\"")]
#[case::tokio_rustls("tokio-rustls = \"0.26\"")]
#[case::hyper("hyper = \"1\"")]
#[case::hyper_util("hyper-util = \"0.1\"")]
#[case::rustls("rustls = \"0.23\"")]
#[case::goodfetch_runtime("goodfetch-runtime = { path = \"../goodfetch-runtime\" }")]
fn goodfetch_endpoint_guard_rejects_async_http_tls_and_runtime_dependencies(
    #[case] forbidden_dep: &str,
) {
    let workspace = Workspace::from_fixture("dependency-direction");
    let manifest = format!(
        "[package]\n\
         name = \"goodfetch-endpoint-guard\"\n\
         version = \"0.0.0\"\n\
         edition = \"2024\"\n\
         publish = false\n\
         \n\
         [dependencies]\n\
         goodfetch-workspace-hack = {{ path = \"../goodfetch-workspace-hack\" }}\n\
         goodfetch-protocol = {{ path = \"../goodfetch-protocol\" }}\n\
         {forbidden_dep}\n"
    );
    write_endpoint_guard(&workspace, &manifest);

    let outcome = workspace.xtask(&["dependency-direction"]);
    assert_eq!(
        outcome.findings(),
        vec![finding(
            "endpoint-guard-forbidden-dependency",
            "goodfetch-endpoint-guard"
        )],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}
