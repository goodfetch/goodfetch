//! `xtask affected` reads a change from git, as CI's base and head or as the
//! local working tree against the merge base with `origin/main` (or with the
//! branch `--since` names), and selects
//! from the repository's own Cargo, pnpm and uv manifests (ADR 0061). The
//! selection rules themselves are unit tests of the `affected` module, in the
//! Quick suite.
//! Covers: story:1-52

use rstest::rstest;

use crate::common::workspace::{Outcome, Workspace};

/// The fixture as a git repository whose `main` is also `origin/main`.
pub(crate) fn repository() -> Workspace {
    let workspace = Workspace::from_fixture("affected");
    workspace.git(&["init", "--quiet", "--initial-branch=main"]);
    workspace.git(&["add", "--all"]);
    workspace.git(&["commit", "--quiet", "--message", "Add the fixture"]);
    workspace.git(&["update-ref", "refs/remotes/origin/main", "main"]);
    workspace.git(&["switch", "--quiet", "--create", "change"]);
    workspace
}

pub(crate) fn commit_all(workspace: &Workspace, message: &str) {
    workspace.git(&["add", "--all"]);
    workspace.git(&["commit", "--quiet", "--message", message]);
}

/// The value of the output's `key=value` line for `key`.
pub(crate) fn value(outcome: &Outcome, key: &str) -> String {
    let prefix = format!("{key}=");
    outcome
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("no `{key}` line in:\n{}", outcome.stdout))
        .to_owned()
}

/// A tracked file changed but not staged, a new file staged, and a new file
/// git does not know yet.
fn change_the_working_tree(workspace: &Workspace) {
    workspace.write(
        "sdks/typescript/collie-client/package.json",
        br#"{ "name": "@goodfetch/collie-client", "version": "0.1.0", "private": true }"#,
    );
    workspace.write(
        "crates/foxhound/goodfetch-frontier/src/crawl.rs",
        b"//! Crawls.\n",
    );
    workspace.git(&["add", "crates/foxhound/goodfetch-frontier/src/crawl.rs"]);
    workspace.write(
        "sdks/python/collie-client/src/goodfetch_collie_client/__init__.py",
        b"",
    );
}

#[test]
fn base_and_head_mode_selects_what_the_head_changed() {
    let workspace = repository();
    workspace.write("crates/goodfetch-engine/src/lib.rs", b"//! Changed.\n");
    commit_all(&workspace, "Change the engine");

    let outcome = workspace.xtask(&["affected", "--base", "main", "--head", "change"]);

    assert_eq!(outcome.code, 0);
    insta::assert_snapshot!(outcome.stdout, @r#"
    jobs=["pre-merge","sinks","perf"]
    crates=goodfetch-engine goodfetch-frontier
    vitest-packages=
    vitest-t2-tiers=
    vitest-t2-tags-filter=
    pytest-packages=
    sinks=goodfetch-sink-s3
    sinks-touched=
    bench-targets=goodfetch-engine/engine
    models=
    codegen-tests=false
    gate=full
    "#);
}

#[test]
fn change_to_an_executable_selects_the_crates_whose_tests_run_it() {
    let workspace = repository();
    workspace.write("proving-ground/src/main.rs", b"fn main() { }\n");
    commit_all(&workspace, "Change the Proving ground");

    let outcome = workspace.xtask(&["affected", "--base", "main", "--head", "change"]);

    assert_eq!(
        value(&outcome, "crates"),
        "goodfetch-conformance goodfetch-proving-ground"
    );
}

/// The fixture with a TypeScript and a Python package whose tests run the
/// Proving ground's executable, and the Proving ground depending on the
/// engine through `table`, committed and tagged `with-runs`.
fn with_packages_running_the_proving_ground(workspace: &Workspace, table: &str) {
    workspace.write(
        "sdks/typescript/foxhound/package.json",
        br#"{
  "name": "@goodfetch/foxhound",
  "version": "0.0.0",
  "private": true,
  "dependencies": { "@goodfetch/collie-client": "workspace:*" },
  "goodfetch": { "runs": ["goodfetch-proving-ground"] }
}
"#,
    );
    workspace.write(
        "sdks/python/foxhound/pyproject.toml",
        br#"[project]
name = "goodfetch-foxhound"
version = "0.0.0"
dependencies = ["goodfetch_collie_client>=0.0.0"]

[tool.goodfetch]
runs = ["goodfetch-proving-ground"]
"#,
    );
    workspace.write(
        "proving-ground/Cargo.toml",
        format!(
            r#"[package]
name = "goodfetch-proving-ground"
version = "0.0.0"
edition = "2024"
publish = false

[{table}]
goodfetch-engine = {{ path = "../crates/goodfetch-engine" }}
"#
        )
        .as_bytes(),
    );
    commit_all(workspace, "Run the Proving ground from the packages' tests");
    workspace.git(&["tag", "with-runs"]);
}

#[test]
fn change_to_an_executable_selects_the_packages_whose_tests_run_it() {
    let workspace = repository();
    with_packages_running_the_proving_ground(&workspace, "dependencies");
    workspace.write("proving-ground/src/main.rs", b"fn main() { }\n");
    commit_all(&workspace, "Change the Proving ground");

    let outcome = workspace.xtask(&["affected", "--base", "with-runs", "--head", "change"]);

    assert_eq!(
        (
            value(&outcome, "vitest-packages"),
            value(&outcome, "pytest-packages")
        ),
        (
            "sdks/typescript/foxhound".to_owned(),
            "sdks/python/foxhound".to_owned()
        )
    );
}

/// What an executable is built from changes it, and so the tests that run
/// it; a dev-dependency is no part of its build.
#[rstest]
#[case::through_a_dependency(
    "dependencies",
    "goodfetch-conformance goodfetch-engine goodfetch-frontier goodfetch-proving-ground",
    "sdks/typescript/foxhound"
)]
#[case::not_through_a_dev_dependency(
    "dev-dependencies",
    "goodfetch-engine goodfetch-frontier goodfetch-proving-ground",
    ""
)]
fn change_to_what_an_executable_is_built_from_selects_the_tests_that_run_it(
    #[case] table: &str,
    #[case] crates: &str,
    #[case] vitest_packages: &str,
) {
    let workspace = repository();
    with_packages_running_the_proving_ground(&workspace, table);
    workspace.write("crates/goodfetch-engine/src/lib.rs", b"//! Changed.\n");
    commit_all(&workspace, "Change the engine");

    let outcome = workspace.xtask(&["affected", "--base", "with-runs", "--head", "change"]);

    assert_eq!(
        (
            value(&outcome, "crates"),
            value(&outcome, "vitest-packages")
        ),
        (crates.to_owned(), vitest_packages.to_owned())
    );
}

/// The fixture with a Kennel of its own workspace (ADR 0141), built on the
/// engine, whose tests run the Proving ground's executable, committed and
/// tagged `with-kennel`.
fn with_a_kennel(workspace: &Workspace) {
    workspace.write(
        "kennel/Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\"crates/goodfetch-kennel\"]\n",
    );
    workspace.write(
        "kennel/crates/goodfetch-kennel/Cargo.toml",
        br#"[package]
name = "goodfetch-kennel"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
goodfetch-engine = { path = "../../../crates/goodfetch-engine" }

[package.metadata.goodfetch]
runs = ["goodfetch-proving-ground"]
"#,
    );
    workspace.write(
        "kennel/crates/goodfetch-kennel/src/lib.rs",
        b"//! The Kennel.\n",
    );
    commit_all(workspace, "Add the Kennel");
    workspace.git(&["tag", "with-kennel"]);
}

/// The Kennel's job runs for a change to a root crate its own workspace
/// builds on or whose executable its tests run, read from its manifests.
#[rstest]
#[case::a_crate_it_is_built_on("crates/goodfetch-engine/src/lib.rs", true)]
#[case::an_executable_its_tests_run("proving-ground/src/main.rs", true)]
#[case::a_crate_it_neither_builds_on_nor_runs(
    "crates/foxhound/goodfetch-frontier/src/crawl.rs",
    false
)]
fn the_kennels_job_follows_what_its_workspace_builds_on_and_runs(
    #[case] path: &str,
    #[case] selected: bool,
) {
    let workspace = repository();
    with_a_kennel(&workspace);
    workspace.write(path, b"//! Changed.\n");
    commit_all(&workspace, "Change a root crate");

    let outcome = workspace.xtask(&["affected", "--base", "with-kennel", "--head", "change"]);

    assert_eq!(value(&outcome, "jobs").contains(r#""kennel""#), selected);
}

/// Covers: story:1-64
#[test]
fn base_and_head_mode_ignores_what_the_base_changed_since_the_merge_base() {
    let workspace = repository();
    workspace.write(
        "crates/foxhound/sinks/goodfetch-sink-s3/src/main.rs",
        b"fn main() { }\n",
    );
    commit_all(&workspace, "Change a Sink");
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write("docs/index.md", b"# Changed docs\n");
    commit_all(&workspace, "Change the docs");

    let outcome = workspace.xtask(&["affected", "--base", "main", "--head", "change"]);

    assert_eq!(
        (value(&outcome, "crates"), value(&outcome, "jobs")),
        (
            "goodfetch-sink-s3".to_owned(),
            r#"["pre-merge","sinks"]"#.to_owned()
        )
    );
}

#[test]
fn local_mode_reads_uncommitted_and_untracked_changes() {
    let workspace = repository();
    change_the_working_tree(&workspace);

    let outcome = workspace.xtask(&["affected", "--local"]);

    assert_eq!(outcome.code, 0);
    insta::assert_snapshot!(outcome.stdout, @r#"
    jobs=["pre-merge","sinks"]
    crates=goodfetch-frontier
    vitest-packages=sdks/typescript/collie-client sdks/typescript/foxhound
    vitest-t2-tiers=hermetic registry
    vitest-t2-tags-filter=!browser && !container
    pytest-packages=sdks/python/collie-client sdks/python/foxhound
    sinks=goodfetch-sink-s3
    sinks-touched=
    bench-targets=
    models=
    codegen-tests=false
    gate=full
    "#);
}

#[test]
fn local_mode_gives_the_same_selection_as_the_base_and_head_mode() {
    let workspace = repository();
    change_the_working_tree(&workspace);
    let local = workspace.xtask(&["affected", "--local"]);
    commit_all(&workspace, "Commit the working tree");

    let committed = workspace.xtask(&["affected", "--base", "origin/main", "--head", "HEAD"]);

    assert_eq!(committed.stdout, local.stdout);
}

/// A ticket's working tree against the integration branch it goes into: what
/// that branch already holds is not the ticket's change.
///
/// Covers: story:1-64
#[test]
fn local_mode_since_a_branch_reads_the_working_tree_against_its_merge_base() {
    let workspace = repository();
    workspace.write(
        "crates/foxhound/sinks/goodfetch-sink-s3/src/main.rs",
        b"fn main() { }\n",
    );
    commit_all(&workspace, "Change a Sink on the integration branch");
    workspace.git(&["branch", "integration"]);
    workspace.write("docs/index.md", b"# Changed docs\n");

    let since = workspace.xtask(&["affected", "--local", "--since", "integration"]);
    let against_main = workspace.xtask(&["affected", "--local"]);

    assert_eq!(
        (
            value(&since, "crates"),
            value(&since, "gate"),
            value(&since, "jobs"),
        ),
        (String::new(), "docs".to_owned(), r#"["docs"]"#.to_owned(),)
    );
    assert_eq!(
        (value(&against_main, "crates"), value(&against_main, "gate")),
        ("goodfetch-sink-s3".to_owned(), "full".to_owned())
    );
}

#[test]
fn local_mode_without_origin_main_is_an_error() {
    let workspace = repository();
    workspace.git(&["update-ref", "-d", "refs/remotes/origin/main"]);

    let outcome = workspace.xtask(&["affected", "--local"]);

    assert_eq!(outcome.code, 2);
    assert!(outcome.stderr.contains("origin/main"), "{}", outcome.stderr);
}

/// The visual job runs when a change reaches a package holding a visual test,
/// found where the `visual` projects look: never in a `fixtures/` folder.
#[rstest]
#[case::reaching_a_visual_test(
    "sdks/typescript/foxhound/src/run.visual.spec.ts",
    r#"["pre-merge","sinks","visual"]"#
)]
#[case::reaching_only_a_fixture_named_like_one(
    "sdks/typescript/foxhound/tests/fixtures/page.visual.spec.ts",
    r#"["pre-merge","sinks"]"#
)]
fn change_reaching_a_package_with_a_visual_test_selects_the_visual_job(
    #[case] visual_test: &str,
    #[case] jobs: &str,
) {
    let workspace = repository();
    workspace.write(visual_test, b"// A visual test.\n");
    commit_all(&workspace, "Add the visual test");
    workspace.git(&["tag", "with-visual-test"]);
    workspace.write(
        "sdks/typescript/collie-client/src/index.ts",
        b"// Changed.\n",
    );
    commit_all(&workspace, "Change the client the Foxhound SDK depends on");

    let outcome = workspace.xtask(&["affected", "--base", "with-visual-test", "--head", "change"]);

    assert_eq!(outcome.code, 0);
    assert_eq!(value(&outcome, "jobs"), jobs);
}

/// A TypeScript and a Python package that declare no other member, beside
/// the fixture's, committed and tagged `with-other`; `setup` adds what the
/// case reads first.
fn with_other_packages(workspace: &Workspace, setup: impl FnOnce(&Workspace)) {
    workspace.write(
        "sdks/typescript/other/package.json",
        br#"{ "name": "@goodfetch/other", "version": "0.0.0", "private": true }"#,
    );
    workspace.write(
        "sdks/python/other/pyproject.toml",
        b"[project]\nname = \"goodfetch-other\"\nversion = \"0.0.0\"\n",
    );
    setup(workspace);
    commit_all(workspace, "Add the other packages");
    workspace.git(&["tag", "with-other"]);
}

/// The packages a change reaches, by `xtask affected --base with-other`.
fn reached_packages(workspace: &Workspace) -> (String, String) {
    let outcome = workspace.xtask(&["affected", "--base", "with-other", "--head", "change"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    (
        value(&outcome, "vitest-packages"),
        value(&outcome, "pytest-packages"),
    )
}

/// What the root runner configs import, and a pytest plugin, run in every
/// package's tests, whatever the package declares (the incremental gate's
/// review, F1).
#[test]
fn a_package_every_run_of_its_runner_loads_reaches_every_package_of_its_ecosystem() {
    let workspace = repository();
    with_other_packages(&workspace, |workspace| {
        workspace.write(
            "vitest.config.ts",
            b"import { CaseLogReporter } from \"@goodfetch/collie-client/case-log\";\nexport default {};\n",
        );
        workspace.write(
            "sdks/python/collie-client/pyproject.toml",
            b"[project]\nname = \"goodfetch-collie-client\"\nversion = \"0.0.0\"\n\n[project.entry-points.pytest11]\nplugin = \"goodfetch_collie_client.plugin\"\n",
        );
    });
    workspace.write(
        "sdks/typescript/collie-client/src/index.ts",
        b"export {};\n",
    );
    workspace.write(
        "sdks/python/collie-client/src/goodfetch_collie_client/plugin.py",
        b"",
    );
    commit_all(&workspace, "Change the loaded packages");

    assert_eq!(
        reached_packages(&workspace),
        (
            "sdks/typescript/collie-client sdks/typescript/foxhound sdks/typescript/other"
                .to_owned(),
            "sdks/python/collie-client sdks/python/foxhound sdks/python/other".to_owned()
        )
    );
}

/// A package that imports a member it does not declare, through the root
/// package's hoisted dependency, is reached by it as by a declared one.
#[test]
fn an_undeclared_import_of_a_member_reaches_the_importer() {
    let workspace = repository();
    with_other_packages(&workspace, |workspace| {
        workspace.write(
            "sdks/typescript/other/tests/frames.spec.ts",
            b"import { frames } from '@goodfetch/collie-client/frames';\n",
        );
        workspace.write(
            "sdks/python/other/tests/test_frames.py",
            b"\"\"\"Frames.\"\"\"\n\nfrom goodfetch_collie_client.frames import frames\n",
        );
    });
    workspace.write(
        "sdks/typescript/collie-client/src/frames.ts",
        b"export {};\n",
    );
    workspace.write(
        "sdks/python/collie-client/src/goodfetch_collie_client/frames.py",
        b"",
    );
    commit_all(&workspace, "Change the frames");

    assert_eq!(
        reached_packages(&workspace),
        (
            "sdks/typescript/collie-client sdks/typescript/foxhound sdks/typescript/other"
                .to_owned(),
            "sdks/python/collie-client sdks/python/foxhound sdks/python/other".to_owned()
        )
    );
}

const TESTING: &str = "# Testing\n\n## Writing a test\n\nProse.\n\n## Quality register\n\n| Row | Limit |\n|---|---|\n| a | 1 |\n";

/// The fixture with TESTING.md on `origin/main`.
fn repository_with_testing() -> Workspace {
    let workspace = repository();
    workspace.write("TESTING.md", TESTING.as_bytes());
    commit_all(&workspace, "Add TESTING.md");
    workspace.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    workspace
}

/// The parts of a changed document are read from git, its base's version
/// against its head's: a prose edit of TESTING.md takes the docs gate, and
/// an edit of its Quality register runs perf, in either mode (hygiene
/// backlog E1).
#[rstest]
#[case::prose(("Prose.", "Reworded prose."), "docs")]
#[case::the_quality_register(("| a | 1 |", "| a | 2 |"), "full")]
fn a_change_to_testing_md_takes_the_gate_of_the_parts_it_changes(
    #[case] edit: (&str, &str),
    #[case] gate: &str,
) {
    let workspace = repository_with_testing();
    workspace.write("TESTING.md", TESTING.replace(edit.0, edit.1).as_bytes());

    let local = workspace.xtask(&["affected", "--local"]);
    commit_all(&workspace, "Edit TESTING.md");
    let committed = workspace.xtask(&["affected", "--base", "origin/main", "--head", "HEAD"]);

    assert_eq!(local.code, 0, "{}", local.stderr);
    assert_eq!(
        (value(&local, "gate"), value(&committed, "gate")),
        (gate.to_owned(), gate.to_owned())
    );
}

/// A crate declaring `[package.metadata.goodfetch] reads` for a TypeScript or
/// Python workspace package is selected when only that package changes, and
/// dropped if the read edge is removed (#4299).
#[rstest]
#[case::typescript_sdk("sdks/typescript/foxhound/src/generated/types.ts")]
#[case::python_sdk("sdks/python/foxhound/src/goodfetch_foxhound/generated/models.py")]
fn change_to_a_non_rust_package_selects_the_crates_whose_tests_read_it(#[case] changed_path: &str) {
    let workspace = repository();
    workspace.write(
        "crates/foxhound/goodfetch-frontier/Cargo.toml",
        br#"[package]
name = "goodfetch-frontier"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
goodfetch-engine = { path = "../../goodfetch-engine" }

[package.metadata.goodfetch]
reads = ["sdks/python/foxhound", "sdks/typescript/foxhound"]
"#,
    );
    commit_all(&workspace, "Declare non-Rust package reads");
    workspace.git(&["tag", "with-reads"]);

    workspace.write(changed_path, b"// Changed SDK file.\n");
    commit_all(&workspace, "Change the SDK package");

    let with_edge = workspace.xtask(&["affected", "--base", "with-reads", "--head", "change"]);
    assert_eq!(with_edge.code, 0, "{}", with_edge.stderr);
    assert_eq!(value(&with_edge, "crates"), "goodfetch-frontier");
    assert_eq!(value(&with_edge, "bench-targets"), "");

    // Removing the read edge drops the crate from selection.
    let without_workspace = repository();
    without_workspace.write(changed_path, b"// Changed SDK file.\n");
    commit_all(&without_workspace, "Change the SDK package without reads");

    let without_edge = without_workspace.xtask(&["affected", "--base", "main", "--head", "change"]);
    assert_eq!(without_edge.code, 0, "{}", without_edge.stderr);
    assert_eq!(value(&without_edge, "crates"), "");
}

/// `[package.metadata.goodfetch] reads` fails closed when it names a folder
/// that is not a pnpm or uv workspace package (#4299).
#[test]
fn unknown_reads_package_folder_fails_closed() {
    let workspace = repository();
    workspace.write(
        "crates/foxhound/goodfetch-frontier/Cargo.toml",
        br#"[package]
name = "goodfetch-frontier"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
goodfetch-engine = { path = "../../goodfetch-engine" }

[package.metadata.goodfetch]
reads = ["sdks/typescript/does-not-exist"]
"#,
    );
    commit_all(&workspace, "Declare unknown package read");

    let outcome = workspace.xtask(&["affected", "--base", "main", "--head", "change"]);
    assert_ne!(outcome.code, 0, "{}", outcome.stdout);
    assert!(
        outcome.stderr.contains("sdks/typescript/does-not-exist"),
        "{}",
        outcome.stderr
    );
}

/// `[package.metadata.goodfetch] reads` is not supported in the Kennel
/// workspace and fails `xtask affected` closed (#4299).
#[test]
fn kennel_reads_metadata_fails_closed() {
    let workspace = repository();
    with_a_kennel(&workspace);
    workspace.write(
        "kennel/crates/goodfetch-kennel/Cargo.toml",
        br#"[package]
name = "goodfetch-kennel"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
goodfetch-engine = { path = "../../../crates/goodfetch-engine" }

[package.metadata.goodfetch]
runs = ["goodfetch-proving-ground"]
reads = ["sdks/typescript/foxhound"]
"#,
    );
    commit_all(&workspace, "Declare reads in Kennel manifest");

    let outcome = workspace.xtask(&["affected", "--base", "with-kennel", "--head", "change"]);
    assert_ne!(outcome.code, 0, "{}", outcome.stdout);
    assert!(
        outcome
            .stderr
            .contains("is not supported in the Kennel workspace"),
        "{}",
        outcome.stderr
    );
}

/// `xtask/Cargo.toml` declares `[package.metadata.goodfetch] reads` for every
/// non-Rust package read by `package_readmes.rs` and `release_publish.rs`
/// (#4299).
#[test]
fn xtask_manifest_reads_covers_non_rust_packages_read_by_its_tests() {
    let manifest_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest_path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", manifest_path.display()));
    let manifest: toml::Value = toml::from_str(&text)
        .unwrap_or_else(|error| panic!("parsing {}: {error}", manifest_path.display()));
    let reads: std::collections::BTreeSet<&str> =
        manifest["package"]["metadata"]["goodfetch"]["reads"]
            .as_array()
            .expect("xtask/Cargo.toml must declare [package.metadata.goodfetch] reads")
            .iter()
            .map(|entry| entry.as_str().expect("reads entries must be strings"))
            .collect();

    for expected in [
        "adapters/collie/ai-sdk",
        "adapters/collie/langchain",
        "adapters/collie/mastra",
        "integrations/collie/activepieces",
        "integrations/collie/n8n",
        "sdks/python/collie",
        "sdks/python/collie-client",
        "sdks/typescript/collie",
        "sdks/typescript/collie-client",
        "test-support/typescript",
    ] {
        assert!(
            reads.contains(expected),
            "xtask/Cargo.toml [package.metadata.goodfetch] reads is missing `{expected}`: {reads:?}"
        );
    }
}

/// Editing only a Guard-v2-verified zero-step narrowed domain recipe file
/// (`ci/just/dev.just`) produces `gate=quick` (never `gate=full` or
/// `gate=docs`), while a literal-reader test naming it or a non-zero-step
/// domain recipe file (`ci/just/formal.just`) produces `gate=full` (`R4`, #4347).
#[test]
fn dev_just_edit_routes_to_quick_unless_read_by_a_test() {
    let workspace = repository();
    workspace.write("ci/just/dev.just", b"fmt:\n    echo fmt\n");
    commit_all(&workspace, "Edit dev helper recipe");

    let dev_only = workspace.xtask(&["affected", "--base", "main", "--head", "change"]);
    assert_eq!(dev_only.code, 0, "{}", dev_only.stderr);
    assert_eq!(value(&dev_only, "gate"), "quick", "{}", dev_only.stdout);
    assert_eq!(value(&dev_only, "jobs"), "[]", "{}", dev_only.stdout);

    // Adding a test literal-reader in a crate widens to gate=full.
    workspace.write(
        "crates/goodfetch-conformance/src/lib.rs",
        b"pub const RECIPES: &str = \"ci/just/dev.just\";\n",
    );
    workspace.git(&["checkout", "main"]);
    workspace.write(
        "crates/goodfetch-conformance/src/lib.rs",
        b"pub const RECIPES: &str = \"ci/just/dev.just\";\n",
    );
    commit_all(&workspace, "Add reader on main");
    workspace.git(&["checkout", "change"]);
    workspace.git(&["merge", "--no-edit", "main"]);
    workspace.write("ci/just/dev.just", b"fmt:\n    echo fmt2\n");
    commit_all(&workspace, "Edit dev helper again");

    let with_reader = workspace.xtask(&["affected", "--base", "main", "--head", "change"]);
    assert_eq!(with_reader.code, 0, "{}", with_reader.stderr);
    assert_eq!(
        value(&with_reader, "gate"),
        "full",
        "{}",
        with_reader.stdout
    );
    assert!(
        value(&with_reader, "crates").contains("goodfetch-conformance"),
        "{}",
        with_reader.stdout
    );

    // Non-zero-step narrowed domain file routes to gate=full.
    let formal_ws = repository();
    formal_ws.write("ci/just/formal.just", b"miri:\n    echo miri\n");
    commit_all(&formal_ws, "Edit formal recipe");
    let formal = formal_ws.xtask(&["affected", "--base", "main", "--head", "change"]);
    assert_eq!(formal.code, 0, "{}", formal.stderr);
    assert_eq!(value(&formal, "gate"), "full", "{}", formal.stdout);
}

/// A change to shared code depended on by every Sink selects every Sink's
/// suite and the `sinks` job.
///
/// Covers: story:1-53
#[test]
fn a_shared_sink_change_selects_every_sink_suite() {
    let workspace = repository();
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write(
        "crates/foxhound/sinks/goodfetch-sink-pg/Cargo.toml",
        b"[package]\nname = \"goodfetch-sink-pg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\ngoodfetch-engine = { path = \"../../../goodfetch-engine\" }\n",
    );
    workspace.write(
        "crates/foxhound/sinks/goodfetch-sink-pg/src/main.rs",
        b"fn main() {}\n",
    );
    commit_all(&workspace, "Add second sink");
    workspace.git(&["switch", "--quiet", "change"]);
    workspace.git(&["merge", "--no-edit", "main"]);
    workspace.write("crates/goodfetch-engine/src/lib.rs", b"//! Shared.\n");
    commit_all(&workspace, "Change shared crate");

    let outcome = workspace.xtask(&["affected", "--base", "main", "--head", "change"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        value(&outcome, "sinks"),
        "goodfetch-sink-pg goodfetch-sink-s3",
        "{}",
        outcome.stdout
    );
}

/// A negated `"tests"` directory-exclusion guard (`if name != "tests" ... { ... }`)
/// in a crate's own source does not widen a change under that crate's `tests/`
/// folder to dependants, whereas a positive equality check (`name == "tests"`)
/// still widens.
#[test]
fn negated_tests_literal_comparison_does_not_widen_crate_tests_change() {
    let workspace = repository();
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write(
        "crates/goodfetch-engine/src/lib.rs",
        b"pub fn walk(name: &str) { if name != \"tests\" && \"tests\" != name { visit(name); } }\n",
    );
    commit_all(&workspace, "Add negated tests guard in engine");
    workspace.git(&["switch", "--quiet", "change"]);
    workspace.git(&["merge", "--no-edit", "main"]);
    workspace.write(
        "crates/goodfetch-engine/tests/it/local.rs",
        b"#[test] fn local_only() {}\n",
    );
    commit_all(&workspace, "Change engine integration test");

    let narrowed = workspace.xtask(&["affected", "--base", "main", "--head", "change"]);
    assert_eq!(narrowed.code, 0, "{}", narrowed.stderr);
    assert_eq!(
        value(&narrowed, "crates"),
        "goodfetch-engine",
        "negated comparison must not widen to goodfetch-frontier:\n{}",
        narrowed.stdout
    );

    // Changing `!=` to `==` on `main` must still widen to dependants.
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write(
        "crates/goodfetch-engine/src/lib.rs",
        b"pub fn is_tests(name: &str) -> bool { name == \"tests\" }\n",
    );
    commit_all(&workspace, "Switch guard to positive equality");
    workspace.git(&["switch", "--quiet", "change"]);
    workspace.git(&["merge", "--no-edit", "main"]);

    let widened = workspace.xtask(&["affected", "--base", "main", "--head", "change"]);
    assert_eq!(widened.code, 0, "{}", widened.stderr);
    assert_eq!(
        value(&widened, "crates"),
        "goodfetch-engine goodfetch-frontier",
        "positive equality comparison must still widen to dependants:\n{}",
        widened.stdout
    );
}
