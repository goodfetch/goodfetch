//! `xtask journeys select`: the runners' filters for the variants chosen by
//! Journey ID, surface, milestone, area and Product (ADR 0063), from the working
//! tree's catalog or a Git tag's (ADR 0066). Each runner's filter is one
//! `<runner>\t<argument>` line, which `just journeys` hands to `just test`:
//! a nextest filterset on test paths, Vitest's tag filter and pytest's `-m`.
//! Values of one flag add variants; different flags
//! intersect. Retired Journeys have no variant to select.

use rstest::rstest;

use crate::common::workspace::{Outcome, Workspace};

fn select(workspace: &Workspace, flags: &[&str]) -> Outcome {
    let mut arguments = vec!["journeys", "select"];
    arguments.extend_from_slice(flags);
    workspace.xtask(&arguments)
}

/// The printed `(runner, argument)` pairs.
fn filters(outcome: &Outcome) -> Vec<(String, String)> {
    outcome
        .stdout
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(runner, argument)| (runner.to_owned(), argument.to_owned()))
        .collect()
}

fn pairs(expected: &[(&str, String)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(runner, argument)| ((*runner).to_owned(), argument.clone()))
        .collect()
}

const J001_CLI: &str = "test(/(^|::)journeys::j001::cli$/)";
const J001_FOXHOUND_CLI: &str = "test(/(^|::)journeys::j001::foxhound_cli$/)";
const J003_CLI: &str = "test(/(^|::)journeys::j003::cli$/)";
const J003_SDK_RUST: &str = "test(/(^|::)journeys::j003::sdk_rust$/)";
const J001_SDK_TYPESCRIPT: &str = "--tags-filter=(J-001 && sdk-typescript)";
const J003_SDK_TYPESCRIPT: &str = "--tags-filter=(J-003 && sdk-typescript)";
const BOTH_SDK_TYPESCRIPT: &str =
    "--tags-filter=(J-001 && sdk-typescript) || (J-003 && sdk-typescript)";
const J003_ADAPTER_LANGCHAIN: &str = "--tags-filter=(J-003 && adapter-langchain)";
const J003_SDK_PYTHON: &str = "journey(id=\"J-003\", surface=\"sdk-python\")";

/// The fixture catalog: J-001 is Collie's, area 3, `cli` at M1, so also
/// `foxhound-cli`, and `sdk-typescript` at M2; J-002 is retired; J-003 is Foxhound's, area 6,
/// `cli` at M1, the three SDKs at M2 and `adapter-langchain` at M4.
#[rstest]
#[case::id(&["--id", "J-001"], vec![
    ("nextest", format!("--filterset={J001_CLI} | {J001_FOXHOUND_CLI}")),
    ("vitest", J001_SDK_TYPESCRIPT.to_owned()),
])]
#[case::surface(&["--surface", "cli"], vec![
    ("nextest", format!("--filterset={J001_CLI} | {J003_CLI}")),
])]
#[case::foxhound_cli(&["--surface", "foxhound-cli"], vec![
    ("nextest", format!("--filterset={J001_FOXHOUND_CLI}")),
])]
#[case::vitest_surface(&["--surface", "sdk-typescript"], vec![("vitest", BOTH_SDK_TYPESCRIPT.to_owned())])]
#[case::pytest_surface(&["--surface", "sdk-python"], vec![("pytest", "-m".to_owned()), ("pytest", J003_SDK_PYTHON.to_owned())])]
#[case::milestone(&["--milestone", "M2"], vec![
    ("nextest", format!("--filterset={J003_SDK_RUST}")),
    ("vitest", BOTH_SDK_TYPESCRIPT.to_owned()),
    ("pytest", "-m".to_owned()),
    ("pytest", J003_SDK_PYTHON.to_owned()),
])]
#[case::area(&["--area", "3"], vec![
    ("nextest", format!("--filterset={J001_CLI} | {J001_FOXHOUND_CLI}")),
    ("vitest", J001_SDK_TYPESCRIPT.to_owned()),
])]
#[case::values_of_one_flag_add(&["--surface", "sdk-typescript", "--surface", "sdk-rust"], vec![
    ("nextest", format!("--filterset={J003_SDK_RUST}")),
    ("vitest", BOTH_SDK_TYPESCRIPT.to_owned()),
])]
#[case::id_and_milestone_intersect(&["--id", "J-003", "--milestone", "M2", "--surface", "sdk-typescript"], vec![
    ("vitest", J003_SDK_TYPESCRIPT.to_owned()),
])]
#[case::flags_intersect(&["--area", "6", "--milestone", "M1"], vec![
    ("nextest", format!("--filterset={J003_CLI}")),
])]
#[case::collie(&["--product", "collie"], vec![
    ("nextest", format!("--filterset={J001_CLI}")),
    ("vitest", J001_SDK_TYPESCRIPT.to_owned()),
])]
#[case::foxhound(&["--product", "foxhound", "--milestone", "M1"], vec![
    ("nextest", format!("--filterset={J001_FOXHOUND_CLI} | {J003_CLI}")),
])]
#[case::exclusion(&["--surface", "cli", "--surface", "foxhound-cli", "--exclude", "J-001@cli"], vec![
    ("nextest", format!("--filterset={J001_FOXHOUND_CLI} | {J003_CLI}")),
])]
#[case::exclusion_of_a_variant_not_chosen(&["--id", "J-001", "--surface", "cli", "--exclude", "J-003@cli"], vec![
    ("nextest", format!("--filterset={J001_CLI}")),
])]
#[case::id_and_surface_intersect(&["--id", "J-001", "--surface", "cli"], vec![
    ("nextest", format!("--filterset={J001_CLI}")),
])]
#[case::adapter_surface(&["--milestone", "M4"], vec![
    ("vitest", J003_ADAPTER_LANGCHAIN.to_owned()),
])]
fn each_flag_prints_the_filter_of_its_variants_per_runner(
    #[case] flags: &[&str],
    #[case] expected: Vec<(&str, String)>,
) {
    let workspace = Workspace::from_fixture("journeys");

    let outcome = select(&workspace, flags);

    assert_eq!(filters(&outcome), pairs(&expected), "{}", outcome.stderr);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// `integration-make` runs only in Make's cloud and has no automated runner
/// (ADR 0070), so it is named on stderr and left out of the filters while
/// `adapter-langchain` on the same milestone selects Vitest.
#[test]
fn variant_no_runner_runs_yet_is_left_out() {
    let workspace = Workspace::from_fixture("journeys");
    workspace.edit(
        "journeys/J-003.toml",
        "adapter-langchain = \"M4\"\n",
        "adapter-langchain = \"M4\"\nintegration-make = \"M4\"\n",
    );

    let outcome = select(&workspace, &["--milestone", "M4"]);

    assert_eq!(
        filters(&outcome),
        pairs(&[("vitest", J003_ADAPTER_LANGCHAIN.to_owned())]),
        "{}",
        outcome.stderr
    );
    assert!(
        outcome.stderr.contains("J-003@integration-make"),
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[rstest]
#[case::retired_journey(&["--id", "J-002"])]
#[case::unknown_journey(&["--id", "J-009"])]
#[case::empty_intersection(&["--id", "J-001", "--surface", "sdk-rust"])]
#[case::every_chosen_variant_excluded(&["--id", "J-001", "--surface", "cli", "--exclude", "J-001@cli"])]
#[case::exclusion_of_a_retired_journey(&["--id", "J-001", "--exclude", "J-002@cli"])]
#[case::exclusion_of_a_surface_the_journey_lacks(&["--id", "J-001", "--exclude", "J-001@sdk-python"])]
fn selection_of_no_variant_fails(#[case] flags: &[&str]) {
    let workspace = Workspace::from_fixture("journeys");

    let outcome = select(&workspace, flags);

    assert_eq!(filters(&outcome), vec![]);
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}

#[rstest]
#[case::surface_adr_0063_does_not_list(&["--surface", "desktop"])]
#[case::exclusion_on_such_a_surface(&["--exclude", "J-001@desktop"])]
#[case::exclusion_of_no_variant(&["--exclude", "J-001"])]
#[case::third_product(&["--product", "kennel"])]
fn flag_value_that_names_nothing_is_refused(#[case] flags: &[&str]) {
    let workspace = Workspace::from_fixture("journeys");

    let outcome = select(&workspace, flags);

    assert_eq!(filters(&outcome), vec![]);
    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
}

/// The tag's catalog is read, not the working tree's: there J-001 still
/// lists `sdk-typescript`.
#[test]
fn tag_selects_from_the_tags_catalog() {
    let workspace = Workspace::from_fixture("journeys");
    workspace.commit_all();
    workspace.git(&["tag", "v0.1.0"]);
    workspace.edit("journeys/J-001.toml", "sdk-typescript = \"M2\"\n", "");

    let outcome = select(&workspace, &["--id", "J-001", "--tag", "v0.1.0"]);

    assert_eq!(
        filters(&outcome),
        pairs(&[
            (
                "nextest",
                format!("--filterset={J001_CLI} | {J001_FOXHOUND_CLI}")
            ),
            ("vitest", J001_SDK_TYPESCRIPT.to_owned()),
        ]),
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// The fixture's runners' listings, as `xtask journeys listings` writes them,
/// in which a nextest test carries J-001@cli alone.
fn write_listings(workspace: &Workspace) {
    workspace.write(
        "listings/nextest.json",
        br#"{ "rust-suites": { "journeyed::it": { "package-name": "journeyed", "kind": "test", "binary-name": "it", "testcases": { "journeys::j001::cli": {} } } } }"#,
    );
    workspace.write("listings/vitest.json", b"[]");
    workspace.write("listings/pytest.json", br#"{ "tests": [] }"#);
}

/// A printed nextest filter runs the chosen variant's test and no other,
/// as `just journeys` runs it through `just test`.
#[test]
fn a_printed_nextest_filter_runs_exactly_the_chosen_variants_test() {
    let workspace = Workspace::from_fixture("journey-listings");
    workspace.append(
        "tests/it/journeys/j001.rs",
        "\n#[test]\nfn foxhound_cli() {}\n",
    );
    workspace.append("tests/it/main.rs", "\n#[test]\nfn not_a_journey() {}\n");
    workspace.write(
        ".config/nextest.toml",
        b"[profile.default.junit]\npath = \"junit.xml\"\n",
    );
    let selected = select(&workspace, &["--surface", "cli"]);
    assert_eq!(selected.code, 0, "{}", selected.stderr);
    let filter: Vec<String> = filters(&selected)
        .into_iter()
        .filter(|(runner, _)| runner == "nextest")
        .map(|(_, argument)| argument)
        .collect();

    let output = workspace
        .command("cargo")
        .args(["nextest", "run", "--no-fail-fast"])
        .args(&filter)
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let report = workspace.read_text("target/nextest/default/junit.xml");
    let ran: Vec<&str> = report
        .split("<testcase name=\"")
        .skip(1)
        .filter_map(|case| case.split('"').next())
        .collect();
    assert_eq!(ran, ["journeys::j001::cli"]);
}

/// With the runners' listings, each chosen variant no test carries is named,
/// and a choice none of whose variants has a test fails rather than run no
/// test and pass.
#[rstest]
#[case::some_carried(
    &["--id", "J-001"],
    0,
    &["J-001@sdk-python", "J-001@sdk-typescript", "J-001@foxhound-cli"]
)]
#[case::none_carried(&["--surface", "sdk-python"], 1, &["J-001@sdk-python"])]
fn select_with_listings_names_each_chosen_variant_no_test_carries(
    #[case] flags: &[&str],
    #[case] code: i32,
    #[case] untested: &[&str],
) {
    let workspace = Workspace::from_fixture("journey-listings");
    write_listings(&workspace);

    let outcome = select(&workspace, &[flags, &["--listings", "listings"]].concat());

    assert_eq!(outcome.code, code, "{}", outcome.stderr);
    let named: Vec<&str> = outcome
        .stderr
        .lines()
        .filter_map(|line| line.strip_prefix("note[no-test] "))
        .filter_map(|line| line.split(':').next())
        .collect();
    assert_eq!(named, untested, "{}", outcome.stderr);
}

/// `xtask journeys select --listings` selects the new ADR 0070 surfaces
/// (`mcp-stdio`, `mcp-http`, `skills`, `adapter-*`, `integration-*`) across
/// nextest, Vitest, and pytest.
#[test]
fn select_with_listings_routes_mcp_skills_adapter_and_integration_surfaces() {
    let workspace = Workspace::from_fixture("journey-listings");
    workspace.edit(
        "journeys/J-001.toml",
        "sdk-python = \"M2\"\n",
        concat!(
            "sdk-python = \"M2\"\n",
            "mcp-stdio = \"M2\"\n",
            "mcp-http = \"M2\"\n",
            "skills = \"M2\"\n",
            "adapter-ai-sdk = \"M4\"\n",
            "adapter-langchain-python = \"M4\"\n",
            "integration-n8n = \"M4\"\n",
            "integration-airbyte = \"M4\"\n",
        ),
    );
    workspace.write(
        "listings/nextest.json",
        br#"{ "rust-suites": { "journeyed::it": { "package-name": "journeyed", "kind": "test", "binary-name": "it", "testcases": {
            "journeys::j001::mcp_stdio": {},
            "journeys::j001::mcp_http": {},
            "journeys::j001::skills": {}
        } } } }"#,
    );
    workspace.write(
        "listings/vitest.json",
        br#"[
            { "file": "a.test.ts", "name": "J-001@adapter-ai-sdk", "tags": ["J-001", "adapter-ai-sdk"] },
            { "file": "b.test.ts", "name": "J-001@integration-n8n", "tags": ["J-001", "integration-n8n"] }
        ]"#,
    );
    workspace.write(
        "listings/pytest.json",
        br#"{ "tests": [
            { "id": "test_a.py::t1", "journey": [{ "id": "J-001", "surface": "adapter-langchain-python" }] },
            { "id": "test_b.py::t2", "journey": [{ "id": "J-001", "surface": "integration-airbyte" }] }
        ] }"#,
    );

    let outcome = select(
        &workspace,
        &[
            "--id",
            "J-001",
            "--surface",
            "mcp-stdio",
            "--surface",
            "mcp-http",
            "--surface",
            "skills",
            "--surface",
            "adapter-ai-sdk",
            "--surface",
            "adapter-langchain-python",
            "--surface",
            "integration-n8n",
            "--surface",
            "integration-airbyte",
            "--listings",
            "listings",
        ],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        filters(&outcome),
        pairs(&[
            (
                "nextest",
                "--filterset=test(/(^|::)journeys::j001::mcp_http$/) | test(/(^|::)journeys::j001::mcp_stdio$/) | test(/(^|::)journeys::j001::skills$/)".to_owned(),
            ),
            (
                "vitest",
                "--tags-filter=(J-001 && adapter-ai-sdk) || (J-001 && integration-n8n)".to_owned(),
            ),
            ("vitest", "a.test.ts".to_owned()),
            ("vitest", "b.test.ts".to_owned()),
            ("pytest", "-m".to_owned()),
            (
                "pytest",
                "journey(id=\"J-001\", surface=\"adapter-langchain-python\") or journey(id=\"J-001\", surface=\"integration-airbyte\")".to_owned(),
            ),
        ]),
        "{}",
        outcome.stderr
    );
}

/// `--smoke` selects only Journeys marked `smoke = true`, and with `--listings`
/// emits runner filters only for currently-implemented smoke variants (#4209).
#[test]
fn smoke_flag_selects_only_smoke_journeys_and_implemented_variants() {
    let workspace = Workspace::from_fixture("journeys");
    workspace.edit(
        "journeys/J-001.toml",
        "status = \"active\"",
        "status = \"active\"\nsmoke = true",
    );
    workspace.write(
        "listings/nextest.json",
        br#"{ "rust-suites": { "goodfetch-collie::it": { "package-name": "goodfetch-collie", "kind": "test", "binary-name": "it", "testcases": { "journeys::j001::cli": {} } } } }"#,
    );
    workspace.write("listings/vitest.json", b"[]");
    workspace.write("listings/playwright.json", br#"{"suites":[]}"#);
    workspace.write("listings/pytest.json", br#"{"tests":[]}"#);

    let without_listings = select(&workspace, &["--smoke"]);
    assert_eq!(without_listings.code, 0, "{}", without_listings.stderr);
    assert_eq!(
        filters(&without_listings),
        pairs(&[
            (
                "nextest",
                format!("--filterset={J001_CLI} | {J001_FOXHOUND_CLI}"),
            ),
            ("vitest", J001_SDK_TYPESCRIPT.to_owned()),
        ])
    );

    let with_listings = select(&workspace, &["--smoke", "--listings", "listings"]);
    assert_eq!(with_listings.code, 0, "{}", with_listings.stderr);
    assert_eq!(
        filters(&with_listings),
        pairs(&[("nextest", format!("--filterset={J001_CLI}"))])
    );
    assert!(
        with_listings
            .stderr
            .contains("note[no-test] J-001@sdk-typescript"),
        "{}",
        with_listings.stderr
    );
}

/// The real repository catalog marks the exact 8 Smoke journeys (`J-001`,
/// `J-002`, `J-003`, `J-005`, `J-010`, `J-013`, `J-027`, `J-043`) with
/// `smoke = true` and passes `xtask journeys check` against the regenerated
/// schema (#4209).
#[test]
fn repository_smoke_core_resolves_exact_eight_journeys() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly under workspace root");
    let check = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(repo_root)
        .args(["journeys", "check"])
        .output()
        .expect("running xtask journeys check");
    assert!(
        check.status.success(),
        "xtask journeys check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );

    let selected = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(repo_root)
        .args(["journeys", "select", "--smoke"])
        .output()
        .expect("running xtask journeys select --smoke");
    assert!(
        selected.status.success(),
        "xtask journeys select --smoke failed:\nstderr:\n{}",
        String::from_utf8_lossy(&selected.stderr)
    );
    let stdout = String::from_utf8_lossy(&selected.stdout);
    let expected = [
        "j001", "j002", "j003", "j005", "j010", "j013", "j027", "j043",
    ];
    for id in expected {
        assert!(
            stdout.contains(&format!("journeys::{id}::")),
            "expected smoke journey `{id}` in:\n{stdout}"
        );
    }
    // Ensure no other Journey ID slipped into the smoke core.
    for token in stdout.split("journeys::").skip(1) {
        let id = token.split("::").next().unwrap_or_default();
        assert!(
            expected.contains(&id),
            "unexpected non-smoke journey `{id}` in:\n{stdout}"
        );
    }
}

/// Fixture workspace with one smoke Journey (`J-001`) implemented on `cli`,
/// `sdk-typescript`, and `sdk-python` across nextest, Vitest, and pytest.
fn smoke_dedup_workspace() -> (Workspace, String) {
    let workspace = Workspace::from_fixture("journey-listings");
    workspace.edit(
        "journeys/J-001.toml",
        "status = \"active\"",
        "status = \"active\"\nsmoke = true",
    );
    workspace.commit_all();
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.write(
        "listings/nextest.json",
        br#"{ "rust-suites": { "goodfetch-collie::it": { "package-name": "goodfetch-collie", "kind": "test", "binary-name": "it", "testcases": { "journeys::j001::cli": {} } } } }"#,
    );
    workspace.write(
        "listings/vitest.json",
        br#"[
            { "file": "sdks/typescript/collie/tests/journeys/J-001.test.ts", "name": "J-001@sdk-typescript", "tags": ["J-001", "sdk-typescript"] }
        ]"#,
    );
    workspace.write(
        "listings/pytest.json",
        br#"{ "tests": [
            { "id": "sdks/python/collie/tests/journeys/test_j001.py::test_j001_sdk_python", "journey": [{ "id": "J-001", "surface": "sdk-python" }] }
        ] }"#,
    );
    (workspace, head)
}

const PASSING_VITEST_SMOKE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="0">
  <testsuite name="sdks/typescript/collie/tests/journeys/J-001.test.ts" tests="1" failures="0">
    <testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"/>
  </testsuite>
</testsuites>
"#;

const PASSING_PYTEST_SMOKE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="pytest" tests="1" failures="0">
    <testcase classname="sdks.python.collie.tests.journeys.test_j001" name="test_j001_sdk_python" time="0.1"/>
  </testsuite>
</testsuites>
"#;

#[test]
fn t2_evidence_skips_vitest_and_pytest_when_all_smoke_variants_passed_on_same_head() {
    let (workspace, head) = smoke_dedup_workspace();
    workspace.write(
        "evidence/provenance.json",
        format!(
            r#"{{"head":"{head}","step":"t2-suite","status":"pass","waived":false,"inventory_fault":false}}"#
        )
        .as_bytes(),
    );
    workspace.write("evidence/vitest.xml", PASSING_VITEST_SMOKE_XML.as_bytes());
    workspace.write("evidence/pytest.xml", PASSING_PYTEST_SMOKE_XML.as_bytes());

    let outcome = select(
        &workspace,
        &[
            "--smoke",
            "--listings",
            "listings",
            "--t2-evidence",
            "evidence",
        ],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        filters(&outcome),
        pairs(&[("nextest", format!("--filterset={J001_CLI}"))]),
        "only nextest should remain when t2-suite proved all Vitest and pytest smoke variants:\n{}",
        outcome.stderr
    );
    assert!(
        outcome.stderr.contains("note[smoke-dedup] vitest:")
            && outcome.stderr.contains("t2-suite")
            && outcome.stderr.contains("J-001@sdk-typescript"),
        "expected vitest dedup provenance note:\n{}",
        outcome.stderr
    );
    assert!(
        outcome.stderr.contains("note[smoke-dedup] pytest:")
            && outcome.stderr.contains("t2-suite")
            && outcome.stderr.contains("J-001@sdk-python"),
        "expected pytest dedup provenance note:\n{}",
        outcome.stderr
    );
}

#[rstest]
#[case::waived_provenance("HEAD", "pass", true, false, Some(PASSING_VITEST_SMOKE_XML), Some(PASSING_PYTEST_SMOKE_XML), &["nextest"])]
#[case::waived_status("HEAD", "waived", false, false, Some(PASSING_VITEST_SMOKE_XML), Some(PASSING_PYTEST_SMOKE_XML), &["nextest"])]
#[case::waived_status_and_flag("HEAD", "waived", true, false, Some(PASSING_VITEST_SMOKE_XML), Some(PASSING_PYTEST_SMOKE_XML), &["nextest"])]
#[case::unrelated_failing_vitest_junit(
    "HEAD",
    "pass",
    false,
    false,
    Some(r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="vitest"><testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"/><testcase classname="other.test.ts" name="other" time="0.1"><failure message="boom"/></testcase></testsuite></testsuites>"#),
    Some(PASSING_PYTEST_SMOKE_XML),
    &["nextest"]
)]
#[case::stale_head("0000000000000000000000000000000000000000", "pass", false, false, Some(PASSING_VITEST_SMOKE_XML), Some(PASSING_PYTEST_SMOKE_XML), &["nextest", "vitest", "pytest"])]
#[case::failed_status("HEAD", "fail", false, false, Some(PASSING_VITEST_SMOKE_XML), Some(PASSING_PYTEST_SMOKE_XML), &["nextest", "vitest", "pytest"])]
#[case::inventory_fault("HEAD", "pass", false, true, Some(PASSING_VITEST_SMOKE_XML), Some(PASSING_PYTEST_SMOKE_XML), &["nextest", "vitest", "pytest"])]
#[case::missing_pytest_xml("HEAD", "pass", false, false, Some(PASSING_VITEST_SMOKE_XML), None, &["nextest", "pytest"])]
#[case::failing_vitest_junit(
    "HEAD",
    "pass",
    false,
    false,
    Some(r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="vitest"><testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"><failure message="smoke broke"/></testcase></testsuite></testsuites>"#),
    Some(PASSING_PYTEST_SMOKE_XML),
    &["nextest", "vitest"]
)]
#[case::omitted_pytest_smoke_variant(
    "HEAD",
    "pass",
    false,
    false,
    Some(PASSING_VITEST_SMOKE_XML),
    Some(r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="pytest"><testcase classname="sdks.python.collie.tests.test_other" name="test_unrelated" time="0.1"/></testsuite></testsuites>"#),
    &["nextest", "pytest"]
)]
#[case::skipped_vitest_smoke_variant(
    "HEAD",
    "pass",
    false,
    false,
    Some(r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="vitest"><testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"><skipped/></testcase></testsuite></testsuites>"#),
    Some(PASSING_PYTEST_SMOKE_XML),
    &["nextest", "vitest"]
)]
fn t2_evidence_fails_closed_per_runner_on_stale_waived_failing_or_incomplete_proof(
    #[case] prov_head: &str,
    #[case] status: &str,
    #[case] waived: bool,
    #[case] inventory_fault: bool,
    #[case] vitest_xml: Option<&str>,
    #[case] pytest_xml: Option<&str>,
    #[case] expected_runners: &[&str],
) {
    let (workspace, head) = smoke_dedup_workspace();
    let effective_head = if prov_head == "HEAD" {
        &head
    } else {
        prov_head
    };
    workspace.write(
        "evidence/provenance.json",
        format!(
            r#"{{"head":"{effective_head}","step":"t2-suite","status":"{status}","waived":{waived},"inventory_fault":{inventory_fault}}}"#
        )
        .as_bytes(),
    );
    if let Some(xml) = vitest_xml {
        workspace.write("evidence/vitest.xml", xml.as_bytes());
    }
    if let Some(xml) = pytest_xml {
        workspace.write("evidence/pytest.xml", xml.as_bytes());
    }

    let outcome = select(
        &workspace,
        &[
            "--smoke",
            "--listings",
            "listings",
            "--t2-evidence",
            "evidence",
        ],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let mut actual_runners: Vec<String> = filters(&outcome)
        .into_iter()
        .map(|(runner, _)| runner)
        .collect();
    actual_runners.dedup();
    let expected: Vec<String> = expected_runners.iter().map(|r| (*r).to_owned()).collect();
    assert_eq!(
        actual_runners, expected,
        "unexpected selected runners:\nstdout:\n{}\nstderr:\n{}",
        outcome.stdout, outcome.stderr
    );
}

#[test]
fn t2_evidence_deduplicates_individual_passing_smoke_variants_within_one_runner() {
    let workspace = Workspace::from_fixture("journeys");
    workspace.edit(
        "journeys/J-001.toml",
        "status = \"active\"",
        "status = \"active\"\nsmoke = true",
    );
    workspace.edit(
        "journeys/J-003.toml",
        "status = \"active\"",
        "status = \"active\"\nsmoke = true",
    );
    workspace.commit_all();
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.write(
        "listings/nextest.json",
        br#"{ "rust-suites": { "goodfetch-collie::it": { "package-name": "goodfetch-collie", "kind": "test", "binary-name": "it", "testcases": { "journeys::j001::cli": {} } } } }"#,
    );
    workspace.write(
        "listings/vitest.json",
        br#"[
            { "file": "sdks/typescript/collie/tests/journeys/J-001.test.ts", "name": "J-001@sdk-typescript", "tags": ["J-001", "sdk-typescript"] },
            { "file": "sdks/typescript/foxhound/tests/journeys/J-003.test.ts", "name": "J-003@sdk-typescript", "tags": ["J-003", "sdk-typescript"] }
        ]"#,
    );
    workspace.write("listings/pytest.json", br#"{ "tests": [] }"#);
    workspace.write(
        "evidence/provenance.json",
        format!(
            r#"{{"head":"{head}","step":"t2-suite","status":"waived","waived":true,"inventory_fault":false}}"#
        )
        .as_bytes(),
    );
    // J-001 passes, J-003 fails, plus an unrelated test fails: J-001 must be
    // deduplicated while J-003 remains scheduled in Vitest.
    workspace.write(
        "evidence/vitest.xml",
        br#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="vitest">
    <testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"/>
    <testcase classname="sdks/typescript/foxhound/tests/journeys/J-003.test.ts" name="J-003@sdk-typescript" time="0.1"><failure message="smoke failed"/></testcase>
    <testcase classname="other.test.ts" name="unrelated_waived" time="0.1"><failure message="waived"/></testcase>
  </testsuite>
</testsuites>
"#,
    );

    let outcome = select(
        &workspace,
        &[
            "--smoke",
            "--listings",
            "listings",
            "--t2-evidence",
            "evidence",
        ],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let vitest_args: Vec<String> = filters(&outcome)
        .into_iter()
        .filter(|(runner, _)| runner == "vitest")
        .map(|(_, arg)| arg)
        .collect();
    assert!(
        vitest_args.iter().any(|arg| arg == J003_SDK_TYPESCRIPT),
        "expected only unproved J-003@sdk-typescript to remain in vitest filter, got {vitest_args:?}\nstderr:\n{}",
        outcome.stderr
    );
    assert!(
        !vitest_args.iter().any(|arg| arg.contains("J-001")),
        "proved J-001@sdk-typescript must be deduplicated, got {vitest_args:?}\nstderr:\n{}",
        outcome.stderr
    );
    assert!(
        outcome.stderr.contains("note[smoke-dedup] vitest:")
            && outcome.stderr.contains("J-001@sdk-typescript")
            && outcome
                .stderr
                .contains("note[smoke-dedup-fallback] vitest:")
            && outcome.stderr.contains("J-003@sdk-typescript"),
        "expected both dedup and fallback notes for partial runner dedup:\n{}",
        outcome.stderr
    );
}

#[test]
fn select_with_listings_emits_deduplicated_sorted_vitest_file_paths() {
    let workspace = Workspace::from_fixture("journeys");
    workspace.write("listings/nextest.json", br#"{ "rust-suites": {} }"#);
    workspace.write(
        "listings/vitest.json",
        br#"[
            { "file": "sdks/typescript/foxhound/tests/journeys/J-003.test.ts", "name": "J-003@sdk-typescript", "tags": ["J-003", "sdk-typescript"] },
            { "file": "sdks/typescript/collie/tests/journeys/J-001.test.ts", "name": "J-001@sdk-typescript (part 1)", "tags": ["J-001", "sdk-typescript"] },
            { "file": "sdks/typescript/collie/tests/journeys/J-001.test.ts", "name": "J-001@sdk-typescript (part 2)", "tags": ["J-001", "sdk-typescript"] },
            { "file": "sdks/typescript/collie/tests/unrelated.test.ts", "name": "unrelated", "tags": [] }
        ]"#,
    );
    workspace.write("listings/pytest.json", br#"{ "tests": [] }"#);

    let outcome = select(
        &workspace,
        &["--surface", "sdk-typescript", "--listings", "listings"],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        filters(&outcome),
        pairs(&[
            ("vitest", BOTH_SDK_TYPESCRIPT.to_owned()),
            (
                "vitest",
                "sdks/typescript/collie/tests/journeys/J-001.test.ts".to_owned(),
            ),
            (
                "vitest",
                "sdks/typescript/foxhound/tests/journeys/J-003.test.ts".to_owned(),
            ),
        ]),
        "vitest selection with --listings must emit sorted, deduplicated carrying file paths:\n{}",
        outcome.stderr
    );
}
