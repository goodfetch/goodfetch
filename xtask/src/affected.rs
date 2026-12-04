//! `xtask affected`, the pull-request tier's one change-detection job (ADRs
//! 0032 and 0061): from the paths a change touches, which jobs run and what
//! each test runner selects. CI gives it a base and a head; locally it diffs
//! the working tree, uncommitted and untracked files included, against the
//! merge base with `origin/main`, or with the branch `--since` names. Both
//! modes feed the same rules.

mod compile_scope;
mod git;
mod imports;
mod parts;
mod path_rules;
mod readers;
mod selection;
mod vitest_tiers;
mod workspace;

use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;

use crate::environment::Environment;
use crate::output;

pub(crate) use compile_scope::{
    CompileScope, ScopeEvidence, UnitGraphParity, verify_unit_graph_parity,
};
pub(crate) use git::Range;
pub(crate) use parts::ChangedParts;
pub(crate) use path_rules::UNPUBLISHED_DOCS_FOLDERS;
pub(crate) use readers::{literal_readers, tests_read_elsewhere};
pub(crate) use selection::{Job, Selection, selectable_job_ids, strip_runner_prefix, tests_folder};
use workspace::{Ecosystem, Workspace};

/// A path relative to the repository root, with `/` separators and no
/// trailing one: a changed file or a package's folder.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RepoPath(String);

impl RepoPath {
    pub(crate) fn new(path: impl Into<String>) -> Self {
        let path: String = path.into();
        Self(path.trim_end_matches('/').to_owned())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this path is `folder` or lies inside it.
    pub(crate) fn is_in(&self, folder: &str) -> bool {
        let folder = folder.trim_end_matches('/');
        self.0 == folder
            || self
                .0
                .strip_prefix(folder)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

/// The selection for `range` in the repository at `root`.
pub(crate) fn select(cargo: &OsStr, root: &Path, range: &Range) -> Result<Selection> {
    select_among(root, &WorkspaceMembers::read(cargo, root)?, range)
}

/// The selection for `range` among `members`, the repository's at `root`.
pub(crate) fn select_among(
    root: &Path,
    members: &WorkspaceMembers,
    range: &Range,
) -> Result<Selection> {
    let paths = changed_paths(root, range)?;
    let parts = changed_parts(root, range, members, &paths)?;
    select_with_readers(root, members, &paths, &parts)
}

/// The parts of each changed Markdown file no member owns, read from both
/// sides of `range`; a file missing from one side is left out, so it counts
/// as changed throughout.
fn changed_parts(
    root: &Path,
    range: &Range,
    members: &WorkspaceMembers,
    paths: &[RepoPath],
) -> Result<ChangedParts> {
    let mut parts = ChangedParts::default();
    let documents = paths.iter().filter(|path| {
        members.owner(path.as_str()).is_none()
            && Path::new(path.as_str())
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
    });
    for path in documents {
        if let (Some(before), Some(after)) = git::versions(root, range, path)? {
            parts.insert(path.clone(), &before, &after);
        }
    }
    Ok(parts)
}

/// The selection for a change to `paths` in the repository at `root`, in
/// which a member whose own files name a changed path no member owns is
/// changed too: its test may read that file at run time (`TESTING.md`),
/// which no build or import shows, and the quick gate runs no such test
/// (ADR 0135). The gate's evidence widens its parts the same way. Of a
/// document whose `parts` were read, only the changed parts' readers are
/// (`literal_readers`). A crate whose changed `tests/` file a file outside
/// that folder names is changed throughout, as before #2238
/// (`tests_read_elsewhere`).
fn select_with_readers(
    root: &Path,
    members: &WorkspaceMembers,
    paths: &[RepoPath],
    parts: &ChangedParts,
) -> Result<Selection> {
    let mut widened = paths.to_vec();
    let readers = literal_readers(root, members, paths, parts)?;
    let shared = tests_read_elsewhere(root, members, paths)?;
    widened.extend(
        readers
            .keys()
            .chain(shared.keys())
            .filter_map(|member| members.folder(member))
            .map(|folder| RepoPath::new(format!("{folder}/.evidence"))),
    );
    Ok(selection::select(&members.workspace, &widened, parts))
}

/// The paths `range` changes in the repository at `root`.
pub(crate) fn changed_paths(root: &Path, range: &Range) -> Result<Vec<RepoPath>> {
    git::changed_paths(root, range)
}

/// The pseudo-member that names the tests no workspace member owns, where a
/// member's name is taken.
pub(crate) const UNOWNED: &str = ":unowned";

/// Which runners test a member of the workspaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A crate, tested by nextest.
    Crate,
    /// A pnpm package, tested by Vitest and Playwright.
    TypeScript,
    /// A uv package, tested by pytest.
    Python,
}

/// The members of the repository's three workspaces, each named as `just
/// test` takes it and as the selection lists it: a crate by its name, a
/// pnpm or uv package by its folder.
pub(crate) struct WorkspaceMembers {
    workspace: Workspace,
    cargo_packages: Vec<crate::metadata::Package>,
}

impl WorkspaceMembers {
    pub(crate) fn read(cargo: &OsStr, root: &Path) -> Result<Self> {
        let (workspace, cargo_packages) = workspace::read_with_packages(cargo, root)?;
        Ok(Self {
            workspace,
            cargo_packages,
        })
    }

    /// Cargo workspace packages already loaded from `cargo metadata` when
    /// constructing this [`WorkspaceMembers`], allowing callers such as
    /// `evidence::rust_inputs` to avoid spawning `cargo metadata` a second time.
    pub(crate) fn cargo_packages(&self) -> &[crate::metadata::Package] {
        &self.cargo_packages
    }

    /// Whether `member` owns a visual test, which the visual job runs.
    pub(crate) fn owns_a_visual_test(&self, member: &str) -> bool {
        self.workspace
            .visual_tests
            .iter()
            .any(|test| self.owner(test.as_str()).as_deref() == Some(member))
    }

    /// Every member's name and kind. Dual-manifest folders carry explicit
    /// `ts:` and `pytest:` prefixes so neither language masks the other (`E5`).
    pub(crate) fn all(&self) -> impl Iterator<Item = (String, Kind)> + '_ {
        let dual = selection::dual_manifest_folders(&self.workspace);
        let crates = self
            .workspace
            .crates
            .iter()
            .map(|krate| (krate.name.clone(), Kind::Crate));
        let packages = self.workspace.packages.iter().map(move |package| {
            let kind = match package.ecosystem {
                Ecosystem::TypeScript => Kind::TypeScript,
                Ecosystem::Python => Kind::Python,
            };
            (
                selection::package_member_id(&package.folder, package.ecosystem, &dual),
                kind,
            )
        });
        crates.chain(packages)
    }

    /// The folder of the member named `name`, as a repository path.
    pub(crate) fn folder(&self, name: &str) -> Option<String> {
        let bare = selection::strip_runner_prefix(name);
        self.workspace
            .crates
            .iter()
            .find(|krate| krate.name == bare)
            .map(|krate| krate.folder.as_str().to_owned())
            .or_else(|| {
                self.workspace
                    .packages
                    .iter()
                    .find(|package| package.folder.as_str() == bare)
                    .map(|package| package.folder.as_str().to_owned())
            })
    }

    /// The member that owns `path`, a repository path: the one whose folder
    /// holds it most closely.
    pub(crate) fn owner(&self, path: &str) -> Option<String> {
        selection::owner_name(&self.workspace, &RepoPath::new(path))
    }

    /// The crate whose `tests/` folder holds `path`, as its name and its
    /// folder.
    pub(crate) fn tests_owner(&self, path: &RepoPath) -> Option<(&str, &str)> {
        selection::tests_owner(&self.workspace, path)
            .map(|krate| (krate.name.as_str(), krate.folder.as_str()))
    }

    /// The selection for a change to `paths`, each changed throughout.
    pub(crate) fn select(&self, paths: &[RepoPath]) -> Selection {
        selection::select(&self.workspace, paths, &ChangedParts::default())
    }

    /// Fail-closed compile and lint scope classification for `paths` and
    /// non-graph `evidence` (`SC1`, #4364).
    pub(crate) fn compile_scope(
        &self,
        paths: &[RepoPath],
        evidence: &ScopeEvidence,
    ) -> CompileScope {
        compile_scope::classify(&self.workspace, paths, evidence)
    }

    /// All Cargo workspace member crate names.
    pub(crate) fn crate_names(&self) -> std::collections::BTreeSet<String> {
        self.workspace
            .crates
            .iter()
            .map(|krate| krate.name.clone())
            .collect()
    }

    /// The ecosystem kind of workspace `member`, if it is a known crate or
    /// package.
    pub(crate) fn kind(&self, member: &str) -> Option<Kind> {
        let bare = selection::strip_runner_prefix(member);
        if self.workspace.crates.iter().any(|k| k.name == bare) {
            return Some(Kind::Crate);
        }
        let expected = if member.starts_with("ts:") {
            Some(Ecosystem::TypeScript)
        } else if member.starts_with("pytest:") {
            Some(Ecosystem::Python)
        } else {
            None
        };
        self.workspace
            .packages
            .iter()
            .find(|pkg| {
                pkg.folder.as_str() == bare && expected.is_none_or(|eco| pkg.ecosystem == eco)
            })
            .map(|pkg| match pkg.ecosystem {
                Ecosystem::TypeScript => Kind::TypeScript,
                Ecosystem::Python => Kind::Python,
            })
    }

    /// Workspace crates that `member` transitively depends on or executes
    /// (for Rust dep-info and source-tree content keys, `R5`).
    pub(crate) fn transitive_dependency_crates(
        &self,
        member: &str,
    ) -> std::collections::BTreeSet<String> {
        let bare = selection::strip_runner_prefix(member);
        let mut seed_crates = std::collections::BTreeSet::new();
        if let Some(krate) = self.workspace.crates.iter().find(|k| k.name == bare) {
            seed_crates.insert(krate.name.clone());
            seed_crates.extend(krate.dependencies.iter().cloned());
            seed_crates.extend(krate.runs.iter().cloned());
        } else {
            let pkgs = self.transitive_packages(member);
            for pkg in pkgs {
                seed_crates.extend(pkg.runs.iter().cloned());
            }
        }
        self.expand_built_from(seed_crates)
    }

    /// Repository-relative folders of `member` and every transitive workspace
    /// dependency (`dependencies`, `built_from`, `runs`, `reads`, and
    /// `loaded_by_every_run` ecosystem packages; `R5`).
    pub(crate) fn transitive_dependency_folders(
        &self,
        member: &str,
    ) -> std::collections::BTreeSet<String> {
        let bare = selection::strip_runner_prefix(member);
        let mut folders = std::collections::BTreeSet::new();
        for crate_name in self.transitive_dependency_crates(member) {
            if let Some(krate) = self.workspace.crates.iter().find(|k| k.name == crate_name) {
                folders.insert(krate.folder.as_str().to_owned());
            }
        }
        if let Some(krate) = self.workspace.crates.iter().find(|k| k.name == bare) {
            for read_folder in &krate.reads {
                folders.insert(read_folder.as_str().to_owned());
                for pkg in self.runtime_transitive_packages(read_folder.as_str()) {
                    folders.insert(pkg.folder.as_str().to_owned());
                }
            }
        } else {
            for pkg in self.transitive_packages(member) {
                folders.insert(pkg.folder.as_str().to_owned());
            }
        }
        folders
    }

    /// Workspace crates whose Rust sources and dep-info reach a
    /// `Reach::Job(job)` gate step (`R5`).
    pub(crate) fn job_dependency_crates(&self, job: Job) -> std::collections::BTreeSet<String> {
        let mut crates = std::collections::BTreeSet::new();
        match job {
            Job::Perf => {
                for krate in self
                    .workspace
                    .crates
                    .iter()
                    .filter(|k| !k.benches.is_empty())
                {
                    crates.extend(self.transitive_dependency_crates(&krate.name));
                }
            }
            Job::Miri => {
                for krate in &self.workspace.miri_crates {
                    crates.extend(self.transitive_dependency_crates(krate));
                }
            }
            Job::Loom => {
                for krate in &self.workspace.loom_crates {
                    crates.extend(self.transitive_dependency_crates(krate));
                }
            }
            Job::PreMerge => {
                for (name, kind) in self.all() {
                    if kind == Kind::Crate {
                        crates.insert(name);
                    }
                }
            }
            Job::Docs | Job::Visual | Job::Tlc | Job::Kennel | Job::Sinks | Job::Evaluation => {}
        }
        crates
    }

    /// Declared repository paths/folders that reach a `Reach::Job(job)` gate
    /// step (`R5`).
    pub(crate) fn job_input_paths(&self, job: Job) -> std::collections::BTreeSet<String> {
        let mut paths = std::collections::BTreeSet::new();
        match job {
            Job::Perf => {
                paths.insert(crate::register::TESTING_FILE.to_owned());
                for krate in self
                    .workspace
                    .crates
                    .iter()
                    .filter(|k| !k.benches.is_empty())
                {
                    paths.extend(self.transitive_dependency_folders(&krate.name));
                }
            }
            Job::Docs => {
                paths.insert("docs".to_owned());
                paths.insert("website".to_owned());
                paths.insert(path_rules::CATALOG_CRATE.to_owned());
                for (name, _) in self.all() {
                    if let Some(folder) = self.folder(&name) {
                        paths.insert(format!("{folder}/README.md"));
                    }
                }
            }
            Job::Visual => {
                for input in path_rules::VISUAL_INPUTS {
                    paths.insert(input.to_owned());
                }
                for test in &self.workspace.visual_tests {
                    paths.insert(test.as_str().to_owned());
                    if let Some(owner) = self.owner(test.as_str()) {
                        paths.extend(self.transitive_dependency_folders(&owner));
                    }
                }
            }
            Job::Tlc => {
                paths.insert(crate::tlc::MODELS_FOLDER.to_owned());
                for input in path_rules::TLC_INPUTS {
                    paths.insert(input.to_owned());
                }
                for model in &self.workspace.models {
                    paths.insert(model.folder.as_str().to_owned());
                    for trace in &model.traces {
                        paths.insert(trace.as_str().to_owned());
                    }
                }
            }
            Job::Miri => {
                paths.insert("ci/miri.toml".to_owned());
                for krate in &self.workspace.miri_crates {
                    paths.extend(self.transitive_dependency_folders(krate));
                }
            }
            Job::Loom => {
                paths.insert("ci/loom.toml".to_owned());
                for krate in &self.workspace.loom_crates {
                    paths.extend(self.transitive_dependency_folders(krate));
                }
            }
            Job::Kennel => {
                paths.insert(crate::kennel::FOLDER.to_owned());
                let seed: std::collections::BTreeSet<String> = self
                    .workspace
                    .kennel
                    .dependencies
                    .iter()
                    .chain(self.workspace.kennel.runs.iter())
                    .cloned()
                    .collect();
                for krate_name in self.expand_built_from(seed) {
                    if let Some(krate) = self.workspace.crates.iter().find(|k| k.name == krate_name)
                    {
                        paths.insert(krate.folder.as_str().to_owned());
                    }
                }
            }
            Job::PreMerge | Job::Sinks | Job::Evaluation => {
                for (name, _) in self.all() {
                    if let Some(folder) = self.folder(&name) {
                        paths.insert(folder);
                    }
                }
            }
        }
        paths
    }

    fn expand_built_from(
        &self,
        mut visited: std::collections::BTreeSet<String>,
    ) -> std::collections::BTreeSet<String> {
        let mut queue: Vec<String> = visited.iter().cloned().collect();
        while let Some(name) = queue.pop() {
            if let Some(krate) = self.workspace.crates.iter().find(|k| k.name == name) {
                for dep in &krate.built_from {
                    if visited.insert(dep.clone()) {
                        queue.push(dep.clone());
                    }
                }
            }
        }
        visited
    }

    fn transitive_packages(&self, member: &str) -> Vec<&workspace::Package> {
        let bare = selection::strip_runner_prefix(member);
        let expected = if member.starts_with("ts:") {
            Some(Ecosystem::TypeScript)
        } else if member.starts_with("pytest:") {
            Some(Ecosystem::Python)
        } else {
            None
        };
        let Some(root_pkg) = self.workspace.packages.iter().find(|pkg| {
            pkg.folder.as_str() == bare && expected.is_none_or(|eco| pkg.ecosystem == eco)
        }) else {
            return Vec::new();
        };
        let eco = root_pkg.ecosystem;
        let mut visited: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        let mut queue: Vec<&workspace::Package> = Vec::new();
        visited.insert(root_pkg.name.as_str());
        queue.push(root_pkg);
        for pkg in &self.workspace.packages {
            if pkg.ecosystem == eco && pkg.loaded_by_every_run && visited.insert(pkg.name.as_str())
            {
                queue.push(pkg);
            }
        }
        let mut result = Vec::new();
        while let Some(pkg) = queue.pop() {
            result.push(pkg);
            for dep_name in &pkg.dependencies {
                if let Some(dep) = self
                    .workspace
                    .packages
                    .iter()
                    .find(|p| p.ecosystem == eco && p.name == *dep_name)
                    && visited.insert(dep.name.as_str())
                {
                    queue.push(dep);
                }
            }
        }
        result
    }

    fn runtime_transitive_packages(&self, folder: &str) -> Vec<&workspace::Package> {
        let mut visited: std::collections::BTreeSet<(u8, &str)> = std::collections::BTreeSet::new();
        let mut queue: Vec<&workspace::Package> = Vec::new();
        let eco_id = |eco: Ecosystem| match eco {
            Ecosystem::TypeScript => 0u8,
            Ecosystem::Python => 1u8,
        };
        for pkg in &self.workspace.packages {
            if pkg.folder.as_str() == folder
                && visited.insert((eco_id(pkg.ecosystem), pkg.name.as_str()))
            {
                queue.push(pkg);
            }
        }
        let mut result = Vec::new();
        while let Some(pkg) = queue.pop() {
            result.push(pkg);
            for dep_name in &pkg.runtime_dependencies {
                if let Some(dep) = self
                    .workspace
                    .packages
                    .iter()
                    .find(|p| p.ecosystem == pkg.ecosystem && p.name == *dep_name)
                    && visited.insert((eco_id(dep.ecosystem), dep.name.as_str()))
                {
                    queue.push(dep);
                }
            }
        }
        result
    }
}

/// `xtask affected`'s arguments: a base and a head, or `--local`.
#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("change").required(true).args(["base", "local"])))]
pub(crate) struct Arguments {
    /// The change's base, for CI: the change is what `--head` changed
    /// since its merge base with it.
    #[arg(long, requires = "head")]
    base: Option<String>,
    #[arg(long, requires = "base")]
    head: Option<String>,
    /// The working tree, uncommitted and untracked files included,
    /// against the merge base with `origin/main`, or with `--since`.
    #[arg(long, conflicts_with_all = ["base", "head"])]
    local: bool,
    /// With `--local`, the revision whose merge base with `HEAD` the working
    /// tree is read against, in place of `origin/main`: the integration
    /// branch a ticket goes into, or what a push's remote ref holds.
    #[arg(long, requires = "local")]
    since: Option<String>,
}

pub(crate) fn run(arguments: Arguments, environment: &Environment) -> Result<ExitCode> {
    let range = match (arguments.base, arguments.head) {
        (Some(base), Some(head)) => Range::Commits { base, head },
        _ => Range::WorkingTree {
            since: arguments.since,
        },
    };
    let selection = select(&environment.cargo, &environment.root, &range)?;
    output::line(selection.to_string().trim_end());
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests;
