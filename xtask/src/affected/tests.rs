//! The selection rules, as named cases of changed paths over one fixture
//! workspace that holds both Products' crates, the sink processes, both
//! Products' TypeScript and Python packages, and a browser package's visual test
//! (spec #130, Testing Decisions).
//! Covers: story:1-52, story:1-53, story:1-64

use std::collections::BTreeSet;

use rstest::rstest;

use super::selection::{Job, Selection, select};
use super::workspace::{Crate, Ecosystem, Kennel, Package, Workspace};
use super::{ChangedParts, RepoPath, WorkspaceMembers, select_with_readers};

fn names(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn library(name: &str, folder: &str, dependencies: &[&str]) -> Crate {
    Crate {
        name: name.to_owned(),
        folder: RepoPath::new(folder),
        dependencies: names(dependencies),
        built_from: names(dependencies),
        build_dependencies: BTreeSet::new(),
        benches: BTreeSet::new(),
        examples: BTreeSet::new(),
        executable: false,
        proc_macro: false,
        build_scripts: BTreeSet::new(),
        runs: BTreeSet::new(),
        reads: BTreeSet::new(),
    }
}

fn executable(name: &str, folder: &str, dependencies: &[&str]) -> Crate {
    Crate {
        executable: true,
        ..library(name, folder, dependencies)
    }
}

fn with_benches(benches: &[&str], krate: Crate) -> Crate {
    Crate {
        benches: names(benches),
        ..krate
    }
}

/// A crate whose tests also depend on `dev`, which its build does not.
fn testing_with(dev: &[&str], krate: Crate) -> Crate {
    let mut dependencies = krate.dependencies.clone();
    dependencies.extend(names(dev));
    Crate {
        dependencies,
        ..krate
    }
}

/// A crate whose tests run the executables of `runs`.
fn running(runs: &[&str], krate: Crate) -> Crate {
    Crate {
        runs: names(runs),
        ..krate
    }
}

/// A crate whose tests read files inside the non-Rust package folders `reads`.
fn reading(reads: &[&str], krate: Crate) -> Crate {
    Crate {
        reads: reads.iter().map(|folder| RepoPath::new(*folder)).collect(),
        ..krate
    }
}

fn package(ecosystem: Ecosystem, name: &str, folder: &str, dependencies: &[&str]) -> Package {
    let dependencies = names(dependencies);
    Package {
        ecosystem,
        name: name.to_owned(),
        folder: RepoPath::new(folder),
        runtime_dependencies: dependencies.clone(),
        dependencies,
        runs: BTreeSet::new(),
        loaded_by_every_run: false,
    }
}

/// A package whose tests run the executables of `runs`.
fn package_running(runs: &[&str], package: Package) -> Package {
    Package {
        runs: names(runs),
        ..package
    }
}

/// Adds dev-only or test-imported workspace dependencies (which affect
/// runner selection but not `runtime_dependencies` / `krate.reads`).
fn package_dev_depending(dev_dependencies: &[&str], mut package: Package) -> Package {
    package.dependencies.extend(names(dev_dependencies));
    package
}

/// Marks a package as loaded by every run of its ecosystem's runner.
fn package_loaded_by_every_run(package: Package) -> Package {
    Package {
        loaded_by_every_run: true,
        ..package
    }
}

/// Collie's crates outside `crates/foxhound/`, Foxhound's inside it, the sink
/// processes and their shared code under `crates/foxhound/sinks/` (the sink
/// protocol is `goodfetch-protocol`'s), each Product's packages, and a visual
/// test in a browser package, which takes its screenshots through the shared
/// test-support package. Test support is a dev-dependency only, and the
/// conformance crate's and test-support packages' tests run the Proving
/// ground's and the Products' executables, as in the repository. The
/// Kennel is built on the protocol crate, and its tests run test support's
/// Scripted engine and Collie's Daemon (ADR 0141).
fn fixture() -> Workspace {
    Workspace {
        crates: crates(),
        packages: packages(),
        visual_tests: vec![RepoPath::new("widgets/src/screens/run.visual.test.tsx")],
        models: Vec::new(),
        miri_crates: BTreeSet::new(),
        loom_crates: BTreeSet::new(),
        kennel: Kennel {
            dependencies: names(&["goodfetch-protocol"]),
            runs: names(&["goodfetch-test-support", "goodfetch-collie"]),
        },
    }
}

fn crates() -> Vec<Crate> {
    vec![
        library("goodfetch-protocol", "crates/goodfetch-protocol", &[]),
        library(
            "goodfetch-test-support",
            "crates/goodfetch-test-support",
            &[],
        ),
        with_benches(
            &["engine"],
            testing_with(
                &["goodfetch-test-support"],
                library(
                    "goodfetch-engine",
                    "crates/goodfetch-engine",
                    &["goodfetch-protocol"],
                ),
            ),
        ),
        executable(
            "goodfetch-collie",
            "crates/goodfetch-collie",
            &["goodfetch-engine"],
        ),
        with_benches(
            &["frontier"],
            library(
                "goodfetch-frontier",
                "crates/foxhound/goodfetch-frontier",
                &["goodfetch-engine"],
            ),
        ),
        executable(
            "goodfetch-foxhound",
            "crates/foxhound/goodfetch-foxhound",
            &["goodfetch-engine", "goodfetch-frontier"],
        ),
        library(
            "goodfetch-sink-shared",
            "crates/foxhound/sinks/goodfetch-sink-shared",
            &["goodfetch-protocol"],
        ),
        executable(
            "goodfetch-sink-kafka",
            "crates/foxhound/sinks/goodfetch-sink-kafka",
            &["goodfetch-sink-shared"],
        ),
        executable(
            "goodfetch-sink-s3",
            "crates/foxhound/sinks/goodfetch-sink-s3",
            &["goodfetch-sink-shared"],
        ),
        testing_with(
            &["goodfetch-test-support"],
            executable("goodfetch-proving-ground", "proving-ground", &[]),
        ),
        running(
            &[
                "goodfetch-proving-ground",
                "goodfetch-collie",
                "goodfetch-foxhound",
            ],
            testing_with(
                &["goodfetch-test-support"],
                library(
                    "goodfetch-conformance",
                    "crates/goodfetch-conformance",
                    &["goodfetch-protocol"],
                ),
            ),
        ),
        executable("xtask", "xtask", &[]),
    ]
}

fn packages() -> Vec<Package> {
    use Ecosystem::{Python, TypeScript};
    vec![
        package(
            TypeScript,
            "@goodfetch/collie-client",
            "sdks/typescript/collie-client",
            &[],
        ),
        package(
            TypeScript,
            "@goodfetch/collie",
            "sdks/typescript/collie",
            &["@goodfetch/collie-client"],
        ),
        package(
            TypeScript,
            "@goodfetch/foxhound",
            "sdks/typescript/foxhound",
            &["@goodfetch/collie-client"],
        ),
        package(
            TypeScript,
            "@goodfetch/widgets",
            "widgets",
            &["@goodfetch/test-support"],
        ),
        package(TypeScript, "@goodfetch/widgets-extra", "widgets/extra", &[]),
        package_running(
            &["goodfetch-collie", "goodfetch-proving-ground"],
            package(
                TypeScript,
                "@goodfetch/test-support",
                "test-support/typescript",
                &[],
            ),
        ),
        package(
            Python,
            "goodfetch-collie-client",
            "sdks/python/collie-client",
            &[],
        ),
        package(
            Python,
            "goodfetch-collie",
            "sdks/python/collie",
            &["goodfetch-collie-client"],
        ),
        package(
            Python,
            "goodfetch-foxhound",
            "sdks/python/foxhound",
            &["goodfetch-collie-client"],
        ),
        package_running(
            &["goodfetch-proving-ground"],
            package(Python, "goodfetch-test-support", "test-support/python", &[]),
        ),
    ]
}

fn select_paths(paths: &[&str]) -> Selection {
    let paths: Vec<RepoPath> = paths.iter().map(|path| RepoPath::new(*path)).collect();
    select(&fixture(), &paths, &ChangedParts::default())
}

/// The value of the selection's `key=value` line for `key`.
fn value(selection: &Selection, key: &str) -> String {
    let text = selection.to_string();
    let prefix = format!("{key}=");
    let line = text
        .lines()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no `{key}` line in:\n{text}"));
    line[prefix.len()..].to_owned()
}

#[rstest]
// The lab's own workflow runs on `rnd/` (ADR 0032); the tier selects nothing.
#[case::nothing_for_rnd(&["rnd/lab/src/cli.ts"], "[]")]
#[case::docs_jobs_only_for_docs(&["docs/collie/index.md", "website/index.html"], r#"["docs"]"#)]
#[case::nothing_beyond_quick_for_top_level_markdown(&["GLOSSARY.md"], "[]")]
#[case::pre_merge_and_sinks_for_a_crate(&["crates/foxhound/sinks/goodfetch-sink-s3/src/main.rs"], r#"["pre-merge","sinks"]"#)]
#[case::pre_merge_and_sinks_for_a_package(&["sdks/python/collie/src/goodfetch_collie/client.py"], r#"["pre-merge","sinks"]"#)]
#[case::perf_for_a_crate_with_bench_targets(&["crates/foxhound/goodfetch-frontier/src/lib.rs"], r#"["pre-merge","sinks","perf"]"#)]
#[case::evaluation_for_prompts(&["crates/goodfetch-engine/src/agent/prompts/act.md"], r#"["pre-merge","sinks","perf","visual","evaluation","kennel"]"#)]
// Collie's tests alone read their request snapshots (#2238).
#[case::evaluation_for_request_snapshots(&["crates/goodfetch-collie/tests/it/request-snapshots/act.snap"], r#"["pre-merge","sinks","evaluation"]"#)]
// The catalog is the docs' reference too (spec #130, Pre-merge suite), and
// the Kennel is built on the protocol crate (ADR 0141).
#[case::evaluation_docs_and_kennel_for_catalog_descriptions(&["crates/goodfetch-protocol/src/catalog/act.rs"], r#"["pre-merge","sinks","perf","visual","docs","evaluation","kennel"]"#)]
// The Kennel's own workspace selects its checks and nothing else (ADR 0141).
#[case::only_kennel_for_the_kennels_code(&["kennel/crates/goodfetch-kennel/src/state.rs"], r#"["kennel"]"#)]
#[case::only_kennel_for_the_kennels_lockfile(&["kennel/Cargo.lock", "kennel/deny.toml"], r#"["kennel"]"#)]
#[case::evaluation_for_skills(&["skills/collie/SKILL.md"], r#"["pre-merge","sinks","perf","visual","docs","evaluation","kennel"]"#)]
#[case::every_job_but_evaluation_for_workspace_inputs(&["Cargo.lock"], r#"["pre-merge","sinks","perf","visual","docs","kennel"]"#)]
// The visual job runs when a visual test, a Reference screenshot, a runner's
// config, the pinned image or the code a visual test exercises changes.
#[case::visual_for_a_vitest_visual_test(&["sdks/typescript/collie/src/page.visual.test.tsx"], r#"["pre-merge","sinks","visual"]"#)]
#[case::visual_for_a_playwright_visual_test(&["sdks/typescript/collie/src/page.visual.spec.ts"], r#"["pre-merge","sinks","visual"]"#)]
#[case::visual_for_a_vitest_reference_screenshot(&["sdks/typescript/collie/src/__screenshots__/page.visual.test.tsx/page-1.png"], r#"["pre-merge","sinks","visual"]"#)]
#[case::visual_for_a_playwright_reference_screenshot(&["sdks/typescript/collie/src/page.visual.spec.ts-snapshots/page.png"], r#"["pre-merge","sinks","visual"]"#)]
#[case::visual_for_the_playwright_config(&["playwright.config.ts"], r#"["pre-merge","sinks","perf","visual","docs","kennel"]"#)]
#[case::visual_for_the_pinned_image(&["ci/visual/image.toml"], r#"["pre-merge","sinks","perf","visual","docs","kennel"]"#)]
#[case::visual_for_code_a_visual_test_exercises(&["widgets/src/app.tsx"], r#"["pre-merge","sinks","visual"]"#)]
#[case::visual_for_a_package_a_visual_test_depends_on(&["test-support/typescript/src/screenshot.ts"], r#"["pre-merge","sinks","visual"]"#)]
#[case::no_visual_for_a_package_no_visual_test_reaches(&["sdks/typescript/collie/src/index.ts"], r#"["pre-merge","sinks"]"#)]
#[case::no_visual_for_a_nested_package_without_visual_tests(&["widgets/extra/src/table.tsx"], r#"["pre-merge","sinks"]"#)]
// Test support's tests run Collie's executable, and the browser package with its
// visual test depends on test support.
#[case::visual_for_an_executable_a_visual_tests_package_runs(&["crates/goodfetch-collie/src/main.rs"], r#"["pre-merge","sinks","visual","kennel"]"#)]
#[case::nothing_for_no_change(&[], "[]")]
fn changed_paths_select_their_jobs(#[case] paths: &[&str], #[case] jobs: &str) {
    let selection = select_paths(paths);

    assert_eq!(value(&selection, "jobs"), jobs);
}

// The Kennel's job runs for a change its build or its tests reach: its own
// workspace, the protocol crate it is built on, the code of the executables
// its tests run (test support's Scripted engine and Collie's Daemon), and a
// file no member owns, such as the `clippy.toml` its Clippy reads (ADR 0141).
#[rstest]
#[case::the_protocol_it_is_built_on(&["crates/goodfetch-protocol/src/lib.rs"])]
#[case::the_scripted_engines_script_format(&["crates/goodfetch-test-support/src/script.rs"])]
#[case::the_engines_home_layout(&["crates/goodfetch-engine/src/home.rs"])]
#[case::a_file_no_member_owns(&["clippy.toml"])]
fn the_kennel_runs_for_a_change_its_build_or_tests_reach(#[case] paths: &[&str]) {
    let selection = select_paths(paths);

    assert!(
        selection.selects(Job::Kennel),
        "{}",
        value(&selection, "jobs")
    );
}

#[rstest]
#[case::the_proving_ground(&["proving-ground/src/main.rs"])]
fn the_kennel_does_not_run_for_a_change_neither_its_build_nor_its_tests_reach(
    #[case] paths: &[&str],
) {
    let selection = select_paths(paths);

    assert!(
        !selection.selects(Job::Kennel),
        "{}",
        value(&selection, "jobs")
    );
}

// The local gate runs its quick form only when no test, benchmark, model,
// container or Evaluation reads the change, and its docs form when, of
// those, every path is a document: Markdown the Quick suite alone checks
// (ADR 0135). Any other file, or no change at all, takes the quick form, as
// does ADR 0037's matrix, from which `xtask codegen` builds the Feature
// inventory that `just lint` checks (#2476).
#[rstest]
#[case::top_level_markdown(&["GLOSSARY.md", "AGENTS.md"], "docs")]
#[case::an_adr(&["docs/adr/0135-local-gate.md"], "docs")]
#[case::the_scope_matrix(&["docs/adr/0037-v1-scope-matrix.md"], "quick")]
#[case::the_scope_matrix_with_another_adr(
    &["docs/adr/0037-v1-scope-matrix.md", "docs/adr/0135-local-gate.md"],
    "quick"
)]
#[case::research_notes(&["rnd/research/2026-11-04-notes.MD", "website/README.md"], "docs")]
#[case::docs_and_website(&["docs/collie/index.md", "website/index.html"], "quick")]
#[case::the_lab(&["rnd/lab/src/cli.ts"], "quick")]
#[case::an_image_beside_the_adrs(&["docs/adr/0135-local-gate.md", "docs/adr/flow.svg"], "quick")]
#[case::no_change(&[], "quick")]
#[case::the_quality_register(&["TESTING.md"], "full")]
#[case::the_quality_register_manifest(&["ci/quality-register.toml"], "full")]
#[case::a_crate(&["crates/goodfetch-collie/src/main.rs"], "full")]
#[case::markdown_a_crate_owns(&["crates/foxhound/README.md"], "full")]
#[case::a_skill(&["skills/collie/SKILL.md"], "full")]
#[case::a_prompt(&["crates/goodfetch-engine/src/agent/prompts/act.md"], "full")]
#[case::a_workspace_input(&["Cargo.lock"], "full")]
#[case::docs_with_a_crate(&["docs/adr/0135-local-gate.md", "crates/goodfetch-collie/src/main.rs"], "full")]
#[case::a_visual_input(&["ci/visual/image.toml"], "full")]
#[case::the_kennel(&["kennel/README.md"], "full")]
fn the_gate_is_quick_only_when_no_job_but_the_docs_runs(
    #[case] paths: &[&str],
    #[case] gate: &str,
) {
    let selection = select_paths(paths);

    assert_eq!(value(&selection, "gate"), gate);
}

// xtask's codegen tests are `tests/` tests, which the Quick suite never
// runs, so a change to what they alone check selects them beside it: the
// emitter and the xtask modules it renders through, the protocol crate's
// files their fixture holds as they are or whose items the emitter writes
// into it, and their own fixture, test file and snapshots. Commit f6abad1cf changed the
// emitter and the catalog's sections and merged on the quick gate with 37 of
// them red (issue 2892). Another change to the protocol crate, to xtask or
// to xtask's other tests leaves them to the Pre-merge suite.
#[rstest]
#[case::the_emitters_root(&["xtask/src/codegen.rs"], "true")]
#[case::the_emitter(&["xtask/src/codegen/emit.rs"], "true")]
#[case::feature_schemas(&["xtask/src/features/files.rs"], "true")]
#[case::the_feature_inventory(&["xtask/src/features.rs"], "true")]
#[case::the_licence_allowlist(&["xtask/src/license_allowlist.rs"], "true")]
#[case::the_refusal_samples(&["xtask/src/compat/refusals.rs"], "true")]
#[case::the_skew_jobs(&["xtask/src/compat/jobs.rs"], "true")]
#[case::the_product_version(&["xtask/src/product_version.rs"], "true")]
#[case::the_products_folders(&["xtask/src/products.rs"], "true")]
#[case::the_attached_engines_name(&["crates/goodfetch-protocol/src/cli.rs"], "true")]
#[case::the_engine_path_variables(&["crates/goodfetch-protocol/src/settings/deployment.rs"], "true")]
#[case::the_format_types(&["crates/goodfetch-protocol/src/formats.rs"], "true")]
#[case::the_refusal_types(&["crates/goodfetch-protocol/src/refusals.rs"], "true")]
#[case::the_tests(&["xtask/tests/it_heavy_fixtures/codegen.rs"], "true")]
#[case::their_workspace_helper(&["xtask/tests/common/workspace.rs"], "true")]
#[case::their_fixture(&["xtask/tests/fixtures/codegen/crates/goodfetch-protocol/generated/catalog.json"], "true")]
#[case::their_snapshot(&["xtask/tests/it_heavy_fixtures/snapshots/it_heavy_fixtures__codegen__sdks__typescript__collie-client__src__generated.snap"], "true")]
#[case::another_protocol_module(&["crates/goodfetch-protocol/src/foxhound.rs"], "false")]
#[case::another_xtask_module(&["xtask/src/gate/plan.rs"], "false")]
#[case::another_compat_module(&["xtask/src/compat.rs"], "false")]
#[case::another_settings_module(&["crates/goodfetch-protocol/src/settings.rs"], "false")]
#[case::another_xtask_test(&["xtask/tests/it_gate/affected.rs"], "false")]
#[case::another_tests_snapshot(&["xtask/tests/it_gate/snapshots/it_gate__affected__selection.snap"], "false")]
#[case::a_crate(&["crates/goodfetch-engine/src/lib.rs"], "false")]
#[case::a_workspace_input(&["Cargo.lock"], "false")]
#[case::no_change(&[], "false")]
fn a_change_to_what_only_the_codegen_tests_check_selects_them(
    #[case] paths: &[&str],
    #[case] selected: &str,
) {
    let selection = select_paths(paths);

    assert_eq!(value(&selection, "codegen-tests"), selected);
}

/// Each protocol file that the codegen tests' fixture holds as it is, a case
/// of `xtask/tests/it/codegen.rs`'s
/// `the_fixtures_catalog_module_is_the_protocol_crates_own`, selects those
/// tests, so a file the fixture comes to copy cannot drift from it on a
/// quick merge.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]
fn each_protocol_file_the_codegen_fixture_copies_selects_the_codegen_tests() {
    let tests =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/it_heavy_fixtures/codegen.rs");
    let text = std::fs::read_to_string(&tests).unwrap();
    let copy_test = text
        .find("fn the_fixtures_catalog_module_is_the_protocol_crates_own(")
        .expect("the codegen tests check the fixture's copies");
    let attributes = &text[text[..copy_test].rfind("#[rstest]").unwrap()..copy_test];
    let copies: Vec<String> = attributes
        .lines()
        .filter_map(|line| line.trim().strip_prefix("#[case::"))
        .map(|case| {
            let file = case.split('"').nth(1).expect("a case names its file");
            format!("crates/goodfetch-protocol/{file}")
        })
        .collect();

    assert!(!copies.is_empty(), "the fixture copies no protocol file");
    let unselected: Vec<String> = copies
        .into_iter()
        .filter(|path| value(&select_paths(&[path.as_str()]), "codegen-tests") != "true")
        .collect();
    assert_eq!(unselected, Vec::<String>::new());
}

/// Writes `text` to `path` under `root`, its folders first.
#[expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]
fn write(root: &std::path::Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A test that reads a file no member owns names it in a string literal: a
/// change to that file alone selects the test's member and the full gate
/// (finding 586-9). A document the Quick suite alone checks (top-level
/// Markdown, `docs/`, `rnd/`, `website/`) is read only by a literal naming
/// the file itself: a literal naming one of its folders is a fixture path or
/// a word (`"docs" =>`), and xtask's checks that walk those folders run in
/// `just lint`, which the quick gate runs. A comment or a possessive names a
/// file without reading it (#2041).
#[rstest]
#[case::glossary_and_adrs_beside_a_folder_named_by_a_fixture(
    r#"workspace.write("docs/adr/0135-local-gate.md", "");"#,
    &["GLOSSARY.md", "docs/adr/0086-politeness.md", "docs/adr/0138-analysis.md"],
    "docs",
    false
)]
#[case::an_adr_beside_its_folder_as_a_word(
    r#"match segment { "docs" => 1, _ => 0 }"#,
    &["docs/adr/0086-politeness.md"],
    "docs",
    false
)]
#[case::research_beside_its_folder_as_a_word(
    r#"const SKIPPED: [&str; 1] = ["rnd"];"#,
    &["rnd/lab/src/cli.ts"],
    "quick",
    false
)]
#[case::a_comment_naming_the_file(
    "/// `TESTING.md`'s path traversal cases.\n//! See TESTING.md\".\n",
    &["GLOSSARY.md"],
    "docs",
    false
)]
#[case::a_possessive_in_a_string(
    r#"#[expect(unused, reason = "GLOSSARY.md's terms")]"#,
    &["GLOSSARY.md"],
    "docs",
    false
)]
#[case::an_adr_the_code_reads(
    r#"const MATRIX: &str = "docs/adr/0037-v1-scope-matrix.md";"#,
    &["GLOSSARY.md", "docs/adr/0037-v1-scope-matrix.md"],
    "full",
    true
)]
#[case::a_document_a_test_reads(
    r#"let notes = include_str!("../../../NOTES.md"); // its rows"#,
    &["NOTES.md"],
    "full",
    true
)]
fn a_document_is_read_only_where_code_names_the_file_itself(
    #[case] source: &str,
    #[case] paths: &[&str],
    #[case] gate: &str,
    #[case] selected: bool,
) {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "crates/goodfetch-collie/tests/it.rs", source);
    let members = WorkspaceMembers {
        workspace: fixture(),
        cargo_packages: Vec::new(),
    };
    let paths: Vec<RepoPath> = paths.iter().map(|path| RepoPath::new(*path)).collect();

    let selection =
        select_with_readers(root.path(), &members, &paths, &ChangedParts::default()).unwrap();

    assert_eq!(
        (
            value(&selection, "gate"),
            value(&selection, "crates")
                .split(' ')
                .any(|krate| krate == "goodfetch-collie"),
        ),
        (gate.to_owned(), selected)
    );
}

/// xtask's commands run at the repository's root, so its literals naming a
/// document there are its checks' inputs, which `just lint` and the floor
/// guard run in the quick gate, or its fixture workspaces' files; its tests
/// reach the repository's own documents from their folder, through `../`.
#[rstest]
#[case::a_fixture_file(r##"workspace.write("NOTES.md", b"# Notes\n");"##, "docs")]
#[case::a_test_reading_the_repository_document(
    r#"const NOTES: &str = include_str!("../../../NOTES.md");"#,
    "full"
)]
fn xtask_reads_a_document_only_through_a_path_from_its_folder(
    #[case] source: &str,
    #[case] gate: &str,
) {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "xtask/tests/it/notes.rs", source);
    let members = WorkspaceMembers {
        workspace: fixture(),
        cargo_packages: Vec::new(),
    };

    let selection = select_with_readers(
        root.path(),
        &members,
        &[RepoPath::new("NOTES.md")],
        &ChangedParts::default(),
    )
    .unwrap();

    assert_eq!(value(&selection, "gate"), gate);
}

/// `xtask counts`, in the perf job, holds the counted rows to the limits
/// of `TESTING.md`'s Quality register, so a change to it runs perf whatever
/// test reads it; the register check, in `just lint`, runs in either gate.
#[test]
fn a_change_to_the_register_runs_perf() {
    let selection = select_paths(&["TESTING.md"]);

    assert!(selection.selects(Job::Perf), "{selection}");

    let manifest = select_paths(&["ci/quality-register.toml"]);

    assert!(manifest.selects(Job::Perf), "{manifest}");
}

/// TESTING.md as a change's base holds it, for the cases below.
const TESTING_BEFORE: &str = "# Testing\n\nIntro.\n\n## Writing a test\n\nProse.\n\n### Time budgets\n\n| Suite | Where | Budget |\n|---|---|---|\n| Quick | host | 10 min |\n\n## Quality register\n\n| Row | Limit |\n|---|---|\n| a | 1 |\n";

/// A test reads a document's parts by their heading lines, which its
/// member's code names in a string literal: a change to a part no reader
/// names takes the docs gate, a change to a named part selects its readers,
/// and a member that names the document but none of its headings reads it
/// whole. The Quality register's part alone runs perf (hygiene backlog E1).
#[rstest]
#[case::prose_no_reader_names(
    r####"const T: &str = include_str!("../../../TESTING.md"); const S: &str = "### Time budgets";"####,
    ("Prose.", "Reworded prose."),
    "docs",
    false
)]
#[case::a_part_its_reader_names(
    r####"const T: &str = include_str!("../../../TESTING.md"); const S: &str = "### Time budgets";"####,
    ("| Quick | host | 10 min |", "| Quick | host | 12 min |"),
    "full",
    true
)]
#[case::a_reader_of_the_whole_document(
    r#"const T: &str = include_str!("../../../TESTING.md");"#,
    ("Prose.", "Reworded prose."),
    "full",
    true
)]
#[case::the_quality_register(
    r####"const T: &str = include_str!("../../../TESTING.md"); const S: &str = "### Time budgets";"####,
    ("| a | 1 |", "| a | 2 |"),
    "full",
    false
)]
#[case::a_renamed_heading_its_reader_names(
    r####"const T: &str = include_str!("../../../TESTING.md"); const S: &str = "### Time budgets";"####,
    ("### Time budgets", "### Budgets"),
    "full",
    true
)]
fn a_document_tests_read_by_part_selects_only_the_readers_of_its_changed_parts(
    #[case] source: &str,
    #[case] edit: (&str, &str),
    #[case] gate: &str,
    #[case] selected: bool,
) {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "xtask/tests/it/budgets.rs", source);
    let members = WorkspaceMembers {
        workspace: fixture(),
        cargo_packages: Vec::new(),
    };
    let testing = RepoPath::new("TESTING.md");
    let after = TESTING_BEFORE.replace(edit.0, edit.1);
    let mut parts = ChangedParts::default();
    parts.insert(testing.clone(), TESTING_BEFORE, &after);

    let selection = select_with_readers(root.path(), &members, &[testing], &parts).unwrap();

    assert_eq!(
        (
            value(&selection, "gate"),
            value(&selection, "crates")
                .split(' ')
                .any(|krate| krate == "xtask"),
        ),
        (gate.to_owned(), selected),
        "{selection}"
    );
}

/// A part runs from its heading line to the next heading of its level or
/// above, so a change inside a subsection changes every part around it; a
/// `#` line inside a fenced block is no heading, and a heading line that
/// appears twice names both parts.
#[test]
fn a_changed_part_is_named_by_its_heading_and_every_heading_around_it() {
    let before = "# Doc\n\n## One\n\n```sh\n# not a heading\n```\n\n### Inner\n\na\n\n## Two\n\nb\n\n### Inner\n\nc\n";
    let after = before.replace("a\n", "z\n");
    let mut parts = ChangedParts::default();
    let path = RepoPath::new("DOC.md");
    parts.insert(path.clone(), before, &after);

    assert_eq!(
        parts
            .changed(&path)
            .unwrap()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["# Doc", "## One", "### Inner"]
    );
    assert!(
        !parts.headings(&path).unwrap().contains("# not a heading"),
        "a fenced line is no heading"
    );
}

#[rstest]
#[case::sink_protocol_reaches_every_sink(&["crates/goodfetch-protocol/src/sink.rs"], "goodfetch-sink-kafka goodfetch-sink-s3")]
#[case::shared_sink_code_reaches_every_sink(&["crates/foxhound/sinks/goodfetch-sink-shared/src/lib.rs"], "goodfetch-sink-kafka goodfetch-sink-s3")]
#[case::one_sink_reaches_itself(&["crates/foxhound/sinks/goodfetch-sink-s3/src/main.rs"], "goodfetch-sink-s3")]
#[case::other_crate_reaches_no_sink(&["crates/goodfetch-collie/src/main.rs"], "")]
fn changed_sinks_are_the_sinks_a_change_reaches(#[case] paths: &[&str], #[case] sinks: &str) {
    let selection = select_paths(paths);

    assert_eq!(value(&selection, "sinks-touched"), sinks);
}

#[rstest]
#[case::one_sink(&["crates/foxhound/sinks/goodfetch-sink-s3/src/main.rs"])]
#[case::no_sink(&["crates/goodfetch-collie/src/main.rs"])]
fn every_sink_runs_until_the_merge_queue_exists(#[case] paths: &[&str]) {
    let selection = select_paths(paths);

    assert_eq!(
        value(&selection, "sinks"),
        "goodfetch-sink-kafka goodfetch-sink-s3"
    );
}

#[test]
fn no_sink_runs_without_the_pre_merge_suite() {
    let selection = select_paths(&["docs/collie/index.md"]);

    assert_eq!(value(&selection, "sinks"), "");
}

#[rstest]
#[case::crate_and_its_dependants(&["crates/goodfetch-engine/src/lib.rs"], "goodfetch-engine/engine goodfetch-frontier/frontier")]
#[case::crate_without_dependants(&["crates/foxhound/goodfetch-frontier/benches/frontier.rs"], "goodfetch-frontier/frontier")]
#[case::crate_whose_dependants_have_none(&["crates/foxhound/sinks/goodfetch-sink-shared/src/lib.rs"], "")]
// A ceiling changed in `xtask perf`'s budget is checked at once on the bench
// targets of the crates it reads (ADR 0134).
#[case::ceilings_of_the_performance_budget(&["xtask/src/perf/budget.rs"], "goodfetch-frontier/frontier")]
// A newly pinned reference build is compared at once with every bench target
// (`drift.reference`, ADR 0140).
#[case::the_pinned_reference_build(&["ci/perf-reference.toml"], "goodfetch-engine/engine goodfetch-frontier/frontier")]
fn changed_crate_selects_its_and_its_dependants_bench_targets(
    #[case] paths: &[&str],
    #[case] bench_targets: &str,
) {
    let selection = select_paths(paths);

    assert_eq!(value(&selection, "bench-targets"), bench_targets);
}

#[rstest]
#[case::crate_and_its_dependants(&["crates/foxhound/sinks/goodfetch-sink-shared/src/lib.rs"], "goodfetch-sink-kafka goodfetch-sink-s3 goodfetch-sink-shared")]
#[case::dev_dependency_reaches_its_dependants(&["crates/goodfetch-test-support/src/lib.rs"], "goodfetch-conformance goodfetch-engine goodfetch-proving-ground goodfetch-test-support")]
#[case::no_crate(&["sdks/typescript/collie/src/index.ts"], "")]
// Its tests run the Proving ground's executable through the test tool manifest.
#[case::executable_reaches_the_crates_whose_tests_run_it(&["proving-ground/src/oracle.rs"], "goodfetch-conformance goodfetch-proving-ground")]
// The Products' executables are built from it, and the conformance crate's
// tests run them.
#[case::what_an_executable_is_built_from_reaches_the_crates_whose_tests_run_it(&["crates/goodfetch-engine/src/lib.rs"], "goodfetch-collie goodfetch-conformance goodfetch-engine goodfetch-foxhound goodfetch-frontier")]
// Only Foxhound's executable is built from it, and no Cargo dependency
// points from the conformance crate to it: the conformance crate's tests
// still run, as they drive that executable (#950's `goodfetch-fetch-tier`).
#[case::what_only_foxhounds_executable_is_built_from_reaches_the_crates_whose_tests_run_it(&["crates/foxhound/goodfetch-frontier/src/lib.rs"], "goodfetch-conformance goodfetch-foxhound goodfetch-frontier")]
fn changed_crates_list_them_and_their_dependants_for_cargo(
    #[case] paths: &[&str],
    #[case] crates: &str,
) {
    let selection = select_paths(paths);

    assert_eq!(value(&selection, "crates"), crates);
}

/// A crate reached only through `runs` selects its own tests: not its bench
/// targets, which run no executable, and not its dependants, which are
/// selected only when they name the executable in `runs` themselves (the
/// owner's « Oui » of 2026-11-04, issue 2090's F9). Here test support's
/// tests run the Proving ground, as in the repository; the engine
/// dev-depends on test support, and Collie, Foxhound and the frontier
/// depend on the engine.
#[rstest]
#[case::a_dependant_that_does_not_name_it(
    &[],
    "goodfetch-conformance goodfetch-proving-ground goodfetch-test-support"
)]
#[case::a_dependant_that_names_it(
    &["goodfetch-proving-ground"],
    "goodfetch-conformance goodfetch-engine goodfetch-proving-ground goodfetch-test-support"
)]
fn a_crate_reached_through_runs_selects_its_own_tests_alone(
    #[case] engine_runs: &[&str],
    #[case] crates: &str,
) {
    let mut workspace = fixture();
    for krate in &mut workspace.crates {
        match krate.name.as_str() {
            "goodfetch-test-support" => krate.runs = names(&["goodfetch-proving-ground"]),
            "goodfetch-engine" => krate.runs = names(engine_runs),
            _ => {}
        }
    }

    let selection = select(
        &workspace,
        &[RepoPath::new("proving-ground/src/oracle.rs")],
        &ChangedParts::default(),
    );

    assert_eq!(
        (
            value(&selection, "crates"),
            value(&selection, "bench-targets")
        ),
        (crates.to_owned(), String::new())
    );
}

#[rstest]
#[case::client_package_and_its_dependants(&["sdks/typescript/collie-client/src/index.ts"], "sdks/typescript/collie sdks/typescript/collie-client sdks/typescript/foxhound", "")]
#[case::python_package(&["sdks/python/collie/src/goodfetch_collie/client.py"], "", "sdks/python/collie")]
#[case::nested_package_owns_its_files(&["widgets/extra/src/table.tsx"], "widgets/extra", "")]
// The test-support packages' tests run these executables through the test
// tool manifest, and the browser package's run them through test support.
#[case::executable_reaches_the_packages_whose_tests_run_it(&["proving-ground/src/oracle.rs"], "test-support/typescript widgets", "test-support/python")]
#[case::what_an_executable_is_built_from_reaches_the_packages_whose_tests_run_it(&["crates/goodfetch-engine/src/lib.rs"], "test-support/typescript widgets", "")]
// Test support is no part of the Products' builds: its change changes no
// executable a package runs.
#[case::a_dev_dependency_reaches_no_package_through_an_executable(&["crates/goodfetch-test-support/src/lib.rs"], "", "")]
fn changed_packages_select_themselves_and_their_dependants(
    #[case] paths: &[&str],
    #[case] vitest: &str,
    #[case] pytest: &str,
) {
    let selection = select_paths(paths);

    assert_eq!(
        (
            value(&selection, "vitest-packages"),
            value(&selection, "pytest-packages")
        ),
        (vitest.to_owned(), pytest.to_owned())
    );
}

#[test]
fn shared_crate_change_selects_both_products_tests() {
    let selection = select_paths(&["crates/goodfetch-engine/src/lib.rs"]);

    insta::assert_snapshot!(selection, @r#"
    jobs=["pre-merge","sinks","perf","visual","kennel"]
    crates=goodfetch-collie goodfetch-conformance goodfetch-engine goodfetch-foxhound goodfetch-frontier
    vitest-packages=test-support/typescript widgets
    vitest-t2-tiers=hermetic
    vitest-t2-tags-filter=!browser && !container && !registry
    pytest-packages=
    sinks=goodfetch-sink-kafka goodfetch-sink-s3
    sinks-touched=
    bench-targets=goodfetch-engine/engine goodfetch-frontier/frontier
    models=
    codegen-tests=false
    gate=full
    "#);
}

/// A file of a crate's `tests/` folder is read by that crate's tests alone,
/// by no library or executable build: it reaches neither the crates and
/// packages whose tests run the crate's executable, nor the Kennel, nor the
/// crate's dependants or its bench targets (#2238).
#[test]
fn a_change_to_a_crates_tests_folder_reaches_its_tests_alone() {
    let mut workspace = fixture();
    for krate in &mut workspace.crates {
        if krate.name == "goodfetch-collie" {
            krate.benches = names(&["startup"]);
        }
    }

    let selection = select(
        &workspace,
        &[RepoPath::new(
            "crates/goodfetch-collie/tests/it/body_limits.rs",
        )],
        &ChangedParts::default(),
    );

    insta::assert_snapshot!(selection, @r#"
    jobs=["pre-merge","sinks"]
    crates=goodfetch-collie
    vitest-packages=
    vitest-t2-tiers=
    vitest-t2-tags-filter=
    pytest-packages=
    sinks=goodfetch-sink-kafka goodfetch-sink-s3
    sinks-touched=
    bench-targets=
    models=
    codegen-tests=false
    gate=full
    "#);
}

/// A file of a crate's `tests/` folder that a file outside that folder
/// names may be read by more than the crate's tests: a shared fixture
/// listing it, as the SSRF layers table lists Collie's runners, which test
/// support's test reads; the crate's own code including it, or its build
/// script watching it; another crate naming it from its folder, in one
/// literal, in pieces, through a variable named before or after, through
/// the parent of such a variable or in a doctest; a fixture line naming the
/// crate beside a path from `tests`; a file of a hidden folder. It keeps a
/// change to the crate's reach, here the conformance crate whose tests run
/// Collie's executable. A name of another file of the folder, or of a file
/// no `tests/` folder of that crate holds, and prose, leave it to the
/// crate's tests (#2238), as do the known limits of #2240. Literals that
/// would name the repository's own Collie tests from this file are split.
#[rstest]
#[case::a_path_built_from_pieces(
    "crates/goodfetch-conformance/src/lib.rs",
    r#"let cases = root.join("goodfetch-collie").join("tests").join("it");"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::a_path_built_through_a_variable(
    "test-support/python/src/goodfetch_test_support/cases.py",
    "CRATE = ROOT / \"crates\" / \"goodfetch-collie\"\n\n\ndef cases():\n    return CRATE / \"tests\" / \"it\"\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::a_build_script_watching_it(
    "crates/goodfetch-collie/build.rs",
    r#"println!("cargo::rerun-if-changed=tests/it/fixtures/page.html");"#,
    "crates/goodfetch-collie/tests/it/fixtures/page.html",
    true
)]
#[case::a_code_line_starting_with_a_star(
    "crates/goodfetch-conformance/src/lib.rs",
    concat!(
        "fn set(slot: &mut PathBuf) {\n    *slot = PathBuf::from(\"../goodfetch-",
        "collie/tests/it/log.rs\");\n}\n"
    ),
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::a_file_of_a_hidden_folder(
    ".cargo/config.toml",
    "[env]\nCOLLIE_CASES = { value = \"crates/goodfetch-collie/tests/it/cases\", relative = true }\n",
    "crates/goodfetch-collie/tests/it/cases/one.toml",
    true
)]
#[case::the_crates_readme_in_prose(
    "crates/goodfetch-collie/README.md",
    "Its tests in `tests/it` run its executable.\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
#[case::another_crate_anchoring_its_own_tests(
    "crates/goodfetch-conformance/tests/it/runs.rs",
    concat!(
        "const PRODUCT: &str = \"goodfetch-collie\";\n",
        r#"const SCRIPTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/fixtures");"#
    ),
    "crates/goodfetch-collie/tests/it/fixtures/one.json",
    false
)]
#[case::a_shared_fixture_naming_it(
    "test-support/fixtures/ssrf/layers.toml",
    r#"{ test = "crates/goodfetch-collie/tests/it/navigation_egress.rs::every_case", families = [] }"#,
    "crates/goodfetch-collie/tests/it/navigation_egress.rs",
    true
)]
#[case::the_crates_own_code_including_it(
    "crates/goodfetch-collie/src/pages.rs",
    concat!(
        r#"const PAGE: &str = include_str!("../"#,
        r#"tests/it/fixtures/page.html");"#
    ),
    "crates/goodfetch-collie/tests/it/fixtures/page.html",
    true
)]
#[case::the_crates_own_code_naming_its_folder(
    "crates/goodfetch-collie/src/pages.rs",
    r#"let pages = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");"#,
    "crates/goodfetch-collie/tests/it/fixtures/page.html",
    true
)]
// Split, so this file names no folder of the repository's own Collie tests.
#[case::another_crate_naming_a_folder_holding_it(
    "crates/goodfetch-conformance/src/lib.rs",
    concat!(
        r#"const CASES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../goodfetch-"#,
        r#"collie/tests/it");"#
    ),
    "crates/goodfetch-collie/tests/it/cases.rs",
    true
)]
#[case::a_name_of_another_file_of_the_folder(
    "test-support/fixtures/ssrf/layers.toml",
    r#"{ test = "crates/goodfetch-collie/tests/it/navigation_egress.rs::every_case", families = [] }"#,
    "crates/goodfetch-collie/tests/it/body_limits.rs",
    false
)]
#[case::the_crates_code_naming_a_unit_tests_file(
    "crates/goodfetch-collie/src/egress.rs",
    r#"const RUNNER: &str = "src/egress/tests/client.rs";"#,
    "crates/goodfetch-collie/tests/it/client.rs",
    false
)]
#[case::a_comment_naming_it(
    "crates/goodfetch-conformance/src/lib.rs",
    concat!(
        "//! Its cases mirror ../goodfetch-",
        "collie/tests/it/body_limits.rs."
    ),
    "crates/goodfetch-collie/tests/it/body_limits.rs",
    false
)]
#[case::prose_in_the_crates_own_files(
    "crates/goodfetch-collie/Cargo.toml",
    "# Its own executable, for the integration tests (tests/it/body_limits.rs).",
    "crates/goodfetch-collie/tests/it/body_limits.rs",
    false
)]
#[case::another_crates_tests_folder_by_its_own_path(
    "crates/goodfetch-engine/src/lib.rs",
    r#"const CASES: &str = "tests/it/body_limits.rs";"#,
    "crates/goodfetch-collie/tests/it/body_limits.rs",
    false
)]
#[case::a_fixture_splitting_the_crate_and_the_path(
    "test-support/fixtures/ssrf/layers.toml",
    r#"{ crate = "goodfetch-collie", test = "tests/it/navigation_egress.rs::every_case" }"#,
    "crates/goodfetch-collie/tests/it/navigation_egress.rs",
    true
)]
#[case::a_variable_naming_the_crate_further_down(
    "test-support/python/src/goodfetch_test_support/cases.py",
    "def cases():\n    return CRATE / \"tests\" / \"it\"\n\n\nCRATE = ROOT / \"crates\" / \"goodfetch-collie\"\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
// Split, so this file names no folder of the repository's own Collie tests.
#[case::a_doc_example_of_another_crate(
    "crates/goodfetch-conformance/src/lib.rs",
    concat!(
        "/// ```\n/// let cases = std::fs::read_dir(\"../goodfetch-",
        "collie/tests/it\").unwrap();\n/// ```\npub fn cases() {}\n"
    ),
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::a_fixture_splitting_the_crate_and_a_path_from_here(
    "test-support/fixtures/ssrf/layers.toml",
    r#"{ crate = "goodfetch-collie", test = "./tests/it/navigation_egress.rs" }"#,
    "crates/goodfetch-collie/tests/it/navigation_egress.rs",
    true
)]
// Split, so this file names no folder of the repository's own Collie tests.
#[case::a_doc_example_fenced_by_tildes(
    "crates/goodfetch-conformance/src/lib.rs",
    concat!(
        "//! ~~~\n//! let cases = std::fs::read_dir(\"../goodfetch-",
        "collie/tests/it\").unwrap();\n//! ~~~\n"
    ),
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::another_package_naming_the_crate_anchoring_its_own_tests(
    "test-support/python/src/goodfetch_test_support/cases.py",
    "PRODUCT = \"goodfetch-collie\"\nCASES = Path(__file__).resolve().parent / \"tests\" / \"it\"\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
#[case::another_package_naming_the_crate_anchoring_at_its_folder(
    "crates/goodfetch-conformance/web/cases.ts",
    "const PRODUCT = \"goodfetch-collie\";\nconst CASES = path.join(import.meta.dirname, \"tests\");\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
#[case::the_parent_of_a_value_naming_the_crate(
    "test-support/python/src/goodfetch_test_support/cases.py",
    "COLLIE_MANIFEST = ROOT / \"crates\" / \"goodfetch-collie\" / \"Cargo.toml\"\nCASES = COLLIE_MANIFEST.parent / \"tests\" / \"it\"\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
// Without the imported module naming the crate, an unresolved import stays narrow.
#[case::a_value_naming_the_crate_in_another_file(
    "test-support/python/src/goodfetch_test_support/cases.py",
    "from .crates import COLLIE\n\n\ndef cases():\n    return COLLIE / \"tests\" / \"it\"\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
// Blind spot 3 (spec #4191, #4233): a crate-rooted glob matching the changed
// `tests/` path keeps the crate's wide reach.
#[case::a_glob_naming_no_crate(
    "crates/goodfetch-conformance/web/cases.ts",
    r#"const cases = globSync("crates/*/tests/it/*.rs");"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
// Blind spot 4 (spec #4191, #4233): a Markdown table row pairing the crate and
// the `tests/` path across columns keeps the crate's wide reach.
#[case::a_markdown_table_splitting_the_crate_and_the_path(
    "test-support/fixtures/ssrf/README.md",
    "| goodfetch-collie | tests/it/navigation_egress.rs |\n",
    "crates/goodfetch-collie/tests/it/navigation_egress.rs",
    true
)]
// Rust AST-verified negated `"tests"` directory-exclusion guards
// (`if name != "tests" { ... }`, `if "tests" != name { ... }`) exclude `tests`
// directories rather than reading them. Non-`.rs` files always fail closed.
#[case::the_crates_own_code_excluding_tests_by_inequality(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk(name: &str) { if name != "tests" && name != "generated" { walk_dir(name); } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
#[case::the_crates_own_code_excluding_tests_by_reversed_inequality(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk(name: &str) { if "tests" != name { walk_dir(name); } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
#[case::the_crates_own_code_excluding_tests_by_parenthesized_inequality(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk(name: &str) { if (name != "tests") && (name != "generated") { walk_dir(name); } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
#[case::another_crate_excluding_tests_by_strict_inequality_fails_closed_non_rust(
    "crates/goodfetch-conformance/web/walk.ts",
    r#"if (krate === "goodfetch-collie" && name !== "tests") { walk(name); }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::nested_dir_guard_with_outer_continue_stays_narrow(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    for entry in entries {\n        if file_type.is_dir() {\n            if name != \"tests\" {\n                walk_dir(root, &path);\n            }\n            continue;\n        }\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
#[case::nested_dir_guard_with_outer_else_stays_narrow(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    if entry.is_dir() {\n        if name != \"tests\" && name != \"generated\" {\n            sources(&entry, into);\n        }\n    } else if name != \"tests.rs\" {\n        into.push(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
// Positive comparisons, path joins, `tests/...` paths, adjacent string-literal
// concatenation, guard-clause early exits, `else` branches, disjunctions,
// double-negations, casts, method calls, block-in-condition constructs,
// macros, attributes, byte/C strings, doctests, unparsable Rust, and non-`.rs`
// guards all fail closed and widen to the crate's reach.
#[case::negated_guard_with_early_continue_widens(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { for entry in entries { if name != "tests" { continue; } read(entry); } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::negated_guard_with_early_return_widens(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { if name != "tests" { return; } read(entry); }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::negated_guard_with_early_break_widens(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { for entry in entries { if name != "tests" { break; } } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::negated_guard_with_else_branch_widens(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { if name != "tests" { walk_src(); } else { read_tests(); } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::negated_else_if_guard_with_trailing_else_widens(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { if name == "generated" { skip(); } else if name != "tests" { walk_src(); } else { read_tests(); } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::ts_braceless_negated_guard_with_continue_widens(
    "crates/goodfetch-conformance/web/walk.ts",
    r#"if (krate === "goodfetch-collie" && name !== "tests") continue; readTests();"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_negated_guard_with_single_line_continue_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "if krate == \"goodfetch-collie\" and name != \"tests\": continue\nread(entry)\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_negated_guard_with_indented_else_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "if krate == \"goodfetch-collie\" and name != \"tests\":\n    walk_src()\nelse:\n    read_tests()\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::negated_guard_with_disjunction_widens(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { if name != "tests" || include_tests { walk_dir(); } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_negated_guard_with_or_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "if krate == \"goodfetch-collie\" and name != \"tests\" or include_tests:\n    walk()\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::negated_guard_with_double_negation_widens(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { if !(name != "tests") { read_tests(); } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_negated_guard_with_not_paren_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "if krate == \"goodfetch-collie\" and not (name != \"tests\"):\n    read_tests()\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::ts_negated_ternary_widens(
    "crates/goodfetch-conformance/web/walk.ts",
    r#"const dir = krate === "goodfetch-collie" && name !== "tests" ? a : b;"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::skip_while_negated_predicate_widens(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { let _ = entries.skip_while(|name| name != "tests"); }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_adjacent_string_concat_before_inequality_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "if \"crates/goodfetch-collie/\" \"tests\" != other:\n    pass\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_adjacent_string_concat_after_inequality_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "if krate == \"goodfetch-collie\" and other != \"tests\" \"/it/log.rs\":\n    pass\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_match_arm_guard_widens(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { match entry { e if e.file_name() != "tests" => (), e => read_tests(e), } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_match_on_bool_inequality_widens(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { match name != "tests" { false => read_tests(), true => {} } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_let_binding_deferred_guard_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    for entry in entries {\n        let skip = name != \"tests\";\n        if skip {\n            continue;\n        }\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::ts_const_binding_deferred_guard_widens(
    "crates/goodfetch-conformance/web/walk.ts",
    "const skip = krate === \"goodfetch-collie\" && name !== \"tests\";\nif (skip) continue;\nreadTests();\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_iterator_partition_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    let (_other, matched): (Vec<_>, Vec<_>) = entries.into_iter().partition(|e| e.file_name() != \"tests\");\n    read_all(&matched);\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_while_loop_inequality_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    while entry.file_name() != \"tests\" {\n        entry = next();\n    }\n    read_tests(entry);\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_ternary_expression_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "handler = skip if krate == \"goodfetch-collie\" and name != \"tests\" else read_tests\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_bool_comparison_eq_false_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    if (name != \"tests\") == false {\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_cast_as_u8_eq_zero_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    if (name != \"tests\") as u8 == 0 {\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_then_some_method_call_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    if (name != \"tests\").then_some(()).is_none() {\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_match_block_in_cond_before_continue_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    for entry in entries {\n        if name != \"tests\" && match mode { _ => true } {\n            continue;\n        }\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_unsafe_block_in_cond_before_continue_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    for entry in entries {\n        if name != \"tests\" && unsafe { true } {\n            continue;\n        }\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_const_block_in_cond_before_continue_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    for entry in entries {\n        if name != \"tests\" && const { true } {\n            continue;\n        }\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_early_exit_inside_cond_block_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    for entry in entries {\n        if name != \"tests\" && { continue; } {\n            walk_src();\n        }\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_macro_inside_then_branch_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "macro_rules! skip { () => { continue; }; }\nfn walk() {\n    for entry in entries {\n        if name != \"tests\" {\n            skip!();\n        }\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_safe_guard_and_path_join_in_same_file_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk(root: &std::path::Path, name: &str) {\n    if name != \"tests\" {\n        walk_dir(name);\n    }\n    let _ = root.join(\"tests\");\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_byte_str_tests_alongside_safe_guard_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk(name: &str) {\n    if name != \"tests\" { walk_dir(name); }\n    let _ = b\"tests\";\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_c_str_tests_alongside_safe_guard_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk(name: &str) {\n    if name != \"tests\" { walk_dir(name); }\n    let _ = c\"tests\";\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_macro_argument_tests_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk(name: &str) {\n    if matches!(name, \"tests\") { read_tests(); }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_raw_string_containing_quoted_tests_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    let script = r#\"path.join(\"tests\")\"#;\n    run(script);\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_doctest_bare_tests_alongside_safe_guard_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "/// ```\n/// let _ = root.join(\"tests\");\n/// ```\nfn walk(name: &str) {\n    if name != \"tests\" { walk_dir(name); }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_attribute_macro_tests_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "#[case(\"tests\")]\nfn walk(dir: &str) { read(dir); }\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_unparsable_source_fails_closed(
    "crates/goodfetch-collie/src/walk.rs",
    r#"if name != "tests" { walk_dir(name); }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_boundary_quote_raw_string_without_guard_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f() { let _ = r#\"tests\");\"#; }\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_boundary_quote_split_literal_with_guard_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f(name: &str) {\n    if name != \"tests\" { walk_dir(name); }\n    let _ = \"root.join(\\\"tests\";\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_trait_item_verbatim_tests_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn walk(name: &str) { if name != \"tests\" { walk_dir(name); } }\ntrait Dir { const NAME: &'static str = \"tests\" where Self: Sized; }\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_impl_item_verbatim_tests_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn walk(name: &str) { if name != \"tests\" { walk_dir(name); } }\nstruct S<T>(T);\nimpl<T> S<T> { const NAME: &'static str = \"tests\" where T: Sized; }\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_pat_verbatim_tests_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk(name: &str) { if name != \"tests\" { walk_dir(name); } match name { const { \"tests\" } => read_tests(), _ => {} } }\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_shebang_tests_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "#!/usr/bin/env -S cargo --arg=\"tests\"\npub fn f(name: &str) { if name != \"tests\" { walk_dir(name); } }\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_try_early_exit_in_then_branch_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f(name: &str) -> Result<(), ()> {\n    if name != \"tests\" { Err(())?; }\n    read_tests();\n    Ok(())\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_try_early_exit_in_condition_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f(name: &str) -> Option<()> {\n    if name != \"tests\" && None? { walk_dir(name); }\n    read_tests();\n    Some(())\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_assign_flag_inversion_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f(name: &str) {\n    let mut is_tests = true;\n    if name != \"tests\" { is_tests = false; }\n    if is_tests { read_tests(); }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_compound_assign_flag_inversion_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f(name: &str) {\n    let mut is_tests = true;\n    if name != \"tests\" { is_tests &= false; }\n    if is_tests { read_tests(); }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_loop_diverge_in_then_branch_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f(name: &str) {\n    if name != \"tests\" { loop {} }\n    read_tests();\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_while_diverge_in_then_branch_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f(name: &str) {\n    let forever = true;\n    if name != \"tests\" { while forever {} }\n    read_tests();\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_method_unwrap_in_then_branch_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f(name: &str) {\n    if name != \"tests\" { None::<()>.unwrap(); }\n    read_tests();\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_mut_ref_mutation_in_then_branch_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f(name: &str) {\n    let mut is_tests = true;\n    if name != \"tests\" { std::mem::replace(&mut is_tests, false); }\n    if is_tests { read_tests(); }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_aliased_panic_any_diverge_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "use std::panic::panic_any as bail;\npub fn f(name: &str) {\n    if name != \"tests\" { bail(\"skip\"); }\n    read_tests();\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_macro_literal_suffix_tests_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f(name: &str) -> &'static str {\n    if name != \"tests\" { walk_dir(name); }\n    stringify!(\"foo\"tests\"bar\")\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_panic_any_diverge_in_then_branch_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "pub fn f(name: &str) {\n    if name != \"tests\" { std::panic::panic_any(\"skip\"); }\n    read_tests();\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_inline_comment_after_colon_hiding_continue_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "if krate == \"goodfetch-collie\" and name != \"tests\":  # skip non-tests\n    continue\nread_tests(entry)\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_inline_comment_after_colon_hiding_else_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "if krate == \"goodfetch-collie\" and name != \"tests\":  # only non-tests\n    walk_src()\nelse:\n    read_tests()\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_slice_colon_before_suite_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "if krate == \"goodfetch-collie\" and name != \"tests\" and items[0:1]:\n    continue\nread_tests(entry)\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_inline_comment_before_brace_continue_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    for entry in entries {\n        if name != \"tests\" && is_dir // note: skip non-tests\n        {\n            continue;\n        }\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_inline_comment_before_else_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    if name != \"tests\" { walk_dir(); } // note\n    else { read_tests(); }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_backslash_continued_concat_before_inequality_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "if \"crates/goodfetch-collie/\" \\\n    \"tests\" != other:\n    pass\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_backslash_continued_concat_after_inequality_widens(
    "test-support/python/src/goodfetch_test_support/walk.py",
    "if krate == \"goodfetch-collie\" and other != \"tests\" \\\n    \"/it/log.rs\":\n    pass\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_raw_string_with_brace_before_continue_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    for entry in entries {\n        if name != \"tests\" {\n            let _ = r#\"a \" } b\"#;\n            continue;\n        }\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_loop_label_before_else_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    if name != \"tests\" { 'a: { walk_dir(); } } else { f('x'); }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::rust_utf8_block_comment_with_brace_before_continue_widens(
    "crates/goodfetch-collie/src/walk.rs",
    "fn walk() {\n    for entry in entries {\n        if name != \"tests\" { /* — } */ continue; }\n        read_tests(entry);\n    }\n}\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::the_crates_own_code_matching_tests_by_equality(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { if name == "tests" { read_tests(); } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::another_crate_matching_tests_by_strict_equality(
    "crates/goodfetch-conformance/web/walk.ts",
    r#"if (krate === "goodfetch-collie" && name === "tests") { readTests(); }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::the_crates_own_code_joining_tests_inside_inequality(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { if path != root.join("tests") { walk_dir(path); } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::python_path_division_with_tests_inside_inequality(
    "test-support/python/src/goodfetch_test_support/cases.py",
    "CRATE = ROOT / \"crates\" / \"goodfetch-collie\"\nif CRATE / \"tests\" != other:\n    pass\n",
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::the_crates_own_code_comparing_a_tests_subpath_by_inequality(
    "crates/goodfetch-collie/src/walk.rs",
    r#"fn walk() { if path != "tests/it/log.rs" { read(path); } }"#,
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
fn a_tests_file_named_outside_its_folder_keeps_its_crates_reach(
    #[case] reader: &str,
    #[case] text: &str,
    #[case] changed: &str,
    #[case] wide: bool,
) {
    let (selection, conformance) = selection_with_one_reader(reader, text, changed);

    assert_eq!(conformance, wide, "{selection}");
}

/// The selection for a change to `changed` in a tree where `reader` holds
/// `text`, and whether it selects the conformance crate.
fn selection_with_one_reader(reader: &str, text: &str, changed: &str) -> (Selection, bool) {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), reader, text);
    write(root.path(), changed, "");
    let members = WorkspaceMembers {
        workspace: fixture(),
        cargo_packages: Vec::new(),
    };
    let selection = select_with_readers(
        root.path(),
        &members,
        &[RepoPath::new(changed)],
        &ChangedParts::default(),
    )
    .unwrap();
    let conformance = value(&selection, "crates")
        .split(' ')
        .any(|krate| krate == "goodfetch-conformance");
    (selection, conformance)
}

/// A file no member owns and no change to which reaches every member, such
/// as a TLC model, is read by a member whose code names it in a string
/// literal: by its file name ending one, or by a folder that holds it, whole
/// or starting a longer path, in any quote, a TypeScript template literal's
/// too. A literal naming another file reads nothing.
#[rstest]
#[case::its_file_name(
    "crates/goodfetch-conformance/src/lib.rs",
    r#"let model = models.join("Sample.tla");"#,
    true
)]
#[case::a_folder_holding_it(
    "crates/goodfetch-conformance/src/lib.rs",
    r#"const SUPPORT: &str = "test-support";"#,
    true
)]
#[case::a_path_through_a_folder_holding_it(
    "crates/goodfetch-conformance/src/lib.rs",
    r#"const OTHER: &str = "test-support/models/other/Other.tla";"#,
    true
)]
#[case::a_folder_holding_it_in_single_quotes(
    "crates/goodfetch-conformance/scripts/models.py",
    "MODEL = ROOT / 'test-support/models/sample/' + NAME\n",
    true
)]
#[case::a_folder_holding_it_in_a_template_literal(
    "crates/goodfetch-conformance/web/models.ts",
    "const MODEL = `test-support/models/${name}`;",
    true
)]
#[case::another_files_name(
    "crates/goodfetch-conformance/src/lib.rs",
    r#"let model = models.join("Other.tla");"#,
    false
)]
fn a_file_no_member_owns_is_read_where_code_names_it_or_a_folder_holding_it(
    #[case] reader: &str,
    #[case] text: &str,
    #[case] read: bool,
) {
    let (selection, conformance) =
        selection_with_one_reader(reader, text, "test-support/models/sample/Sample.tla");

    assert_eq!(conformance, read, "{selection}");
}

#[test]
fn foxhound_side_change_outside_any_package_selects_all_of_foxhounds_tests() {
    let selection = select_paths(&["crates/foxhound/README.md"]);

    insta::assert_snapshot!(selection, @r#"
    jobs=["pre-merge","sinks","perf","docs"]
    crates=goodfetch-conformance goodfetch-foxhound goodfetch-frontier goodfetch-sink-kafka goodfetch-sink-s3 goodfetch-sink-shared
    vitest-packages=sdks/typescript/foxhound
    vitest-t2-tiers=hermetic browser container registry
    vitest-t2-tags-filter=
    pytest-packages=sdks/python/foxhound
    sinks=goodfetch-sink-kafka goodfetch-sink-s3
    sinks-touched=goodfetch-sink-kafka goodfetch-sink-s3
    bench-targets=goodfetch-frontier/frontier
    models=
    codegen-tests=false
    gate=full
    "#);
}

#[test]
fn workspace_input_change_selects_everything() {
    let selection = select_paths(&["justfile"]);

    insta::assert_snapshot!(selection, @r#"
    jobs=["pre-merge","sinks","perf","visual","docs","kennel"]
    crates=goodfetch-collie goodfetch-conformance goodfetch-engine goodfetch-foxhound goodfetch-frontier goodfetch-protocol goodfetch-proving-ground goodfetch-sink-kafka goodfetch-sink-s3 goodfetch-sink-shared goodfetch-test-support xtask
    vitest-packages=sdks/typescript/collie sdks/typescript/collie-client sdks/typescript/foxhound test-support/typescript widgets widgets/extra
    vitest-t2-tiers=hermetic browser container registry
    vitest-t2-tags-filter=
    pytest-packages=sdks/python/collie sdks/python/collie-client sdks/python/foxhound test-support/python
    sinks=goodfetch-sink-kafka goodfetch-sink-s3
    sinks-touched=goodfetch-sink-kafka goodfetch-sink-s3
    bench-targets=goodfetch-engine/engine goodfetch-frontier/frontier
    models=
    codegen-tests=false
    gate=full
    "#);
}

/// The members that own a visual test, which the visual job runs (the
/// incremental gate's re-review, N4).
#[test]
fn the_members_that_own_a_visual_test_are_known() {
    let members = super::WorkspaceMembers {
        workspace: fixture(),
        cargo_packages: Vec::new(),
    };

    assert!(members.owns_a_visual_test("widgets"));
    assert!(!members.owns_a_visual_test("test-support/typescript"));
}

#[test]
fn package_readme_change_selects_docs_job() {
    let selection = select_paths(&["sdks/typescript/collie/README.md"]);
    let rendered = selection.to_string();
    assert!(
        rendered.contains("\"docs\""),
        "package README edit must select Job::Docs:\n{rendered}"
    );
}

/// Under D2 (spec `#4187`, `#4212`), `T2` affected selection covers Rust,
/// TypeScript, Python, conformance, docs, and path-triggered formal checks
/// (`TLC`, `Miri`, `loom`).
#[rstest]
#[case::rust_crate(
    "crates/goodfetch-engine/src/lib.rs",
    "crates",
    "goodfetch-engine",
    "full"
)]
#[case::typescript_sdk(
    "sdks/typescript/collie/src/index.ts",
    "vitest-packages",
    "sdks/typescript/collie",
    "full"
)]
#[case::python_sdk(
    "sdks/python/collie/src/collie/__init__.py",
    "pytest-packages",
    "sdks/python/collie",
    "full"
)]
#[case::conformance_crate(
    "crates/goodfetch-conformance/src/lib.rs",
    "crates",
    "goodfetch-conformance",
    "full"
)]
fn t2_affected_selection_covers_each_surface(
    #[case] path: &str,
    #[case] key: &str,
    #[case] expected_member: &str,
    #[case] expected_gate: &str,
) {
    let selection = select_paths(&[path]);
    assert_eq!(value(&selection, "gate"), expected_gate, "{selection}");
    assert!(
        value(&selection, key)
            .split_whitespace()
            .any(|m| m == expected_member),
        "expected `{expected_member}` in `{key}`:\n{selection}"
    );
}

#[rstest]
#[case::ts_sdk_source_runs_unit_and_hermetic_only(
    &["sdks/typescript/collie/src/index.ts"],
    "hermetic",
    "!browser && !container && !registry"
)]
#[case::browser_component_test_triggers_browser_tier(
    &["widgets/src/button.test.tsx"],
    "hermetic browser",
    "!container && !registry"
)]
#[case::container_harness_triggers_container_tier(
    &["test-support/typescript/src/integrations.ts"],
    "hermetic container",
    "!browser && !registry"
)]
#[case::install_harness_triggers_registry_tier(
    &["sdks/typescript/collie/tests/install.install.test.ts"],
    "hermetic registry",
    "!browser && !container"
)]
#[case::package_manifest_triggers_registry_tier(
    &["sdks/typescript/collie/package.json"],
    "hermetic registry",
    "!browser && !container"
)]
#[case::rust_executable_build_closure_triggers_hermetic_only(
    &["crates/goodfetch-engine/src/lib.rs"],
    "hermetic",
    "!browser && !container && !registry"
)]
fn vitest_t2_tiers_follow_path_and_executable_closure_triggers(
    #[case] paths: &[&str],
    #[case] expected_tiers: &str,
    #[case] expected_filter: &str,
) {
    let selection = select_paths(paths);
    assert_eq!(
        value(&selection, "vitest-t2-tiers"),
        expected_tiers,
        "{selection}"
    );
    assert_eq!(
        value(&selection, "vitest-t2-tags-filter"),
        expected_filter,
        "{selection}"
    );
}

#[rstest]
#[case::rust_engine_skips_playwright_attached_mcp_sinks_canary(
    &["crates/goodfetch-engine/src/lib.rs"],
    false,
    false,
    false,
    false,
    false
)]
#[case::website_triggers_playwright_only(
    &["website/src/pages/index.tsx"],
    true,
    false,
    false,
    false,
    false
)]
#[case::goodfetch_page_triggers_attached_and_browser_canary(
    &["crates/goodfetch-page/src/lib.rs"],
    false,
    true,
    false,
    false,
    true
)]
#[case::goodfetch_cdp_triggers_attached_and_browser_canary(
    &["crates/goodfetch-cdp/src/lib.rs"],
    false,
    true,
    false,
    false,
    true
)]
#[case::engine_hooks_triggers_browser_canary(
    &["crates/goodfetch-engine/src/plugin_kinds/hook.rs"],
    false,
    false,
    false,
    false,
    true
)]
#[case::collie_hooks_triggers_browser_canary(
    &["crates/goodfetch-collie/tests/it/hooks.rs"],
    false,
    false,
    false,
    false,
    true
)]
#[case::protocol_does_not_trigger_browser_canary_or_docker_sinks(
    &["crates/goodfetch-protocol/src/lib.rs"],
    true,
    true,
    true,
    false,
    false
)]
#[case::collie_mcp_triggers_mcp_conformance(
    &["crates/goodfetch-collie/src/mcp/mod.rs"],
    false,
    false,
    true,
    false,
    false
)]
#[case::goodfetch_mcp_crate_triggers_mcp_conformance(
    &["crates/goodfetch-mcp/src/lib.rs"],
    false,
    false,
    true,
    false,
    false
)]
#[case::goodfetch_rpc_client_crate_triggers_mcp_conformance(
    &["crates/goodfetch-rpc-client/src/lib.rs"],
    false,
    false,
    true,
    false,
    false
)]
#[case::goodfetch_endpoint_guard_crate_triggers_mcp_conformance(
    &["crates/goodfetch-endpoint-guard/src/lib.rs"],
    false,
    false,
    true,
    false,
    false
)]
#[case::sink_crate_triggers_docker_sinks(
    &["crates/foxhound/sinks/goodfetch-sink-kafka/src/lib.rs"],
    false,
    false,
    false,
    true,
    false
)]
#[case::goodfetch_sink_src_triggers_docker_sinks(
    &["crates/foxhound/goodfetch-sink/src/postgres.rs"],
    false,
    false,
    false,
    true,
    false
)]
#[case::goodfetch_sink_it_triggers_docker_sinks(
    &["crates/foxhound/goodfetch-sink/tests/it/postgres.rs"],
    false,
    false,
    false,
    true,
    false
)]
fn t2_path_gating_predicates_match_expected_surfaces(
    #[case] paths: &[&str],
    #[case] expects_playwright: bool,
    #[case] expects_pytest_attached: bool,
    #[case] expects_mcp_conformance: bool,
    #[case] expects_docker_sinks: bool,
    #[case] expects_browser_canary: bool,
) {
    let mut ws = fixture();
    for (name, folder) in [
        ("goodfetch-page", "crates/goodfetch-page"),
        ("goodfetch-cdp", "crates/goodfetch-cdp"),
        ("goodfetch-mcp", "crates/goodfetch-mcp"),
        ("goodfetch-rpc-client", "crates/goodfetch-rpc-client"),
        (
            "goodfetch-endpoint-guard",
            "crates/goodfetch-endpoint-guard",
        ),
        ("goodfetch-sink", "crates/foxhound/goodfetch-sink"),
    ] {
        ws.crates.push(Crate {
            name: name.to_owned(),
            folder: RepoPath::new(folder),
            executable: false,
            proc_macro: false,
            dependencies: BTreeSet::new(),
            built_from: BTreeSet::new(),
            build_dependencies: BTreeSet::new(),
            runs: BTreeSet::new(),
            reads: BTreeSet::new(),
            benches: BTreeSet::new(),
            examples: BTreeSet::new(),
            build_scripts: BTreeSet::new(),
        });
    }
    let repo_paths: Vec<RepoPath> = paths.iter().map(|p| RepoPath::new(*p)).collect();
    let selection = select(&ws, &repo_paths, &ChangedParts::default());
    assert_eq!(
        selection.runs_playwright_in_t2(),
        expects_playwright,
        "t2-playwright mismatch for {paths:?}:\n{selection}"
    );
    assert_eq!(
        selection.runs_pytest_attached_in_t2(),
        expects_pytest_attached,
        "pytest-t2-attached mismatch for {paths:?}:\n{selection}"
    );
    assert_eq!(
        selection.runs_mcp_conformance_in_t2(),
        expects_mcp_conformance,
        "mcp-conformance-t2 mismatch for {paths:?}:\n{selection}"
    );
    assert_eq!(
        selection.runs_docker_sinks_in_t2(),
        expects_docker_sinks,
        "t2-docker-sinks mismatch for {paths:?}:\n{selection}"
    );
    assert_eq!(
        selection.runs_rust_browser_canary_in_t2(),
        expects_browser_canary,
        "rust-browser-canary mismatch for {paths:?}:\n{selection}"
    );
}

#[test]
fn t2_affected_selection_routes_docs_only_to_docs_gate() {
    let docs = select_paths(&[
        "docs/adr/0061-three-test-suites-each-run-by-one-just-command-under-a-time-budget.md",
    ]);
    assert_eq!(value(&docs, "gate"), "docs", "{docs}");
}

#[test]
fn t2_affected_selection_triggers_tlc_only_for_model_paths() {
    let mut ws = fixture();
    ws.models.push(super::workspace::Model {
        name: "scheduler".to_owned(),
        folder: RepoPath::new("test-support/models/scheduler"),
        traces: Vec::new(),
    });
    let tlc = select(
        &ws,
        &[RepoPath::new("test-support/models/scheduler/Scheduler.tla")],
        &ChangedParts::default(),
    );
    assert_eq!(value(&tlc, "gate"), "full");
    assert!(value(&tlc, "jobs").contains("\"tlc\""), "{tlc}");
    assert!(
        value(&tlc, "models")
            .split_whitespace()
            .any(|m| m == "scheduler"),
        "{tlc}"
    );
}

#[rstest]
#[case::engine_triggers_miri_and_loom("crates/goodfetch-engine/src/lib.rs", true, true)]
#[case::frontier_triggers_loom_only("crates/foxhound/goodfetch-frontier/src/lib.rs", false, true)]
#[case::miri_manifest_triggers_miri_only("ci/miri.toml", true, false)]
#[case::loom_manifest_triggers_loom_only("ci/loom.toml", false, true)]
#[case::unrelated_crate_triggers_neither("crates/goodfetch-conformance/src/lib.rs", false, false)]
fn t2_affected_selection_path_triggers_miri_and_loom(
    #[case] path: &str,
    #[case] expects_miri: bool,
    #[case] expects_loom: bool,
) {
    let mut ws = fixture();
    ws.miri_crates.insert("goodfetch-engine".to_owned());
    ws.loom_crates.insert("goodfetch-engine".to_owned());
    ws.loom_crates.insert("goodfetch-frontier".to_owned());

    let selection = select(&ws, &[RepoPath::new(path)], &ChangedParts::default());
    assert_eq!(
        selection.selects(Job::Miri),
        expects_miri,
        "miri mismatch for {path}:\n{selection}"
    );
    assert_eq!(
        selection.selects(Job::Loom),
        expects_loom,
        "loom mismatch for {path}:\n{selection}"
    );
}

/// Multi-file helper for Zeng et al. (MSR '24) regression-triad fixtures
/// (#4233): writes all `files` and `changed` into a temporary tree and returns
/// the selection plus whether the witness crate (`goodfetch-conformance`) was
/// selected.
fn selection_with_readers(files: &[(&str, &str)], changed: &str) -> (Selection, bool) {
    let root = tempfile::tempdir().unwrap();
    for (path, text) in files {
        write(root.path(), path, text);
    }
    write(root.path(), changed, "// witness test fixture\n");
    let members = WorkspaceMembers {
        workspace: fixture(),
        cargo_packages: Vec::new(),
    };
    let selection = select_with_readers(
        root.path(),
        &members,
        &[RepoPath::new(changed)],
        &ChangedParts::default(),
    )
    .unwrap();
    let conformance = value(&selection, "crates")
        .split(' ')
        .any(|krate| krate == "goodfetch-conformance");
    (selection, conformance)
}

/// Zeng et al. (MSR '24) regression triad (#4233): proves all 4 audited
/// `xtask::affected::readers` blind spots now select their witness tests
/// (`goodfetch-conformance`) when the target `tests/` file changes, while
/// negative controls prove no over-selection regressions.
#[rstest]
// Blind spot 1: folder walk in a file naming neither the crate's folder nor name.
#[case::blind_spot_1_rust_folder_walk(
    &[(
        "crates/goodfetch-conformance/src/lib.rs",
        "fn check() {\n    for entry in std::fs::read_dir(\"crates\").unwrap() {\n        let tests = entry.unwrap().path().join(\"tests/it\");\n        let _ = std::fs::read_to_string(tests.join(\"log.rs\"));\n    }\n}\n",
    )],
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::blind_spot_1_python_folder_walk(
    &[(
        "test-support/python/src/goodfetch_test_support/walk.py",
        "from pathlib import Path\ndef check(root: Path):\n    for crate in (root / \"crates\").iterdir():\n        yield crate / \"tests\" / \"it\"\n",
    )],
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::blind_spot_1_foxhound_walk_does_not_overselect_collie(
    &[(
        "crates/goodfetch-conformance/src/lib.rs",
        "fn check() {\n    for entry in std::fs::read_dir(\"crates/foxhound\").unwrap() {\n        let _ = entry.unwrap().path().join(\"tests/it\");\n    }\n}\n",
    )],
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
#[case::blind_spot_1_conftest_project_tests_does_not_overselect(
    &[(
        "test-support/python/tests/integration/conftest.py",
        "def make_project(project):\n    (project / \"tests\").mkdir(parents=True)\n",
    )],
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
// Blind spot 2: computed value whose crate only another file names.
#[case::blind_spot_2_python_cross_file_import(
    &[
        (
            "test-support/python/src/goodfetch_test_support/crates.py",
            "COLLIE = ROOT / \"crates\" / \"goodfetch-collie\"\n",
        ),
        (
            "test-support/python/src/goodfetch_test_support/cases.py",
            "from .crates import COLLIE\n\ndef cases():\n    return COLLIE / \"tests\" / \"it\"\n",
        ),
    ],
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::blind_spot_2_rust_cross_file_use(
    &[
        (
            "crates/goodfetch-conformance/src/paths.rs",
            "pub const COLLIE: &str = \"crates/goodfetch-collie\";\n",
        ),
        (
            "crates/goodfetch-conformance/src/lib.rs",
            "mod paths;\nuse crate::paths::COLLIE;\nfn cases() -> std::path::PathBuf { std::path::Path::new(COLLIE).join(\"tests/it\") }\n",
        ),
    ],
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::blind_spot_2_rust_super_import_in_non_mod_rs_module(
    &[
        (
            "crates/goodfetch-conformance/src/paths.rs",
            "pub const COLLIE: &str = \"crates/goodfetch-collie\";\n",
        ),
        (
            "crates/goodfetch-conformance/src/cases.rs",
            "use super::paths::COLLIE;\nfn cases() -> std::path::PathBuf { std::path::Path::new(COLLIE).join(\"tests/it\") }\n",
        ),
    ],
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::blind_spot_2_rust_self_import_in_non_mod_rs_module(
    &[
        (
            "crates/goodfetch-conformance/src/cases/paths.rs",
            "pub const COLLIE: &str = \"crates/goodfetch-collie\";\n",
        ),
        (
            "crates/goodfetch-conformance/src/cases.rs",
            "mod paths;\nuse self::paths::COLLIE;\nfn cases() -> std::path::PathBuf { std::path::Path::new(COLLIE).join(\"tests/it\") }\n",
        ),
    ],
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::blind_spot_2_ts_cross_file_import(
    &[
        (
            "crates/goodfetch-conformance/web/paths.ts",
            "export const COLLIE = \"crates/goodfetch-collie\";\n",
        ),
        (
            "crates/goodfetch-conformance/web/cases.ts",
            "import { COLLIE } from \"./paths\";\nexport const dir = path.join(COLLIE, \"tests\", \"it\");\n",
        ),
    ],
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::blind_spot_2_cross_file_naming_other_crate_does_not_overselect(
    &[
        (
            "test-support/python/src/goodfetch_test_support/crates.py",
            "ENGINE = ROOT / \"crates\" / \"goodfetch-engine\"\n",
        ),
        (
            "test-support/python/src/goodfetch_test_support/cases.py",
            "from .crates import ENGINE\n\ndef cases():\n    return ENGINE / \"tests\" / \"it\"\n",
        ),
    ],
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
// Blind spot 3: glob that names no crate (`crates/*/tests/...`).
#[case::blind_spot_3_double_star_glob(
    &[(
        "crates/goodfetch-conformance/web/cases.ts",
        r#"const cases = globSync("crates/**/tests/it/*.rs");"#,
    )],
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::blind_spot_3_mid_segment_wildcard_after_tests(
    &[(
        "crates/goodfetch-conformance/web/cases.ts",
        r#"const cases = globSync("crates/*/tests/it/log*.rs");"#,
    )],
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::blind_spot_3_mid_segment_wildcard_non_matching_does_not_overselect(
    &[(
        "crates/goodfetch-conformance/web/cases.ts",
        r#"const cases = globSync("crates/*/tests/it/other*.rs");"#,
    )],
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
#[case::blind_spot_3_crate_named_glob_with_wildcard_after_tests(
    &[(
        "crates/goodfetch-conformance/web/cases.ts",
        r#"const cases = globSync("crates/goodfetch-collie/tests/it/log*.rs");"#,
    )],
    "crates/goodfetch-collie/tests/it/log.rs",
    true
)]
#[case::blind_spot_3_vitest_unrooted_glob_does_not_overselect(
    &[(
        "vitest.config.ts",
        r#"export default { test: { include: ["**/tests/**/*.test.ts"] } };"#,
    )],
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
#[case::blind_spot_3_git_exclude_pathspec_does_not_overselect(
    &[(
        ".githooks/pre-push",
        "copies_paths=(':(exclude,glob)crates/**/tests/**')\n",
    )],
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
#[case::blind_spot_3_non_matching_extension_glob_does_not_overselect(
    &[(
        "crates/goodfetch-conformance/web/cases.ts",
        r#"const cases = globSync("crates/*/tests/it/*.toml");"#,
    )],
    "crates/goodfetch-collie/tests/it/log.rs",
    false
)]
// Blind spot 4: Markdown table splitting crate and tests path across columns.
#[case::blind_spot_4_markdown_table_backtick_cells(
    &[(
        "test-support/fixtures/ssrf/README.md",
        "| Crate | Runner |\n|---|---|\n| `goodfetch-collie` | `tests/it/navigation_egress.rs` |\n",
    )],
    "crates/goodfetch-collie/tests/it/navigation_egress.rs",
    true
)]
#[case::blind_spot_4_markdown_table_other_crate_does_not_overselect(
    &[(
        "test-support/fixtures/ssrf/README.md",
        "| goodfetch-engine | tests/it/navigation_egress.rs |\n",
    )],
    "crates/goodfetch-collie/tests/it/navigation_egress.rs",
    false
)]
#[case::blind_spot_4_markdown_table_other_file_does_not_overselect(
    &[(
        "test-support/fixtures/ssrf/README.md",
        "| goodfetch-collie | tests/it/other.rs |\n",
    )],
    "crates/goodfetch-collie/tests/it/navigation_egress.rs",
    false
)]
fn zeng_triad_regression_fixtures_close_all_four_readers_blind_spots(
    #[case] files: &[(&str, &str)],
    #[case] changed: &str,
    #[case] expected_wide: bool,
) {
    let (selection, conformance) = selection_with_readers(files, changed);

    assert_eq!(
        conformance, expected_wide,
        "expected wide={expected_wide} for changed={changed}:\n{selection}"
    );
}

#[test]
fn dual_manifest_adapter_folders_preserve_per_runner_identity_for_python_ts_and_shared_edits() {
    use Ecosystem::{Python, TypeScript};

    let mut workspace = fixture();
    for (ts_name, py_name, folder) in [
        (
            "@goodfetch/collie-langchain",
            "goodfetch-collie-langchain",
            "adapters/collie/langchain",
        ),
        (
            "@goodfetch/foxhound-langchain",
            "goodfetch-foxhound-langchain",
            "adapters/foxhound/langchain",
        ),
    ] {
        workspace
            .packages
            .push(package(TypeScript, ts_name, folder, &[]));
        workspace
            .packages
            .push(package(Python, py_name, folder, &[]));
    }

    for (folder, py_file, ts_file, shared_file) in [
        (
            "adapters/collie/langchain",
            "adapters/collie/langchain/src/goodfetch_collie_langchain/tools.py",
            "adapters/collie/langchain/src/index.ts",
            "adapters/collie/langchain/README.md",
        ),
        (
            "adapters/foxhound/langchain",
            "adapters/foxhound/langchain/src/goodfetch_foxhound_langchain/tools.py",
            "adapters/foxhound/langchain/src/index.ts",
            "adapters/foxhound/langchain/README.md",
        ),
    ] {
        // Planted break: Python-only edit in a dual-manifest folder selects only `pytest:<folder>`.
        let py_sel = select(
            &workspace,
            &[RepoPath::new(py_file)],
            &ChangedParts::default(),
        );
        assert_eq!(
            py_sel.members(),
            names(&[&format!("pytest:{folder}")]),
            "{py_sel}"
        );

        // TypeScript-only edit in a dual-manifest folder selects only `ts:<folder>`.
        let ts_sel = select(
            &workspace,
            &[RepoPath::new(ts_file)],
            &ChangedParts::default(),
        );
        assert_eq!(
            ts_sel.members(),
            names(&[&format!("ts:{folder}")]),
            "{ts_sel}"
        );

        // Shared file (README.md) in a dual-manifest folder selects both ecosystems.
        let both_sel = select(
            &workspace,
            &[RepoPath::new(shared_file)],
            &ChangedParts::default(),
        );
        assert_eq!(
            both_sel.members(),
            names(&[&format!("ts:{folder}"), &format!("pytest:{folder}")]),
            "{both_sel}"
        );
    }

    // WorkspaceMembers emits prefixed identities for dual-manifest folders and resolves folders back.
    let members = WorkspaceMembers {
        workspace,
        cargo_packages: Vec::new(),
    };
    let all: BTreeSet<String> = members.all().map(|(name, _)| name).collect();
    assert!(all.contains("ts:adapters/collie/langchain"));
    assert!(all.contains("pytest:adapters/collie/langchain"));
    assert!(!all.contains("adapters/collie/langchain"));
    assert_eq!(
        members
            .folder("pytest:adapters/collie/langchain")
            .as_deref(),
        Some("adapters/collie/langchain")
    );
    assert_eq!(
        members.folder("ts:adapters/foxhound/langchain").as_deref(),
        Some("adapters/foxhound/langchain")
    );
}

#[rstest]
#[case::typescript_sdk_direct("sdks/typescript/foxhound/src/generated/types.ts", true)]
#[case::typescript_sdk_transitive_dep("sdks/typescript/collie-client/src/index.ts", true)]
#[case::python_sdk_direct(
    "sdks/python/foxhound/src/goodfetch_foxhound/generated/models.py",
    true
)]
#[case::unrelated_package("widgets/src/index.ts", false)]
fn crate_reading_non_rust_packages_selects_its_tests_alone(
    #[case] changed_path: &str,
    #[case] selected: bool,
) {
    let mut workspace = fixture();
    let foxhound = workspace
        .crates
        .iter_mut()
        .find(|krate| krate.name == "goodfetch-foxhound")
        .unwrap();
    *foxhound = with_benches(
        &["instructions"],
        reading(
            &["sdks/typescript/foxhound", "sdks/python/foxhound"],
            std::mem::replace(foxhound, library("placeholder", "crates/placeholder", &[])),
        ),
    );
    let selection = select(
        &workspace,
        &[RepoPath::new(changed_path)],
        &ChangedParts::default(),
    );

    let expected_crates = if selected { "goodfetch-foxhound" } else { "" };
    assert_eq!(value(&selection, "crates"), expected_crates, "{selection}");
    // Tests alone are reached: bench targets and dependants stay out.
    assert_eq!(value(&selection, "bench-targets"), "", "{selection}");
    assert!(!selection.selects(Job::Perf), "{selection}");

    // Removing the read edge drops the crate from selection.
    let without_edge = select(
        &fixture(),
        &[RepoPath::new(changed_path)],
        &ChangedParts::default(),
    );
    assert_eq!(value(&without_edge, "crates"), "", "{without_edge}");
}

/// Fixture mirroring the repository's `test-support/*` runner fan-out,
/// `package.runs` on both Products, and dev/import cycles between
/// `test-support/*` and both SDKs, plus `reads` on `goodfetch-collie`,
/// `goodfetch-foxhound`, and `goodfetch-test-support`.
fn fixture_with_reads_and_test_support_cycles() -> Workspace {
    let mut workspace = fixture();
    for krate in &mut workspace.crates {
        match krate.name.as_str() {
            "goodfetch-collie" => {
                krate.reads = ["sdks/typescript/collie", "sdks/python/collie"]
                    .into_iter()
                    .map(RepoPath::new)
                    .collect();
            }
            "goodfetch-foxhound" => {
                krate.reads = ["sdks/typescript/foxhound", "sdks/python/foxhound"]
                    .into_iter()
                    .map(RepoPath::new)
                    .collect();
            }
            "goodfetch-test-support" => {
                krate.reads = [RepoPath::new("test-support/typescript")]
                    .into_iter()
                    .collect();
            }
            _ => {}
        }
    }
    for pkg in &mut workspace.packages {
        let placeholder = package(pkg.ecosystem, "", "", &[]);
        let current = std::mem::replace(pkg, placeholder);
        *pkg = match current.name.as_str() {
            "@goodfetch/test-support" => package_loaded_by_every_run(package_dev_depending(
                &["@goodfetch/collie", "@goodfetch/foxhound"],
                package_running(
                    &[
                        "goodfetch-collie",
                        "goodfetch-foxhound",
                        "goodfetch-proving-ground",
                    ],
                    current,
                ),
            )),
            "goodfetch-test-support" => package_loaded_by_every_run(package_dev_depending(
                &["goodfetch-collie", "goodfetch-foxhound"],
                package_running(
                    &[
                        "goodfetch-collie",
                        "goodfetch-foxhound",
                        "goodfetch-proving-ground",
                    ],
                    current,
                ),
            )),
            "@goodfetch/collie" | "@goodfetch/foxhound" => {
                package_dev_depending(&["@goodfetch/test-support"], current)
            }
            "goodfetch-collie" | "goodfetch-foxhound" => {
                package_dev_depending(&["goodfetch-test-support"], current)
            }
            _ => current,
        };
    }
    workspace
}

/// Regression for K1 (#4299): `krate.reads` must not leak across Foxhound and
/// Collie via `package.runs`, `loaded_by_every_run`, or dev/import cycles
/// through `test-support/*`, while preserving transitive runtime dependencies.
#[rstest]
#[case::foxhound_only_rust_change(
    "crates/foxhound/goodfetch-frontier/src/lib.rs",
    &["goodfetch-frontier", "goodfetch-foxhound"],
    &["goodfetch-collie"],
)]
#[case::foxhound_only_typescript_sdk(
    "sdks/typescript/foxhound/tests/crawl.test.ts",
    &["goodfetch-foxhound"],
    &["goodfetch-collie", "goodfetch-test-support"],
)]
#[case::foxhound_only_python_sdk(
    "sdks/python/foxhound/tests/test_crawl.py",
    &["goodfetch-foxhound"],
    &["goodfetch-collie"],
)]
#[case::collie_only_python_sdk(
    "sdks/python/collie/src/goodfetch_collie/__init__.py",
    &["goodfetch-collie"],
    &["goodfetch-foxhound"],
)]
#[case::python_test_support_only(
    "test-support/python/src/goodfetch_test_support/tools.py",
    &[],
    &["goodfetch-collie", "goodfetch-foxhound"],
)]
#[case::shared_typescript_client_reaches_both_products(
    "sdks/typescript/collie-client/src/index.ts",
    &["goodfetch-collie", "goodfetch-foxhound"],
    &["goodfetch-test-support"],
)]
#[case::shared_python_client_reaches_both_products(
    "sdks/python/collie-client/src/goodfetch_collie_client/__init__.py",
    &["goodfetch-collie", "goodfetch-foxhound"],
    &[],
)]
fn crate_reads_keeps_foxhound_and_collie_isolated_across_runs_and_dev_cycles(
    #[case] changed_path: &str,
    #[case] expected_present: &[&str],
    #[case] expected_absent: &[&str],
) {
    let workspace = fixture_with_reads_and_test_support_cycles();
    let selection = select(
        &workspace,
        &[RepoPath::new(changed_path)],
        &ChangedParts::default(),
    );
    let crates_line = value(&selection, "crates");
    let crates: BTreeSet<&str> = crates_line.split_whitespace().collect();
    for name in expected_present {
        assert!(
            crates.contains(name),
            "expected `{name}` to be selected for `{changed_path}`:\n{selection}"
        );
    }
    for name in expected_absent {
        assert!(
            !crates.contains(name),
            "expected `{name}` NOT to be selected for `{changed_path}`:\n{selection}"
        );
    }
}

/// Guard-v2-verified zero-step narrowed entries (`R4`, #4347): editing only
/// `ci/just/dev.just` (with no test literal-reader hitting it) routes to
/// `gate=quick` (never `gate=full` or `gate=docs`), even when paired with a
/// document edit, while a non-zero-step narrowed domain file such as
/// `ci/just/formal.just` stays `gate=full`, and a test literal-reader naming
/// `ci/just/dev.just` widens to `gate=full`.
#[test]
fn zero_step_narrowed_dev_just_routes_to_quick_unless_read_by_a_test() {
    let dev_only = select_paths(&["ci/just/dev.just"]);
    assert_eq!(value(&dev_only, "gate"), "quick", "{dev_only}");
    assert_eq!(value(&dev_only, "jobs"), "[]", "{dev_only}");

    let dev_and_adr = select_paths(&["ci/just/dev.just", "docs/adr/0135.md"]);
    assert_eq!(value(&dev_and_adr, "gate"), "quick", "{dev_and_adr}");
    assert_eq!(
        value(&dev_and_adr, "jobs"),
        "[]",
        "unpublished ADR must not select Job::Docs:\n{dev_and_adr}"
    );

    let dev_and_published_doc = select_paths(&["ci/just/dev.just", "docs/collie/index.md"]);
    assert_eq!(
        value(&dev_and_published_doc, "gate"),
        "quick",
        "{dev_and_published_doc}"
    );
    assert_eq!(
        value(&dev_and_published_doc, "jobs"),
        "[\"docs\"]",
        "published docs page must select Job::Docs:\n{dev_and_published_doc}"
    );

    for unpublished in [
        "docs/testing/merging.md",
        "docs/adr/0135-local-gate.md",
        "docs/agents/issue-tracker.md",
    ] {
        let sel = select_paths(&[unpublished]);
        assert_eq!(
            value(&sel, "jobs"),
            "[]",
            "unpublished internal doc `{unpublished}` must not select Job::Docs:\n{sel}"
        );
    }

    let formal = select_paths(&["ci/just/formal.just"]);
    assert_eq!(value(&formal, "gate"), "full", "{formal}");

    let (widened, conformance_selected) = selection_with_readers(
        &[(
            "crates/goodfetch-conformance/src/lib.rs",
            "const DEV_RECIPES: &str = \"ci/just/dev.just\";\n",
        )],
        "ci/just/dev.just",
    );
    assert!(
        conformance_selected,
        "expected literal reader crate to be selected:\n{widened}"
    );
    assert_eq!(value(&widened, "gate"), "full", "{widened}");
}

/// `.just` domain recipe files strip `#` comments in `tests_read_elsewhere`
/// just like the root `justfile` (`R4`, #4347), so a `#`-commented test path
/// inside a `.just` file does not falsely widen selection while an uncommented
/// recipe line naming the test path does.
#[test]
fn dot_just_files_strip_hash_comments_in_reader_scan() {
    let (_comment_only, comment_hits) = selection_with_readers(
        &[(
            "ci/just/dev.just",
            "# crates/goodfetch-collie/tests/it/log.rs\ndev-helper:\n    echo ok\n",
        )],
        "crates/goodfetch-collie/tests/it/log.rs",
    );
    assert!(
        !comment_hits,
        "commented path in .just file must not widen selection"
    );

    let (_active_line, active_hits) = selection_with_readers(
        &[(
            "ci/just/dev.just",
            "dev-helper:\n    cat crates/goodfetch-collie/tests/it/log.rs\n",
        )],
        "crates/goodfetch-collie/tests/it/log.rs",
    );
    assert!(
        active_hits,
        "uncommented path in .just file must widen selection"
    );
}

/// K4 (`R4`, #4347): Scripts executed directly by live `xtask` tests
/// (`ci/t3-run.sh`, `ci/mutants.sh`) must select `gate=full` rather than
/// `gate=quick`, while `ci/just/dev.just` stays `gate=quick`.
#[test]
fn xtask_tested_ci_scripts_select_full_while_dev_just_stays_quick() {
    for script in ["ci/t3-run.sh", "ci/mutants.sh"] {
        let out = select_paths(&[script]);
        assert_eq!(
            value(&out, "gate"),
            "full",
            "editing {script} must select gate=full:\n{out}"
        );
    }
    let dev = select_paths(&["ci/just/dev.just"]);
    assert_eq!(value(&dev, "gate"), "quick", "{dev}");
}

/// `#4370`: editing `xtask/modules.toml` affects only `xtask` and must not
/// select `docs`, `miri`, `loom`, `visual`, `perf`, `tlc`, or `kennel`.
#[test]
fn xtask_modules_toml_does_not_select_unrelated_jobs() {
    let out = select_paths(&["xtask/modules.toml"]);
    assert_eq!(value(&out, "crates"), "xtask", "{out}");
    let jobs = value(&out, "jobs");
    for excluded in ["docs", "miri", "loom", "visual", "perf", "tlc", "kennel"] {
        assert!(
            !jobs.contains(&format!("\"{excluded}\"")),
            "xtask/modules.toml must not select {excluded}:\n{out}"
        );
    }
}
