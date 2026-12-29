//! The rules that turn a change's paths into the pull-request tier's
//! selection, and the selection's `key=value` lines, which the workflow writes
//! to its job outputs and `just` reads.
//!
//! Size: one cohesive concern — the pull-request selection rules, T2 path
//! predicates, and `key=value` output formatter that `xtask affected` emits.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use super::path_rules::{
    CATALOG_CRATE, TLC_INPUTS, is_codegen_test_input, is_prompt_affecting, is_published_docs_path,
    is_python_file, is_typescript_file, is_visual_input, reaches_model,
};
use super::vitest_tiers::select_vitest_t2_tiers;
use super::workspace::{Crate, Ecosystem, Package, Workspace};
use super::{ChangedParts, RepoPath};
use crate::register;
use crate::test_tiers::CostTier;
use crate::{features, foxhound_side, gate_narrowed, kennel, perf, tlc};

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

    pub(crate) const fn id(self) -> &'static str {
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

#[expect(
    clippy::struct_excessive_bools,
    reason = "Selection stores independent orthogonal T2/gate path-gating predicates"
)]
pub(crate) struct Selection {
    jobs: BTreeSet<Job>,
    /// The changed crates and their dependants, with the crates whose tests
    /// alone change, for runs that select crates by name (`cargo -p`).
    crates: BTreeSet<String>,
    vitest_packages: BTreeSet<RepoPath>,
    /// Vitest cost tiers selected for `T2` (`hermetic` always when any
    /// TypeScript package is selected, plus `browser`, `container`, and/or
    /// `registry` only when matching path triggers or workspace-wide inputs
    /// reach them; spec `#4339` / N6, S2a).
    vitest_t2_tiers: BTreeSet<CostTier>,
    /// Whether `t2-suite` runs Playwright (`B8`): gated on `Job::Docs`,
    /// `website/`/`docs/`, Playwright config/harness, or `*.spec.ts` edits.
    t2_playwright: bool,
    /// Whether `t2-suite` runs Pytest `test_*_attached.py` Chromium tests
    /// (`B3`): gated on Python SDK, `goodfetch-page`, `goodfetch-cdp`, or
    /// `goodfetch-protocol` edits (always full in `T3`).
    pytest_t2_attached: bool,
    /// Whether `t2-suite` runs `conformance/mcp` TS/Python suites (`B7`):
    /// gated on MCP, SDK, or `goodfetch-protocol` edits (always full in `T3`).
    mcp_conformance_t2: bool,
    /// Whether `Form::T2` runs `docker-sinks` (`C4` / `P1-11`): reuses
    /// `touched_sinks` and triggers only when `crates/foxhound/sinks/` or
    /// `crates/foxhound/goodfetch-sink/` is touched (`+0s` on other PRs).
    t2_docker_sinks: bool,
    /// Whether `Form::T2` runs the tight 4-test `[profile.browser]` Rust
    /// browser canary (`C4` / `P1-11`): triggered only by
    /// `crates/goodfetch-page/`, `crates/goodfetch-cdp/`, or
    /// `crates/goodfetch-engine/src/hooks*` (explicitly NOT
    /// `goodfetch-protocol`).
    rust_browser_canary: bool,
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

/// The shared sink library crate folder (`C4` / `P1-11`).
const GOODFETCH_SINK_FOLDER: &str = "crates/foxhound/goodfetch-sink";

/// Path triggers that activate `t2-suite` Playwright execution (`B8`).
fn is_playwright_t2_trigger(path: &RepoPath) -> bool {
    let raw = path.as_str();
    path.is_in("website")
        || path.is_in("docs")
        || raw == "playwright.config.ts"
        || path.is_in("test-support/typescript")
        || path.is_in("ci/visual")
        || raw.ends_with(".spec.ts")
}

/// Path triggers that activate Pytest `test_*_attached.py` Chromium tests in
/// `T2` (`B3`; always full in `T3`).
fn is_pytest_attached_trigger(path: &RepoPath) -> bool {
    path.is_in("sdks/python")
        || path.is_in("test-support/python")
        || path.is_in("crates/goodfetch-page")
        || path.is_in("crates/goodfetch-cdp")
        || path.is_in("crates/goodfetch-protocol")
}

/// Path triggers that activate `conformance/mcp` TS/Python tests in `T2`
/// (`B7`; always full in `T3`).
fn is_mcp_conformance_trigger(path: &RepoPath) -> bool {
    let raw = path.as_str();
    path.is_in("conformance/mcp")
        || path.is_in("crates/goodfetch-mcp")
        || path.is_in("crates/goodfetch-rpc-client")
        || path.is_in("crates/goodfetch-endpoint-guard")
        || path.is_in("sdks/typescript")
        || path.is_in("sdks/python")
        || path.is_in("crates/goodfetch-protocol")
        || raw.contains("/mcp")
}

/// Tight path triggers for the `T2` Rust browser canary (`C4` / `P1-11`):
/// `crates/goodfetch-page/`, `crates/goodfetch-cdp/`,
/// `crates/goodfetch-engine/src/plugin_kinds/hook.rs`, or
/// `crates/goodfetch-collie/tests/it/hooks.rs` (explicitly excluding
/// `goodfetch-protocol`).
fn is_rust_browser_canary_trigger(path: &RepoPath) -> bool {
    let raw = path.as_str();
    path.is_in("crates/goodfetch-page")
        || path.is_in("crates/goodfetch-cdp")
        || raw == "crates/goodfetch-engine/src/plugin_kinds/hook.rs"
        || raw == "crates/goodfetch-collie/tests/it/hooks.rs"
}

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

fn is_sink(krate: &Crate) -> bool {
    krate.executable && krate.folder.is_in(SINKS_FOLDER)
}

/// What owns a changed path: the member of any workspace whose folder holds
/// it most closely.
pub(super) enum Owner<'a> {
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

/// All workspace members whose folder holds `path` most closely (`E5`, #4324).
/// In dual-manifest folders hosting both TypeScript and Python packages,
/// language-specific edits return only the matching ecosystem while shared
/// files return both.
pub(super) fn owners<'a>(workspace: &'a Workspace, path: &RepoPath) -> Vec<Owner<'a>> {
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
pub(super) fn with_dependants<'a, T>(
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
    /// `crates` and every crate whose build (normal or build dependencies, not
    /// dev-dependencies) transitively depends on one of them.
    built: BTreeSet<String>,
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
        built: BTreeSet::new(),
        tested: BTreeSet::new(),
        packages: Vec::new(),
        file_changed_packages: Vec::new(),
        everything: false,
    };
    let mut everything = false;
    for path in paths {
        if is_published_docs_path(path.as_str())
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
            // `ci/miri.toml` / `ci/loom.toml` by Miri / loom alone, and
            // Guard-v2-verified zero-step narrowed entries (such as
            // `ci/just/dev.just`, `R4` #4347) reach zero gate steps and no
            // workspace member, routing to `gate=quick` unless a test has a
            // literal-reader hit on them.
            if !(needs_no_tests(path)
                || path.is_in(tlc::MODELS_FOLDER)
                || path.is_in(kennel::FOLDER)
                || path.as_str() == "ci/miri.toml"
                || path.as_str() == "ci/loom.toml"
                || gate_narrowed::is_zero_step(path.as_str()))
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
    changed.packages.extend(executable_packages);
    changed.built = built;
    changed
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
        built,
        tested,
        everything,
        ..
    } = changed;

    let members: Vec<&Crate> = workspace.crates.iter().collect();
    // Cargo dev-dependencies are non-transitive: a crate's tests and benches
    // compile its own dev-dependencies (and their transitive normal/build
    // dependencies), never a dependency's dev-dependencies. `built` already
    // holds the transitive normal/build (`built_from`) closure of
    // `changed.crates`, so add 1-hop dev-dependants without walking *their*
    // downstream dependants.
    let compiled: Vec<&Crate> = members
        .iter()
        .copied()
        .filter(|krate| {
            built.contains(&krate.name)
                || krate
                    .dependencies
                    .iter()
                    .any(|dependency| built.contains(dependency))
        })
        .collect();
    let compiled_names = names(&compiled);
    // The crates whose tests alone change join those whose build or
    // dev-dependencies do, for their tests only: their bench targets stay out.
    let reached: Vec<&Crate> = members
        .iter()
        .copied()
        .filter(|krate| tested.contains(&krate.name) || compiled_names.contains(&krate.name))
        .collect();
    let vitest_t2_tiers = select_vitest_t2_tiers(&vitest_packages, paths, everything);
    let t2_playwright =
        jobs.contains(&Job::Docs) || everything || paths.iter().any(is_playwright_t2_trigger);
    let pytest_t2_attached = everything || paths.iter().any(is_pytest_attached_trigger);
    let mcp_conformance_t2 = everything || paths.iter().any(is_mcp_conformance_trigger);
    let rust_browser_canary = paths.iter().any(is_rust_browser_canary_trigger);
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
    let bench_targets = select_bench_targets(&members, &compiled, paths);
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

    let touched_sinks = names(reached.iter().filter(|krate| is_sink(krate)));
    // T2-4: Exclude synthetic `/.evidence` markers injected by `readers::literals()`
    // so non-sink changes merely read by a sink crate do not falsely trigger C4
    // `t2_docker_sinks`, while real edits under `crates/foxhound/sinks/` or
    // `crates/foxhound/goodfetch-sink/` still trigger it.
    let t2_docker_sinks = paths.iter().any(|path| {
        !path.as_str().ends_with("/.evidence")
            && (path.is_in(SINKS_FOLDER) || path.is_in(GOODFETCH_SINK_FOLDER))
    });
    let dual_manifest_folders = dual_manifest_folders(workspace);
    Selection {
        jobs,
        crates: names(&reached),
        vitest_packages,
        vitest_t2_tiers,
        t2_playwright,
        pytest_t2_attached,
        mcp_conformance_t2,
        t2_docker_sinks,
        rust_browser_canary,
        pytest_packages,
        sinks,
        touched_sinks,
        bench_targets,
        models,
        documents_only: !paths.is_empty() && paths.iter().all(is_document),
        codegen_tests: paths.iter().any(is_codegen_test_input),
        dual_manifest_folders,
    }
}

fn select_bench_targets(
    members: &[&Crate],
    compiled: &[&Crate],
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
    compiled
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

    /// Whether `t2-suite` runs Playwright (`B8`).
    pub(crate) const fn runs_playwright_in_t2(&self) -> bool {
        self.t2_playwright
    }

    /// Whether `t2-suite` runs Pytest `test_*_attached.py` Chromium tests (`B3`).
    pub(crate) const fn runs_pytest_attached_in_t2(&self) -> bool {
        self.pytest_t2_attached
    }

    /// Whether `t2-suite` runs `conformance/mcp` TS/Python suites (`B7`).
    pub(crate) const fn runs_mcp_conformance_in_t2(&self) -> bool {
        self.mcp_conformance_t2
    }

    /// Whether `Form::T2` runs `docker-sinks` (`C4` / `P1-11`).
    pub(crate) const fn runs_docker_sinks_in_t2(&self) -> bool {
        self.t2_docker_sinks
    }

    /// Whether `Form::T2` runs the tight `[profile.browser]` Rust browser
    /// canary (`C4` / `P1-11`).
    pub(crate) const fn runs_rust_browser_canary_in_t2(&self) -> bool {
        self.rust_browser_canary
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

#[cfg(test)]
mod t2_docker_sinks_tests {
    use std::collections::BTreeSet;

    use super::select;
    use crate::affected::RepoPath;
    use crate::affected::parts::ChangedParts;
    use crate::affected::workspace::{Crate, Kennel, Workspace};

    fn sink_workspace() -> Workspace {
        let mut ws = Workspace {
            crates: Vec::new(),
            packages: Vec::new(),
            visual_tests: Vec::new(),
            models: Vec::new(),
            miri_crates: BTreeSet::new(),
            loom_crates: BTreeSet::new(),
            kennel: Kennel::default(),
        };
        for (name, folder, executable) in [
            ("goodfetch-sink", "crates/foxhound/goodfetch-sink", false),
            (
                "goodfetch-sink-kafka",
                "crates/foxhound/sinks/goodfetch-sink-kafka",
                true,
            ),
        ] {
            ws.crates.push(Crate {
                name: name.to_owned(),
                folder: RepoPath::new(folder),
                executable,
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
        ws
    }

    #[test]
    fn synthetic_evidence_markers_do_not_trigger_t2_docker_sinks() {
        let ws = sink_workspace();
        let evidence_only = vec![
            RepoPath::new("crates/foxhound/goodfetch-sink/.evidence"),
            RepoPath::new("crates/foxhound/sinks/goodfetch-sink-kafka/.evidence"),
        ];
        let selection = select(&ws, &evidence_only, &ChangedParts::default());
        assert!(
            !selection.runs_docker_sinks_in_t2(),
            "synthetic /.evidence markers must not trigger t2_docker_sinks:\n{selection}"
        );

        let real_edit = vec![
            RepoPath::new("crates/foxhound/goodfetch-sink/.evidence"),
            RepoPath::new("crates/foxhound/goodfetch-sink/src/lib.rs"),
        ];
        let real_selection = select(&ws, &real_edit, &ChangedParts::default());
        assert!(
            real_selection.runs_docker_sinks_in_t2(),
            "real edits under crates/foxhound/goodfetch-sink/ must still trigger t2_docker_sinks:\n{real_selection}"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{Job, Selection, select};
    use crate::affected::RepoPath;
    use crate::affected::parts::ChangedParts;
    use crate::affected::workspace::{Crate, Ecosystem, Kennel, Package, Workspace};

    fn names(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn crate_with(
        name: &str,
        folder: &str,
        normal_or_build: &[&str],
        dev_only: &[&str],
        benches: &[&str],
    ) -> Crate {
        let mut dependencies = names(normal_or_build);
        dependencies.extend(names(dev_only));
        Crate {
            name: name.to_owned(),
            folder: RepoPath::new(folder),
            dependencies,
            built_from: names(normal_or_build),
            build_dependencies: BTreeSet::new(),
            benches: names(benches),
            examples: BTreeSet::new(),
            executable: false,
            proc_macro: false,
            build_scripts: BTreeSet::new(),
            runs: BTreeSet::new(),
            reads: BTreeSet::new(),
        }
    }

    fn value(selection: &Selection, key: &str) -> Option<String> {
        let rendered = selection.to_string();
        let prefix = format!("{key}=");
        rendered
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .map(str::to_owned)
    }

    #[test]
    fn dev_dependency_reaches_direct_dev_dependants_and_their_benches_only() {
        let mut direct_consumer = crate_with(
            "direct-consumer",
            "crates/direct-consumer",
            &["mid"],
            &["dev-helper"],
            &[],
        );
        direct_consumer.executable = true;

        let mut runner_crate = crate_with("runner-crate", "crates/runner-crate", &[], &[], &[]);
        runner_crate.runs = names(&["direct-consumer"]);

        let ws = Workspace {
            crates: vec![
                crate_with("dev-helper", "crates/dev-helper", &[], &[], &[]),
                crate_with("mid", "crates/mid", &[], &["dev-helper"], &["mid_bench"]),
                crate_with(
                    "downstream-normal",
                    "crates/downstream-normal",
                    &["mid"],
                    &[],
                    &["downstream_bench"],
                ),
                crate_with(
                    "downstream-dev",
                    "crates/downstream-dev",
                    &[],
                    &["mid"],
                    &["downstream_dev_bench"],
                ),
                direct_consumer,
                crate_with(
                    "consumer-of-direct",
                    "crates/consumer-of-direct",
                    &["direct-consumer"],
                    &[],
                    &[],
                ),
                runner_crate,
            ],
            packages: vec![Package {
                ecosystem: Ecosystem::TypeScript,
                name: "@goodfetch/runner-pkg".to_owned(),
                folder: RepoPath::new("packages/runner-pkg"),
                dependencies: BTreeSet::new(),
                runtime_dependencies: BTreeSet::new(),
                runs: names(&["direct-consumer"]),
                loaded_by_every_run: false,
            }],
            visual_tests: Vec::new(),
            models: Vec::new(),
            miri_crates: BTreeSet::new(),
            loom_crates: BTreeSet::new(),
            kennel: Kennel {
                dependencies: names(&["mid"]),
                runs: names(&["direct-consumer"]),
            },
        };

        let selection = select(
            &ws,
            &[RepoPath::new("crates/dev-helper/src/lib.rs")],
            &ChangedParts::default(),
        );

        assert_eq!(
            value(&selection, "crates").as_deref(),
            Some("dev-helper direct-consumer mid"),
            "dev-dep change must reach only direct dev-dependants:\n{selection}"
        );
        assert_eq!(
            value(&selection, "bench-targets").as_deref(),
            Some("mid/mid_bench"),
            "direct dev-dependants' benches compile dev-deps, transitive dependants' do not:\n{selection}"
        );
        assert_eq!(
            value(&selection, "vitest-packages").as_deref(),
            Some(""),
            "dev-dep change must not trigger packages running a dev-dependant executable:\n{selection}"
        );
        assert!(
            !selection.selects(Job::Kennel),
            "dev-dep change must not propagate into Kennel:\n{selection}"
        );
    }

    #[test]
    fn normal_and_build_dependencies_propagate_transitively_into_one_hop_dev_dependants() {
        let mut build_dep_user = crate_with(
            "build-dep-user",
            "crates/build-dep-user",
            &["base-lib"],
            &[],
            &["build_user_bench"],
        );
        build_dep_user.build_dependencies = names(&["base-lib"]);

        let ws = Workspace {
            crates: vec![
                crate_with("base-lib", "crates/base-lib", &[], &[], &[]),
                build_dep_user,
                crate_with(
                    "normal-user",
                    "crates/normal-user",
                    &["build-dep-user"],
                    &[],
                    &["normal_user_bench"],
                ),
                crate_with(
                    "dev-of-normal",
                    "crates/dev-of-normal",
                    &[],
                    &["normal-user"],
                    &["dev_of_normal_bench"],
                ),
                crate_with(
                    "downstream-of-dev",
                    "crates/downstream-of-dev",
                    &["dev-of-normal"],
                    &[],
                    &["downstream_of_dev_bench"],
                ),
            ],
            packages: Vec::new(),
            visual_tests: Vec::new(),
            models: Vec::new(),
            miri_crates: BTreeSet::new(),
            loom_crates: BTreeSet::new(),
            kennel: Kennel::default(),
        };

        let selection = select(
            &ws,
            &[RepoPath::new("crates/base-lib/src/lib.rs")],
            &ChangedParts::default(),
        );

        assert_eq!(
            value(&selection, "crates").as_deref(),
            Some("base-lib build-dep-user dev-of-normal normal-user"),
            "normal/build deps must propagate transitively and reach 1-hop dev-dependants only:\n{selection}"
        );
        assert_eq!(
            value(&selection, "bench-targets").as_deref(),
            Some(
                "build-dep-user/build_user_bench dev-of-normal/dev_of_normal_bench normal-user/normal_user_bench"
            ),
            "benches of transitive built crates and their 1-hop dev-dependants must be selected:\n{selection}"
        );
    }
}
