//! The rules that turn a change's paths into the pull-request tier's
//! selection, and the selection's `key=value` lines, which the workflow writes
//! to its job outputs and `just` reads.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use super::workspace::{Crate, Ecosystem, Model, Package, Workspace, is_visual_test};
use super::{ChangedParts, RepoPath};
use crate::register;
use crate::test_tiers::CostTier;
use crate::{features, foxhound_side, kennel, perf, screenshots, tlc};

/// A job of the pull-request tier that the selection may skip, by its job ID
/// in `.github/workflows/pull-request.yml`. Jobs that are not written yet
/// (Sinks, docs, the Evaluation) are selected already, so the tickets adding
/// them only read the selection. `rnd/`'s lab CI is no job of this tier: its
/// own workflow runs when `rnd/` changes, and it is never required (ADR
/// 0032).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Job {
    /// The rest of the Pre-merge suite: the Rust tests of `crates`, and the
    /// touched TypeScript and Python packages, SDKs and adapters
    /// among them, on one runtime each.
    PreMerge,
    /// The sink suites against their emulators and containers.
    Sinks,
    /// `xtask perf` over `bench-targets` (ADR 0071).
    Perf,
    /// The visual projects in the pinned Playwright image (ADR 0073).
    Visual,
    /// The docs build, lychee offline, the docs Playwright pass and samples.
    Docs,
    /// The pull-request Evaluation (ADR 0065).
    Evaluation,
    /// TLC on `models`, with their small constants (ADR 0060).
    Tlc,
    /// Miri on opted-in `unsafe` modules (`ci/miri.toml`, ADR 0067).
    Miri,
    /// Loom concurrency model-checking (`ci/loom.toml`, ADR 0060).
    Loom,
    /// The Kennel's checks, `just kennel-check` (ADR 0141): its module
    /// check and its workspace's tests, run when a change reaches its
    /// workspace, a root crate it is built on, or the code of an executable
    /// its tests run.
    Kennel,
}

impl Job {
    const ALL: [Self; 10] = [
        Self::PreMerge,
        Self::Sinks,
        Self::Perf,
        Self::Visual,
        Self::Docs,
        Self::Evaluation,
        Self::Tlc,
        Self::Miri,
        Self::Loom,
        Self::Kennel,
    ];

    const fn id(self) -> &'static str {
        match self {
            Self::PreMerge => "pre-merge",
            Self::Sinks => "sinks",
            Self::Perf => "perf",
            Self::Visual => "visual",
            Self::Docs => "docs",
            Self::Evaluation => "evaluation",
            Self::Tlc => "tlc",
            Self::Miri => "miri",
            Self::Loom => "loom",
            Self::Kennel => "kennel",
        }
    }
}

/// Whose tests the selected jobs run (ADR 0094).
#[derive(Clone, Copy)]
enum Products {
    /// The change is confined to Foxhound's side.
    Foxhound,
    Both,
}

pub(crate) struct Selection {
    jobs: BTreeSet<Job>,
    /// The changed crates and their dependants, with the crates whose tests
    /// alone change, for runs that select crates by name (`cargo -p`).
    crates: BTreeSet<String>,
    vitest_packages: BTreeSet<RepoPath>,
    /// Vitest cost tiers selected for `T2` (`hermetic` always when any
    /// TypeScript package is selected, plus `browser`, `container`, and/or
    /// `registry` when path triggers or Rust executable build-closure changes
    /// reach them; spec `#4339` / N6).
    vitest_t2_tiers: BTreeSet<CostTier>,
    pytest_packages: BTreeSet<RepoPath>,
    /// The Sinks whose suites run: every Sink until the merge queue exists
    /// (ADR 0032), whenever the Pre-merge suite runs.
    sinks: BTreeSet<String>,
    /// The Sinks the change reaches, the ones that run once the merge queue
    /// exists: a change to the sink protocol or shared sink code reaches
    /// every Sink through the crates' dependencies.
    touched_sinks: BTreeSet<String>,
    /// `<crate>/<bench target>`.
    bench_targets: BTreeSet<String>,
    /// The TLA+ models TLC checks, by name.
    models: BTreeSet<String>,
    /// Whether the change is documents alone: at least one path, and every
    /// path a document (`is_document`).
    documents_only: bool,
    /// Whether the change reaches what only xtask's codegen tests check
    /// (`is_codegen_test_input`), which `just quick` and the quick gate then
    /// run beside the Quick suite (`just codegen-tests`).
    codegen_tests: bool,
    /// Workspace folders that host both a TypeScript (`package.json`) and a
    /// Python (`pyproject.toml`) package (`E5`, #4324): members in these
    /// folders are emitted with explicit `ts:` / `pytest:` runner prefixes so
    /// neither language drops or masks the other.
    dual_manifest_folders: BTreeSet<RepoPath>,
}

/// The folder of every sink process (ADR 0087).
const SINKS_FOLDER: &str = "crates/foxhound/sinks";

/// Folders and segments of prompt-affecting paths (ADR 0065): skills, the
/// protocol crate whose doc comments are the catalog's descriptions, prompts
/// and request snapshots. A ticket that adds prompts or request snapshots
/// keeps them in a folder named so.
const PROMPT_FOLDERS: [&str; 2] = ["skills", CATALOG_CRATE];

/// The crate whose types are the catalog, from which the docs' reference and
/// samples are generated too.
const CATALOG_CRATE: &str = "crates/goodfetch-protocol";
const PROMPT_SEGMENTS: [&str; 2] = ["prompts", "request-snapshots"];

/// Paths no test reads: the Quick suite, which always runs, checks them.
pub(super) fn needs_no_tests(path: &RepoPath) -> bool {
    let top_level_markdown = !path.as_str().contains('/')
        && Path::new(path.as_str())
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"));
    top_level_markdown
        || ["rnd", "docs", "website"]
            .iter()
            .any(|folder| path.is_in(folder))
}

/// The Markdown files no test reads from which `xtask codegen` builds a
/// file, which `just lint`'s `xtask codegen --check` checks and `just
/// lint-documents` does not: ADR 0037's matrix, whose rows are the Feature
/// inventory's `row:` Features (#2476).
const CODEGEN_INPUTS: [&str; 1] = [features::MATRIX];

/// Whether the path is a document: Markdown among the paths no test reads,
/// which only the checks of `just lint` that read documents check (`just
/// lint-documents`). Any other file, even one no test reads, is not, nor is
/// an input of `xtask codegen` (`CODEGEN_INPUTS`).
fn is_document(path: &RepoPath) -> bool {
    needs_no_tests(path)
        && !CODEGEN_INPUTS.contains(&path.as_str())
        && Path::new(path.as_str())
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

/// What the visual job reads besides its tests and the code they exercise:
/// the runner configs that define the `visual` projects, the pinned
/// Playwright image and the scripts that run it (ADR 0073).
const VISUAL_INPUTS: [&str; 4] = [
    "playwright.config.ts",
    "vitest.config.ts",
    "ci/visual",
    "ci/vm/visual.sh",
];

/// Whether the path is a visual test, a Reference screenshot or one of the
/// visual job's own inputs, which select the job whatever owns them, even
/// when the change deletes them.
fn is_visual_input(path: &RepoPath) -> bool {
    let name = path.as_str().rsplit('/').next().unwrap_or_default();
    is_visual_test(name)
        || screenshots::is_reference_screenshot(Path::new(path.as_str()))
        || VISUAL_INPUTS.iter().any(|input| path.is_in(input))
}

/// What only xtask's codegen tests (`xtask/tests/it/codegen.rs`) check, as
/// `tests/` tests the Quick suite never runs. `xtask codegen` writes their
/// fixture's committed outputs and SDK layers from xtask's own code and the
/// protocol crate's, and the fixture holds some of the protocol crate's files
/// as they are: the emitter and the xtask modules it renders through
/// (Feature schemas and inventory, the licence allowlist, the refusal
/// samples, the skew jobs, the Product version, the Products' folders), the
/// protocol files the fixture copies, those whose items the emitter writes into the fixture (the
/// Attached engine's name, the engine path variables, the format and refusal
/// types), and the tests' own file and fixture. A change to one can leave the
/// fixture's copy, its committed outputs or the SDK layer snapshots stale
/// without a red Quick suite, as commit f6abad1cf did (issue 2892).
const CODEGEN_TEST_INPUTS: [&str; 20] = [
    "xtask/src/codegen.rs",
    "xtask/src/codegen",
    "xtask/src/features.rs",
    "xtask/src/features",
    "xtask/src/license_allowlist.rs",
    "xtask/src/compat/jobs.rs",
    "xtask/src/compat/refusals.rs",
    "xtask/src/product_version.rs",
    "xtask/src/products.rs",
    "crates/goodfetch-protocol/src/catalog.rs",
    "crates/goodfetch-protocol/src/catalog",
    "crates/goodfetch-protocol/src/wire_name.rs",
    "crates/goodfetch-protocol/src/secret_reference.rs",
    "crates/goodfetch-protocol/src/cli.rs",
    "crates/goodfetch-protocol/src/settings/deployment.rs",
    "crates/goodfetch-protocol/src/formats.rs",
    "crates/goodfetch-protocol/src/refusals.rs",
    "xtask/tests/it/codegen.rs",
    "xtask/tests/it/fixtures/codegen",
    "xtask/tests/it/workspace.rs",
];

/// The file-name prefix of the codegen tests' insta snapshots.
const CODEGEN_TEST_SNAPSHOTS: &str = "xtask/tests/it/snapshots/it__codegen__";

/// Whether a change to the path can turn xtask's codegen tests red.
fn is_codegen_test_input(path: &RepoPath) -> bool {
    CODEGEN_TEST_INPUTS.iter().any(|input| path.is_in(input))
        || path.as_str().starts_with(CODEGEN_TEST_SNAPSHOTS)
}

/// What TLC's job reads besides the models: the pinned tools, the
/// trace-validation spec template and the command that fetches the tools
/// and runs TLC. A change to one selects every model.
const TLC_INPUTS: [&str; 4] = [
    tlc::TOOLS_FILE,
    tlc::TEMPLATE_FOLDER,
    "xtask/src/tlc.rs",
    "xtask/src/tlc",
];

/// Whether a change to the path reaches the model: a file of its folder, or
/// of a module it traces.
fn reaches_model(path: &RepoPath, model: &Model) -> bool {
    path.is_in(model.folder.as_str()) || model.traces.iter().any(|trace| path.is_in(trace.as_str()))
}

fn is_prompt_affecting(path: &RepoPath) -> bool {
    PROMPT_FOLDERS.iter().any(|folder| path.is_in(folder))
        || path
            .as_str()
            .split('/')
            .any(|segment| PROMPT_SEGMENTS.contains(&segment))
}

fn is_sink(krate: &Crate) -> bool {
    krate.executable && krate.folder.is_in(SINKS_FOLDER)
}

/// What owns a changed path: the member of any workspace whose folder holds
/// it most closely.
enum Owner<'a> {
    Crate(&'a Crate),
    Package(&'a Package),
}

/// Folders in `workspace` that host both a TypeScript and a Python package
/// (`E5`, #4324).
pub(super) fn dual_manifest_folders(workspace: &Workspace) -> BTreeSet<RepoPath> {
    let ts: BTreeSet<&RepoPath> = workspace
        .packages
        .iter()
        .filter(|pkg| pkg.ecosystem == Ecosystem::TypeScript)
        .map(|pkg| &pkg.folder)
        .collect();
    workspace
        .packages
        .iter()
        .filter(|pkg| pkg.ecosystem == Ecosystem::Python && ts.contains(&pkg.folder))
        .map(|pkg| pkg.folder.clone())
        .collect()
}

/// Formats a package member identifier, prefixing dual-manifest folders with
/// `ts:` or `pytest:` so `(runner, member)` identity survives through gate
/// planning into `just test` (`E5`, #4324).
pub(super) fn package_member_id(
    folder: &RepoPath,
    ecosystem: Ecosystem,
    dual: &BTreeSet<RepoPath>,
) -> String {
    if dual.contains(folder) {
        match ecosystem {
            Ecosystem::TypeScript => format!("ts:{}", folder.as_str()),
            Ecosystem::Python => format!("pytest:{}", folder.as_str()),
        }
    } else {
        folder.as_str().to_owned()
    }
}

/// Strips an optional runner prefix (`nextest:`, `ts:`, `vitest:`,
/// `playwright:`, `pytest:`) from a member identifier.
pub(crate) fn strip_runner_prefix(member: &str) -> &str {
    for prefix in ["nextest:", "ts:", "vitest:", "playwright:", "pytest:"] {
        if let Some(rest) = member.strip_prefix(prefix) {
            return rest;
        }
    }
    member
}

fn is_typescript_file(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    let ext = Path::new(file).extension();
    file == "package.json"
        || (file.starts_with("tsconfig") && ext.is_some_and(|e| e.eq_ignore_ascii_case("json")))
        || path.contains("/__snapshots__/")
        || ext.is_some_and(|e| {
            ["ts", "tsx", "mts", "cts", "js", "mjs", "cjs"]
                .iter()
                .any(|candidate| e.eq_ignore_ascii_case(candidate))
        })
}

fn is_python_file(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    let ext = Path::new(file).extension();
    file == "pyproject.toml"
        || file == "py.typed"
        || ext.is_some_and(|e| e.eq_ignore_ascii_case("py") || e.eq_ignore_ascii_case("pyi"))
}

/// All workspace members whose folder holds `path` most closely (`E5`, #4324).
/// In dual-manifest folders hosting both TypeScript and Python packages,
/// language-specific edits return only the matching ecosystem while shared
/// files return both.
fn owners<'a>(workspace: &'a Workspace, path: &RepoPath) -> Vec<Owner<'a>> {
    let crates = workspace
        .crates
        .iter()
        .map(|krate| (krate.folder.as_str(), Owner::Crate(krate)));
    let packages = workspace
        .packages
        .iter()
        .map(|package| (package.folder.as_str(), Owner::Package(package)));
    let matching: Vec<(&str, Owner<'a>)> = crates
        .chain(packages)
        .filter(|(folder, _)| path.is_in(folder))
        .collect();
    let Some(max_len) = matching.iter().map(|(folder, _)| folder.len()).max() else {
        return Vec::new();
    };
    let deepest: Vec<Owner<'a>> = matching
        .into_iter()
        .filter(|(folder, _)| folder.len() == max_len)
        .map(|(_, owner)| owner)
        .collect();
    if deepest.len() <= 1 {
        return deepest;
    }
    let has_ts = deepest
        .iter()
        .any(|o| matches!(o, Owner::Package(p) if p.ecosystem == Ecosystem::TypeScript));
    let has_py = deepest
        .iter()
        .any(|o| matches!(o, Owner::Package(p) if p.ecosystem == Ecosystem::Python));
    if has_ts && has_py {
        let raw = path.as_str();
        if is_python_file(raw) {
            return deepest
                .into_iter()
                .filter(|o| matches!(o, Owner::Package(p) if p.ecosystem == Ecosystem::Python))
                .collect();
        }
        if is_typescript_file(raw) {
            return deepest
                .into_iter()
                .filter(|o| matches!(o, Owner::Package(p) if p.ecosystem == Ecosystem::TypeScript))
                .collect();
        }
    }
    deepest
}

fn owner<'a>(workspace: &'a Workspace, path: &RepoPath) -> Option<Owner<'a>> {
    owners(workspace, path).into_iter().next()
}

/// The name of a crate's integration tests' folder, which Cargo builds into
/// its `test` targets alone.
pub(super) const TESTS_FOLDER: &str = "tests";

/// The integration tests' folder of the crate in `folder`.
pub(crate) fn tests_folder(folder: &str) -> String {
    format!("{folder}/{TESTS_FOLDER}")
}

/// Whether `path` lies in the `tests/` folder of `krate`, which owns it: a
/// file only the crate's tests read, by no library or executable build
/// (#2238). Whether anything else names it is the caller's to check
/// (`readers::tests_read_elsewhere`).
fn in_tests_folder(krate: &Crate, path: &RepoPath) -> bool {
    path.is_in(&tests_folder(krate.folder.as_str()))
}

/// The crate whose `tests/` folder holds `path`, the crate owning it.
pub(super) fn tests_owner<'a>(workspace: &'a Workspace, path: &RepoPath) -> Option<&'a Crate> {
    match owner(workspace, path) {
        Some(Owner::Crate(krate)) if in_tests_folder(krate, path) => Some(krate),
        _ => None,
    }
}

/// The name of the member that owns `path`, as the selection lists it: a
/// crate's name, a single-manifest package's folder, or `ts:<folder>` /
/// `pytest:<folder>` for a dual-manifest folder.
pub(crate) fn owner_name(workspace: &Workspace, path: &RepoPath) -> Option<String> {
    let dual = dual_manifest_folders(workspace);
    owner(workspace, path).map(|owner| match owner {
        Owner::Crate(krate) => krate.name.clone(),
        Owner::Package(package) => package_member_id(&package.folder, package.ecosystem, &dual),
    })
}

/// `roots` and every member that depends on one of them, directly or not.
fn with_dependants<'a, T>(
    members: &[&'a T],
    roots: &BTreeSet<String>,
    name: impl Fn(&T) -> &str,
    dependencies: impl Fn(&T) -> &BTreeSet<String>,
) -> Vec<&'a T> {
    let mut reached = roots.clone();
    loop {
        let before = reached.len();
        for member in members {
            if dependencies(member)
                .iter()
                .any(|dependency| reached.contains(dependency))
            {
                reached.insert(name(member).to_owned());
            }
        }
        if reached.len() == before {
            break;
        }
    }
    members
        .iter()
        .copied()
        .filter(|member| reached.contains(name(member)))
        .collect()
}

fn products(paths: &[RepoPath]) -> Products {
    if foxhound_side::confines(paths.iter().map(RepoPath::as_str)) {
        Products::Foxhound
    } else {
        Products::Both
    }
}

/// What the paths change directly, before dependants are added.
struct Changed<'a> {
    jobs: BTreeSet<Job>,
    crates: BTreeSet<String>,
    /// The crates whose tests alone change: a path of their `tests/`
    /// folder, which no build reads, or an executable their tests run
    /// (`runs`), so it reaches no dependant, no executable and no bench
    /// target.
    tested: BTreeSet<String>,
    /// All affected packages for runner selection, including those reached
    /// via `package.runs`.
    packages: Vec<&'a Package>,
    /// Packages directly changed by the diff (or `change_everything`),
    /// excluding `package.runs` feedback so `[package.metadata.goodfetch] reads`
    /// never bounces Rust executable changes back into unrelated crates (#4299).
    file_changed_packages: Vec<&'a Package>,
    /// Whether an unowned workspace-wide input forced everything to change.
    everything: bool,
    /// Whether any changed Rust crate entered the executable build closure
    /// (`built_from` + `package.runs`) of a TypeScript package.
    ts_executable_closure: bool,
}

/// A path no member owns, such as a lockfile, a tool's settings or a
/// workflow, may change any test: every one of the Products' runs.
fn change_everything<'a>(workspace: &'a Workspace, products: Products, changed: &mut Changed<'a>) {
    let in_scope = |folder: &RepoPath| match products {
        Products::Foxhound => foxhound_side::contains(&format!("{}/", folder.as_str())),
        Products::Both => true,
    };
    changed.jobs.insert(Job::Docs);
    changed.crates.extend(
        workspace
            .crates
            .iter()
            .filter(|krate| in_scope(&krate.folder))
            .map(|krate| krate.name.clone()),
    );
    changed.packages = workspace
        .packages
        .iter()
        .filter(|package| in_scope(&package.folder))
        .collect();
    changed.file_changed_packages = changed.packages.clone();
}

fn is_package_readme(path: &RepoPath) -> bool {
    path.as_str().ends_with("/README.md")
        && ["sdks", "adapters", "integrations", "crates"]
            .iter()
            .any(|folder| path.is_in(folder))
}

fn changed<'a>(workspace: &'a Workspace, paths: &[RepoPath], products: Products) -> Changed<'a> {
    let mut changed = Changed {
        jobs: BTreeSet::new(),
        crates: BTreeSet::new(),
        tested: BTreeSet::new(),
        packages: Vec::new(),
        file_changed_packages: Vec::new(),
        everything: false,
        ts_executable_closure: false,
    };
    let mut everything = false;
    for path in paths {
        if path.is_in("docs")
            || path.is_in("website")
            || path.is_in(CATALOG_CRATE)
            || is_package_readme(path)
        {
            changed.jobs.insert(Job::Docs);
        }
        if is_prompt_affecting(path) {
            changed.jobs.insert(Job::Evaluation);
        }
        // The Kennel's workspace is no member of the root one: its own job
        // checks it, and its changes select nothing else (ADR 0141).
        if path.is_in(kennel::FOLDER) {
            changed.jobs.insert(Job::Kennel);
        }
        let path_owners = owners(workspace, path);
        if path_owners.is_empty() {
            // The models are checked by TLC alone, the Kennel by its job,
            // and `ci/miri.toml` / `ci/loom.toml` by Miri / loom alone.
            if !(needs_no_tests(path)
                || path.is_in(tlc::MODELS_FOLDER)
                || path.is_in(kennel::FOLDER)
                || path.as_str() == "ci/miri.toml"
                || path.as_str() == "ci/loom.toml")
            {
                everything = true;
            }
        } else {
            for owned in path_owners {
                match owned {
                    Owner::Crate(krate) if in_tests_folder(krate, path) => {
                        changed.tested.insert(krate.name.clone());
                    }
                    Owner::Crate(krate) => {
                        changed.crates.insert(krate.name.clone());
                    }
                    Owner::Package(package) => {
                        changed.packages.push(package);
                        changed.file_changed_packages.push(package);
                    }
                }
            }
        }
    }
    if everything {
        changed.everything = true;
        change_everything(workspace, products, &mut changed);
    }
    // A crate's executable changes with it and with what its build depends
    // on, not with its dev-dependencies; a crate or package whose tests run
    // a changed executable through the test tool manifest is reached by it.
    // Such a crate's tests alone are reached: no build reads the executable,
    // so its bench targets and its dependants stay out unless they name it
    // in `runs` themselves (the owner's « Oui » of 2026-11-04, issue 2090's
    // F9).
    let members: Vec<&Crate> = workspace.crates.iter().collect();
    let built = names(&with_dependants(
        &members,
        &changed.crates,
        |krate| &krate.name,
        |krate| &krate.built_from,
    ));
    let runs_a_built_executable =
        |runs: &BTreeSet<String>| runs.iter().any(|run| built.contains(run));
    // The Kennel builds the root's crates it depends on as libraries, and
    // its tests run executables of the root's.
    if workspace
        .kennel
        .dependencies
        .iter()
        .any(|dependency| built.contains(dependency))
        || runs_a_built_executable(&workspace.kennel.runs)
    {
        changed.jobs.insert(Job::Kennel);
    }
    changed.tested.extend(
        workspace
            .crates
            .iter()
            .filter(|krate| runs_a_built_executable(&krate.runs))
            .map(|krate| krate.name.clone()),
    );
    let executable_packages: Vec<&Package> = workspace
        .packages
        .iter()
        .filter(|package| runs_a_built_executable(&package.runs))
        .collect();
    changed.ts_executable_closure = executable_packages
        .iter()
        .any(|package| package.ecosystem == Ecosystem::TypeScript);
    changed.packages.extend(executable_packages);
    changed
}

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

fn select_vitest_t2_tiers(
    vitest_packages: &BTreeSet<RepoPath>,
    paths: &[RepoPath],
    everything: bool,
    ts_executable_closure: bool,
) -> BTreeSet<CostTier> {
    if vitest_packages.is_empty() {
        return BTreeSet::new();
    }
    let mut tiers = BTreeSet::from([CostTier::Hermetic]);
    if everything || ts_executable_closure {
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

/// The folders of the changed packages of one ecosystem and of their
/// dependants; every package of the ecosystem when they reach one that every
/// run of its runner loads.
fn package_folders(
    workspace: &Workspace,
    changed: &[&Package],
    ecosystem: Ecosystem,
) -> BTreeSet<RepoPath> {
    let reached = dependant_folders(workspace, changed, ecosystem);
    let loaded_by_every_run = workspace.packages.iter().any(|package| {
        package.ecosystem == ecosystem
            && package.loaded_by_every_run
            && reached.contains(&package.folder)
    });
    if loaded_by_every_run {
        workspace
            .packages
            .iter()
            .filter(|package| package.ecosystem == ecosystem)
            .map(|package| package.folder.clone())
            .collect()
    } else {
        reached
    }
}

/// The folders of the changed packages of one ecosystem and of the packages
/// that depend on them via the `dependencies` edge selector.
fn dependant_folders_by(
    workspace: &Workspace,
    changed: &[&Package],
    ecosystem: Ecosystem,
    dependencies: impl Fn(&Package) -> &BTreeSet<String>,
) -> BTreeSet<RepoPath> {
    let members: Vec<&Package> = workspace
        .packages
        .iter()
        .filter(|package| package.ecosystem == ecosystem)
        .collect();
    let roots = changed
        .iter()
        .filter(|package| package.ecosystem == ecosystem)
        .map(|package| package.name.clone())
        .collect();
    with_dependants(&members, &roots, |package| &package.name, dependencies)
        .into_iter()
        .map(|package| package.folder.clone())
        .collect()
}

/// The folders of the changed packages of one ecosystem and of the packages
/// that depend on them (including dev-dependencies and scanned imports).
fn dependant_folders(
    workspace: &Workspace,
    changed: &[&Package],
    ecosystem: Ecosystem,
) -> BTreeSet<RepoPath> {
    dependant_folders_by(workspace, changed, ecosystem, |package| {
        &package.dependencies
    })
}

/// The folders of the changed packages of one ecosystem and of the packages
/// that depend on them at run time (excluding dev-dependencies, dependency
/// groups, scanned imports, and `loaded_by_every_run` fan-out).
fn runtime_dependant_folders(
    workspace: &Workspace,
    changed: &[&Package],
    ecosystem: Ecosystem,
) -> BTreeSet<RepoPath> {
    dependant_folders_by(workspace, changed, ecosystem, |package| {
        &package.runtime_dependencies
    })
}

fn names<'a>(crates: impl IntoIterator<Item = &'a &'a Crate>) -> BTreeSet<String> {
    crates.into_iter().map(|krate| krate.name.clone()).collect()
}

/// Resolves affected pnpm and uv package folders and records every Rust crate
/// whose tests read one of them (`[package.metadata.goodfetch] reads`; #4299).
fn select_packages(
    workspace: &Workspace,
    changed: &mut Changed<'_>,
) -> (BTreeSet<RepoPath>, BTreeSet<RepoPath>) {
    let vitest = package_folders(workspace, &changed.packages, Ecosystem::TypeScript);
    let pytest = package_folders(workspace, &changed.packages, Ecosystem::Python);
    let read_ts = runtime_dependant_folders(
        workspace,
        &changed.file_changed_packages,
        Ecosystem::TypeScript,
    );
    let read_py =
        runtime_dependant_folders(workspace, &changed.file_changed_packages, Ecosystem::Python);
    changed.tested.extend(
        workspace
            .crates
            .iter()
            .filter(|krate| {
                krate
                    .reads
                    .iter()
                    .any(|folder| read_ts.contains(folder) || read_py.contains(folder))
            })
            .map(|krate| krate.name.clone()),
    );
    (vitest, pytest)
}

pub(crate) fn select(workspace: &Workspace, paths: &[RepoPath], parts: &ChangedParts) -> Selection {
    let products = products(paths);
    let mut changed = changed(workspace, paths, products);
    let (vitest_packages, pytest_packages) = select_packages(workspace, &mut changed);
    let Changed {
        mut jobs,
        crates: changed_crates,
        tested,
        everything,
        ts_executable_closure,
        ..
    } = changed;

    let members: Vec<&Crate> = workspace.crates.iter().collect();
    let built = with_dependants(
        &members,
        &changed_crates,
        |krate| &krate.name,
        |krate| &krate.dependencies,
    );
    // The crates whose tests alone change join those whose build does, for
    // their tests only: their bench targets stay out.
    let reached: Vec<&Crate> = members
        .iter()
        .copied()
        .filter(|krate| {
            tested.contains(&krate.name) || built.iter().any(|other| other.name == krate.name)
        })
        .collect();
    let vitest_t2_tiers =
        select_vitest_t2_tiers(&vitest_packages, paths, everything, ts_executable_closure);
    // A visual test exercises its own package and the packages it depends on.
    let reaches_a_visual_test = workspace.visual_tests.iter().any(|test| {
        owners(workspace, test).into_iter().any(|owned| {
            matches!(owned, Owner::Package(package) if vitest_packages.contains(&package.folder))
        })
    });
    if reaches_a_visual_test || paths.iter().any(is_visual_input) {
        jobs.insert(Job::Visual);
    }

    let pre_merge =
        !reached.is_empty() || !vitest_packages.is_empty() || !pytest_packages.is_empty();
    let sinks = if pre_merge {
        jobs.insert(Job::PreMerge);
        names(members.iter().filter(|krate| is_sink(krate)))
    } else {
        BTreeSet::new()
    };
    if !sinks.is_empty() {
        jobs.insert(Job::Sinks);
    }
    let bench_targets = select_bench_targets(&members, &built, paths);
    // `xtask counts`, in the perf job, holds the counted rows to the
    // register's limits, so a changed register is counted at once; a
    // change to another part of TESTING.md is not one to the register.
    let register_moved = paths.iter().any(|path| {
        path.as_str() == register::MANIFEST
            || (path.as_str() == register::TESTING_FILE && parts.reaches(path, register::SECTION))
    });
    if !bench_targets.is_empty() || register_moved {
        jobs.insert(Job::Perf);
    }
    let every_model = paths
        .iter()
        .any(|path| TLC_INPUTS.iter().any(|input| path.is_in(input)));
    let models: BTreeSet<String> = workspace
        .models
        .iter()
        .filter(|model| every_model || paths.iter().any(|path| reaches_model(path, model)))
        .map(|model| model.name.clone())
        .collect();
    if !models.is_empty() {
        jobs.insert(Job::Tlc);
    }
    select_formal_jobs(workspace, paths, &reached, &mut jobs);

    let dual_manifest_folders = dual_manifest_folders(workspace);
    Selection {
        jobs,
        crates: names(&reached),
        vitest_packages,
        vitest_t2_tiers,
        pytest_packages,
        sinks,
        touched_sinks: names(reached.iter().filter(|krate| is_sink(krate))),
        bench_targets,
        models,
        documents_only: !paths.is_empty() && paths.iter().all(is_document),
        codegen_tests: paths.iter().any(is_codegen_test_input),
        dual_manifest_folders,
    }
}

fn select_bench_targets(
    members: &[&Crate],
    built: &[&Crate],
    paths: &[RepoPath],
) -> BTreeSet<String> {
    // A changed ceiling is checked at once, on the crates it reads.
    let ceilinged: BTreeSet<&str> = if paths.iter().any(|path| path.as_str() == perf::BUDGET_FILE) {
        perf::ceilinged_crates()
    } else {
        BTreeSet::new()
    };
    // A newly pinned reference build is compared at once, on every benchmark.
    let reference_moved = paths
        .iter()
        .any(|path| path.as_str() == perf::REFERENCE_FILE);
    built
        .iter()
        .copied()
        .chain(
            members
                .iter()
                .copied()
                .filter(|krate| reference_moved || ceilinged.contains(krate.name.as_str())),
        )
        .flat_map(|krate| {
            krate
                .benches
                .iter()
                .map(|bench| format!("{}/{bench}", krate.name))
        })
        .collect()
}

fn select_formal_jobs(
    workspace: &Workspace,
    paths: &[RepoPath],
    reached: &[&Crate],
    jobs: &mut BTreeSet<Job>,
) {
    let miri_touched = paths
        .iter()
        .any(|path| path.as_str() == "ci/miri.toml" || path.is_in("xtask/src/miri"))
        || reached
            .iter()
            .any(|krate| workspace.miri_crates.contains(&krate.name));
    if miri_touched {
        jobs.insert(Job::Miri);
    }
    let loom_touched = paths
        .iter()
        .any(|path| path.as_str() == "ci/loom.toml" || path.is_in("xtask/src/loom"))
        || reached
            .iter()
            .any(|krate| workspace.loom_crates.contains(&krate.name));
    if loom_touched {
        jobs.insert(Job::Loom);
    }
}

fn joined<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    items.into_iter().collect::<Vec<_>>().join(" ")
}

/// The ID of every job the selection may skip; any other job always runs.
pub(crate) fn selectable_job_ids() -> impl Iterator<Item = &'static str> {
    Job::ALL.into_iter().map(Job::id)
}

impl Selection {
    /// Each selected job's ID, as the workflow's `if:` reads them.
    pub(crate) fn job_ids(&self) -> impl Iterator<Item = &'static str> {
        self.jobs.iter().map(|job| job.id())
    }

    /// Whether the selection runs `job`.
    pub(crate) fn selects(&self, job: Job) -> bool {
        self.jobs.contains(&job)
    }

    /// Every member whose tests the selection runs, as `just test` takes
    /// them: crates by name, single-manifest packages by folder, and
    /// dual-manifest packages with explicit `ts:` / `pytest:` runner prefixes
    /// (`E5`, #4324).
    pub(crate) fn members(&self) -> BTreeSet<String> {
        self.crates
            .iter()
            .cloned()
            .chain(self.vitest_packages.iter().map(|folder| {
                package_member_id(folder, Ecosystem::TypeScript, &self.dual_manifest_folders)
            }))
            .chain(self.pytest_packages.iter().map(|folder| {
                package_member_id(folder, Ecosystem::Python, &self.dual_manifest_folders)
            }))
            .collect()
    }

    /// Whether the selection reaches any crate.
    pub(crate) fn reaches_a_crate(&self) -> bool {
        !self.crates.is_empty()
    }

    /// What the local gate runs (ADR 0135): `quick` when the change selects
    /// no job but the docs', so no test, benchmark, model, container or
    /// Evaluation reads it, and `docs` when, of those, it is documents alone;
    /// else `full`.
    fn gate(&self) -> &'static str {
        if self.is_read_by_a_test() {
            "full"
        } else if self.documents_only {
            "docs"
        } else {
            "quick"
        }
    }

    /// Whether a test reads the change, in the gate's short for it: the change
    /// selects a job other than the docs', so a test, benchmark, model,
    /// container or Evaluation reads it. `xtask affected` prints `gate=full`
    /// for such a change; which gate it then takes is `just merge`'s to say.
    pub(crate) fn is_read_by_a_test(&self) -> bool {
        !self.jobs.iter().all(|job| *job == Job::Docs)
    }
    /// Native Vitest `--tags-filter` expression for `T2` execution (`None` when
    /// no TypeScript package is selected or every heavy tier is triggered).
    pub(crate) fn vitest_t2_tags_filter(&self) -> Option<String> {
        let tiers: Vec<CostTier> = self.vitest_t2_tiers.iter().copied().collect();
        CostTier::vitest_tags_filter(&tiers)
    }
}

impl fmt::Display for Selection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let jobs: Vec<String> = self.job_ids().map(|id| format!("\"{id}\"")).collect();
        writeln!(formatter, "jobs=[{}]", jobs.join(","))?;
        writeln!(
            formatter,
            "crates={}",
            joined(self.crates.iter().map(String::as_str))
        )?;
        writeln!(
            formatter,
            "vitest-packages={}",
            joined(self.vitest_packages.iter().map(RepoPath::as_str))
        )?;
        writeln!(
            formatter,
            "vitest-t2-tiers={}",
            joined(self.vitest_t2_tiers.iter().map(|tier| tier.name()))
        )?;
        writeln!(
            formatter,
            "vitest-t2-tags-filter={}",
            self.vitest_t2_tags_filter().unwrap_or_default()
        )?;
        writeln!(
            formatter,
            "pytest-packages={}",
            joined(self.pytest_packages.iter().map(RepoPath::as_str))
        )?;
        writeln!(
            formatter,
            "sinks={}",
            joined(self.sinks.iter().map(String::as_str))
        )?;
        writeln!(
            formatter,
            "sinks-touched={}",
            joined(self.touched_sinks.iter().map(String::as_str))
        )?;
        writeln!(
            formatter,
            "bench-targets={}",
            joined(self.bench_targets.iter().map(String::as_str))
        )?;
        writeln!(
            formatter,
            "models={}",
            joined(self.models.iter().map(String::as_str))
        )?;
        writeln!(formatter, "codegen-tests={}", self.codegen_tests)?;
        writeln!(formatter, "gate={}", self.gate())
    }
}
