//! Fail-closed affected-crate scoping for `cross-compile` and `xtask lint`
//! `ExclusiveTarget` checks (`SC1`, spec `#4360` / `#4364`, ADR 0135), plus the
//! `cargo --unit-graph` feature-unification parity guard preventing silent Cargo
//! dependency hash splits relative to `--workspace`.
//!
//! Size: one cohesive concern — fail-closed compile/lint scope classification,
//! Cargo `--unit-graph` parity verification, and unit tests.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use super::RepoPath;
use super::selection::{Owner, needs_no_tests, owners, strip_runner_prefix, with_dependants};
use super::workspace::{Crate, Workspace};
use crate::{codegen, kennel};

/// Excluded first-party test library checked by `ci/clippy-excluded.sh` (root
/// `Cargo.toml` `[workspace.exclude]`).
const CONNECTION_LIBRARY_FOLDER: &str =
    "crates/foxhound/goodfetch-foxhound/tests/libraries/connection-library";

/// Compatibility corpus folder checked by `xtask compat check`.
const COMPAT_FOLDER: &str = "compat";

/// Workspace-hack crates that unify build- and code-side features across every
/// workspace member (ADR 0094); any edit forces full `--workspace`.
const WORKSPACE_HACK_CRATES: [&str; 2] =
    ["goodfetch-workspace-hack", "goodfetch-dev-workspace-hack"];

/// Workspace-hack crate folders whose edits always force full `--workspace`.
const WORKSPACE_HACK_FOLDERS: [&str; 2] = [
    "crates/goodfetch-workspace-hack",
    "crates/goodfetch-dev-workspace-hack",
];

/// Exact repository-relative paths whose edits force full `--workspace`.
const GLOBAL_EXACT_PATHS: [&str; 9] = [
    "justfile",
    "rust-toolchain.toml",
    "ci/cross-compile.sh",
    "ci/lint.sh",
    "ci/clippy-excluded.sh",
    "ci/gate-build-env.sh",
    "ci/container.sh",
    "Cargo.toml",
    "Cargo.lock",
];

/// Repository-relative folders whose edits always force full `--workspace`.
const GLOBAL_FOLDERS: [&str; 5] = [".cargo", "ci/just", "ci/musl", "ci/windows", "vendor"];

/// File names at any depth whose edits always force full `--workspace`.
const GLOBAL_FILE_NAMES: [&str; 7] = [
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "clippy.toml",
    ".clippy.toml",
    "deny.toml",
    "build.rs",
];

/// Consolidated compatibility writer example name (`xtask/src/compat/writer.rs`).
const COMPAT_WRITER_EXAMPLE: &str = "compat-writer";

/// Prefix of standalone compatibility writer examples (`compat-<format>`).
const COMPAT_EXAMPLE_PREFIX: &str = "compat-";

/// Non-graph evidence (Cargo dep-info, string-literal readers, and
/// `tests_read_elsewhere`) supplied by `xtask gate` when computing compile scope.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScopeEvidence {
    /// Workspace members reached via dep-info, literal readers, or shared
    /// `tests/` reads, mapped to the human-readable reason.
    pub(crate) readers: BTreeMap<String, String>,
    /// Populated when evidence could not prove boundedness (e.g., missing
    /// Cargo dep-info for a crate, unreadable history, or non-member hits).
    pub(crate) unbounded_reason: Option<String>,
}

/// Fail-closed compile and lint scope classification for a diff (`SC1`, #4364).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CompileScope {
    /// At least one global, structural, unowned, or evidence-unbounded trigger
    /// fired: `cross-compile` and `xtask lint` must run full `--workspace`.
    Workspace { reason: String },
    /// Every changed path is proven bounded to a known subset of workspace
    /// crates (plus transitive reverse dependants and dep-info/literal readers),
    /// with explicit booleans gating each `ExclusiveTarget` check.
    Crates {
        /// Sorted affected workspace crates (`changed_crates ∪ transitive
        /// reverse dependants across normal, build, and dev dependencies ∪
        /// dep-info/literal-reader crates`).
        crates: BTreeSet<String>,
        /// True iff at least one crate in `crates` declares a `bench` or
        /// `example` target.
        include_benches_examples: bool,
        /// True iff any changed path touches `kennel/`,
        /// `crates/foxhound/goodfetch-foxhound/tests/libraries/connection-library/`,
        /// or `goodfetch-protocol` (or any root crate Kennel depends on).
        run_clippy_excluded: bool,
        /// True iff `xtask codegen --matching-inputs` (`codegen::is_input`)
        /// matches any changed path.
        run_codegen: bool,
        /// True iff any changed path touches `compat/`, `xtask/src/compat*`,
        /// or any crate in a `compat-writer` / `compat-*` example's transitive
        /// dependency closure.
        run_compat: bool,
    },
}

struct PathScan {
    seed_crates: BTreeSet<String>,
    run_clippy_excluded: bool,
    run_codegen: bool,
    run_compat: bool,
}

fn scan_changed_paths(
    workspace: &Workspace,
    changed_paths: &[RepoPath],
    custom_build_scripts: &BTreeSet<&str>,
) -> Result<PathScan, String> {
    let mut scan = PathScan {
        seed_crates: BTreeSet::new(),
        run_clippy_excluded: false,
        run_codegen: false,
        run_compat: false,
    };
    for path in changed_paths {
        if let Some(reason) = global_trigger(path, custom_build_scripts) {
            return Err(reason);
        }
        if codegen::is_input(path.as_str()) {
            scan.run_codegen = true;
        }
        if path.is_in(kennel::FOLDER) || path.is_in(CONNECTION_LIBRARY_FOLDER) {
            scan.run_clippy_excluded = true;
        }
        if path.is_in(COMPAT_FOLDER)
            || path.as_str() == "xtask/src/compat.rs"
            || path.is_in("xtask/src/compat")
        {
            scan.run_compat = true;
        }

        let path_owners = owners(workspace, path);
        if path_owners.is_empty() {
            let bounded_unowned =
                needs_no_tests(path) || path.is_in(kennel::FOLDER) || path.is_in(COMPAT_FOLDER);
            if !bounded_unowned {
                return Err(format!("unowned non-docs path changed: {}", path.as_str()));
            }
            continue;
        }

        for owned in path_owners {
            if let Owner::Crate(krate) = owned {
                if let Some(reason) = workspace_crate_trigger(krate) {
                    return Err(reason);
                }
                scan.seed_crates.insert(krate.name.clone());
            }
        }
    }
    Ok(scan)
}

/// Classifies `changed_paths` against `workspace` and non-graph `evidence` into
/// either a fail-closed [`CompileScope::Workspace`] or bounded
/// [`CompileScope::Crates`].
pub(crate) fn classify(
    workspace: &Workspace,
    changed_paths: &[RepoPath],
    evidence: &ScopeEvidence,
) -> CompileScope {
    if let Some(reason) = &evidence.unbounded_reason {
        return CompileScope::Workspace {
            reason: reason.clone(),
        };
    }

    let crates_by_name: BTreeMap<&str, &Crate> = workspace
        .crates
        .iter()
        .map(|krate| (krate.name.as_str(), krate))
        .collect();
    let package_folders: BTreeSet<&str> = workspace
        .packages
        .iter()
        .map(|pkg| pkg.folder.as_str())
        .collect();
    let custom_build_scripts: BTreeSet<&str> = workspace
        .crates
        .iter()
        .flat_map(|krate| krate.build_scripts.iter().map(RepoPath::as_str))
        .collect();

    let mut scan = match scan_changed_paths(workspace, changed_paths, &custom_build_scripts) {
        Ok(scan) => scan,
        Err(reason) => return CompileScope::Workspace { reason },
    };

    for (reader, why) in &evidence.readers {
        let bare = strip_runner_prefix(reader);
        if let Some(krate) = crates_by_name.get(bare) {
            if let Some(reason) = workspace_crate_trigger(krate) {
                return CompileScope::Workspace {
                    reason: format!("{reason} (via {why})"),
                };
            }
            scan.seed_crates.insert(krate.name.clone());
        } else if !package_folders.contains(bare) {
            return CompileScope::Workspace {
                reason: format!("reader hit outside bounded workspace crates: {reader} ({why})"),
            };
        }
    }

    let members: Vec<&Crate> = workspace.crates.iter().collect();
    let affected = with_dependants(
        &members,
        &scan.seed_crates,
        |krate| krate.name.as_str(),
        |krate| &krate.dependencies,
    );

    let mut crates = BTreeSet::new();
    let mut include_benches_examples = false;
    for krate in affected {
        if let Some(reason) = workspace_crate_trigger(krate) {
            return CompileScope::Workspace { reason };
        }
        if !krate.benches.is_empty() || !krate.examples.is_empty() {
            include_benches_examples = true;
        }
        crates.insert(krate.name.clone());
    }

    if crates.contains("goodfetch-protocol")
        || crates.contains("goodfetch-collie-client")
        || workspace
            .kennel
            .dependencies
            .iter()
            .any(|dep| crates.contains(dep))
    {
        scan.run_clippy_excluded = true;
    }

    let compat_closure = compat_writer_dependency_closure(workspace);
    if crates.iter().any(|name| compat_closure.contains(name)) {
        scan.run_compat = true;
    }

    CompileScope::Crates {
        crates,
        include_benches_examples,
        run_clippy_excluded: scan.run_clippy_excluded,
        run_codegen: scan.run_codegen,
        run_compat: scan.run_compat,
    }
}

fn global_trigger(path: &RepoPath, custom_build_scripts: &BTreeSet<&str>) -> Option<String> {
    let raw = path.as_str();
    let file_name = raw.rsplit('/').next().unwrap_or(raw);

    if GLOBAL_FILE_NAMES.contains(&file_name) {
        return Some(format!(
            "global manifest/config/build script changed: {raw}"
        ));
    }
    if custom_build_scripts.contains(raw) {
        return Some(format!("custom build script changed: {raw}"));
    }
    if GLOBAL_EXACT_PATHS.contains(&raw) {
        return Some(format!("global build/lint input changed: {raw}"));
    }
    if GLOBAL_FOLDERS.iter().any(|folder| path.is_in(folder)) {
        return Some(format!("global toolchain/CI/vendor path changed: {raw}"));
    }
    if WORKSPACE_HACK_FOLDERS
        .iter()
        .any(|folder| path.is_in(folder))
    {
        return Some(format!("workspace-hack crate changed: {raw}"));
    }
    if raw.starts_with("ci/compiler-") {
        return Some(format!("compiler-cache config changed: {raw}"));
    }
    None
}

fn workspace_crate_trigger(krate: &Crate) -> Option<String> {
    if WORKSPACE_HACK_CRATES.contains(&krate.name.as_str()) {
        return Some(format!("workspace-hack crate touched: {}", krate.name));
    }
    if krate.proc_macro {
        return Some(format!("proc-macro crate touched: {}", krate.name));
    }
    None
}

/// Computes the transitive forward dependency closure of every workspace crate
/// declaring a `compat-writer` or `compat-*` example target.
fn compat_writer_dependency_closure(workspace: &Workspace) -> BTreeSet<String> {
    let by_name: BTreeMap<&str, &Crate> = workspace
        .crates
        .iter()
        .map(|krate| (krate.name.as_str(), krate))
        .collect();
    let mut visited = BTreeSet::new();
    let mut queue: Vec<String> = workspace
        .crates
        .iter()
        .filter(|krate| {
            krate.examples.iter().any(|example| {
                example == COMPAT_WRITER_EXAMPLE || example.starts_with(COMPAT_EXAMPLE_PREFIX)
            })
        })
        .map(|krate| krate.name.clone())
        .collect();
    for name in &queue {
        visited.insert(name.clone());
    }
    while let Some(name) = queue.pop() {
        if let Some(krate) = by_name.get(name.as_str()) {
            for dep in &krate.dependencies {
                if visited.insert(dep.clone()) {
                    queue.push(dep.clone());
                }
            }
        }
    }
    visited
}

/// One resolved Cargo unit from `cargo -Z unstable-options --unit-graph`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct UnitSignature {
    pub(crate) pkg_id: String,
    pub(crate) target_kind: Vec<String>,
    pub(crate) target_name: String,
    pub(crate) mode: String,
    pub(crate) platform: Option<String>,
    pub(crate) features: Vec<String>,
}

/// Unit identity without its resolved feature vector, used to diff scoped vs
/// `--workspace` features for the same unit.
type UnitIdentity<'a> = (&'a str, &'a [String], &'a str, &'a str, Option<&'a str>);

/// One unit whose resolved feature set in a scoped `-p` invocation differs from
/// `--workspace`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FeatureDivergence {
    pub(crate) pkg_id: String,
    pub(crate) target_name: String,
    pub(crate) scoped_features: Vec<String>,
    pub(crate) workspace_features: Vec<Vec<String>>,
}

/// Result of comparing Cargo `--unit-graph` feature resolution between scoped
/// `-p <crates>` and `--workspace`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UnitGraphParity {
    /// Every unit in the scoped invocation matches an identical unit (same
    /// features) in `--workspace`, so zero dependency cache hashes split.
    Matched {
        /// Extra Cargo `--features` (`<crate>/<feature>`) needed to maintain
        /// zero-diff parity with `--workspace` (empty when already unified).
        extra_features: Vec<String>,
    },
    /// At least one unit diverged from `--workspace` and could not be unified
    /// cleanly via workspace-member feature flags; callers must fail closed to
    /// `--workspace`.
    Diverged { divergences: Vec<FeatureDivergence> },
}

impl UnitGraphParity {
    /// Summarizes divergences into a concise diagnostic string for gate logs.
    pub(crate) fn divergence_summary(&self) -> Option<String> {
        let Self::Diverged { divergences } = self else {
            return None;
        };
        let mut pkgs: BTreeSet<&str> = BTreeSet::new();
        for div in divergences {
            let short = div.pkg_id.rsplit('/').next().unwrap_or(div.pkg_id.as_str());
            pkgs.insert(short);
        }
        let sample: Vec<&str> = pkgs.into_iter().take(4).collect();
        Some(format!(
            "cargo --unit-graph feature divergence on {} unit(s): {}",
            divergences.len(),
            sample.join(", ")
        ))
    }
}

#[derive(Deserialize)]
struct RawUnitGraph {
    units: Vec<RawUnit>,
}

#[derive(Deserialize)]
struct RawUnit {
    pkg_id: String,
    target: RawUnitTarget,
    mode: String,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    features: Vec<String>,
}

#[derive(Deserialize)]
struct RawUnitTarget {
    kind: Vec<String>,
    name: String,
}

fn read_unit_graph(cargo: &OsStr, root: &Path, args: &[String]) -> Result<BTreeSet<UnitSignature>> {
    let mut cmd = crate::child_cargo::command(cargo);
    cmd.env("RUSTC_BOOTSTRAP", "1")
        .args(args)
        .args(["-Z", "unstable-options", "--unit-graph"])
        .current_dir(root);
    let output = cmd
        .output()
        .with_context(|| format!("running cargo --unit-graph ({})", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "cargo --unit-graph ({}) failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let parsed: RawUnitGraph =
        serde_json::from_slice(&output.stdout).context("parsing cargo --unit-graph JSON")?;
    Ok(parsed
        .units
        .into_iter()
        .map(|mut unit| {
            unit.features.sort();
            UnitSignature {
                pkg_id: unit.pkg_id,
                target_kind: unit.target.kind,
                target_name: unit.target.name,
                mode: unit.mode,
                platform: unit.platform,
                features: unit.features,
            }
        })
        .collect())
}

fn diff_unit_graphs(
    workspace_units: &BTreeSet<UnitSignature>,
    scoped_units: &BTreeSet<UnitSignature>,
) -> Vec<FeatureDivergence> {
    let mut ws_by_id: BTreeMap<UnitIdentity<'_>, Vec<Vec<String>>> = BTreeMap::new();
    for unit in workspace_units {
        ws_by_id
            .entry((
                unit.pkg_id.as_str(),
                unit.target_kind.as_slice(),
                unit.target_name.as_str(),
                unit.mode.as_str(),
                unit.platform.as_deref(),
            ))
            .or_default()
            .push(unit.features.clone());
    }
    let mut divergences = Vec::new();
    for unit in scoped_units {
        if !workspace_units.contains(unit) {
            let key = (
                unit.pkg_id.as_str(),
                unit.target_kind.as_slice(),
                unit.target_name.as_str(),
                unit.mode.as_str(),
                unit.platform.as_deref(),
            );
            divergences.push(FeatureDivergence {
                pkg_id: unit.pkg_id.clone(),
                target_name: unit.target_name.clone(),
                scoped_features: unit.features.clone(),
                workspace_features: ws_by_id.get(&key).cloned().unwrap_or_default(),
            });
        }
    }
    divergences
}

/// Extracts workspace package name from a Cargo v2/v3 `pkg_id` (e.g.
/// `path+file:///.../crates/goodfetch-collie#0.0.0` or
/// `path+file:///.../crates/goodfetch-collie#goodfetch-collie@0.0.0`).
fn workspace_pkg_name<'a>(pkg_id: &str, workspace_crates: &'a BTreeSet<String>) -> Option<&'a str> {
    if !pkg_id.starts_with("path+") {
        return None;
    }
    let (prefix, fragment) = pkg_id.split_once('#')?;
    let candidate = if let Some((name, _ver)) = fragment.split_once('@') {
        name
    } else {
        prefix.rsplit('/').next()?
    };
    workspace_crates.get(candidate).map(String::as_str)
}

/// Computes candidate `<workspace-crate>/<feature>` flags when every divergent
/// unit belongs to a workspace crate whose `--workspace` feature set is a
/// strict superset of the scoped feature set.
fn candidate_unified_features(
    divergences: &[FeatureDivergence],
    workspace_crates: &BTreeSet<String>,
) -> Option<Vec<String>> {
    let mut features = BTreeSet::new();
    for div in divergences {
        let pkg_name = workspace_pkg_name(&div.pkg_id, workspace_crates)?;
        let scoped: BTreeSet<&str> = div.scoped_features.iter().map(String::as_str).collect();
        let ws_union: BTreeSet<&str> = div
            .workspace_features
            .iter()
            .flatten()
            .map(String::as_str)
            .collect();
        let mut added_any = false;
        for feat in ws_union {
            if !scoped.contains(feat) {
                features.insert(format!("{pkg_name}/{feat}"));
                added_any = true;
            }
        }
        if !added_any {
            return None;
        }
    }
    (!features.is_empty()).then(|| features.into_iter().collect())
}

/// Verifies via `cargo -Z unstable-options --unit-graph` that invoking `cargo`
/// with `base_args` scoped to `-p <crates>` produces zero feature-hash
/// divergences relative to `--workspace`.
///
/// When divergences stem solely from omitted workspace crates with optional
/// features (such as `goodfetch-collie/test-util`), attempts unification via
/// `--features <crate/feature,...>` and re-verifies 100% zero-diff parity
/// before accepting; otherwise returns [`UnitGraphParity::Diverged`] so callers
/// fail closed to `--workspace`.
pub(crate) fn verify_unit_graph_parity(
    cargo: &OsStr,
    root: &Path,
    base_args: &[&str],
    crates: &BTreeSet<String>,
    workspace_crates: &BTreeSet<String>,
) -> Result<UnitGraphParity> {
    if crates.is_empty() {
        return Ok(UnitGraphParity::Matched {
            extra_features: Vec::new(),
        });
    }
    let locked = root.join("Cargo.lock").is_file();

    let mut ws_args: Vec<String> = base_args.iter().map(|s| (*s).to_owned()).collect();
    if locked && !ws_args.iter().any(|arg| arg == "--locked") {
        ws_args.push("--locked".to_owned());
    }
    ws_args.push("--workspace".to_owned());

    let mut scoped_args: Vec<String> = base_args.iter().map(|s| (*s).to_owned()).collect();
    if locked && !scoped_args.iter().any(|arg| arg == "--locked") {
        scoped_args.push("--locked".to_owned());
    }
    for name in crates {
        scoped_args.push("-p".to_owned());
        scoped_args.push(name.clone());
    }

    let ws_units = read_unit_graph(cargo, root, &ws_args)?;
    let scoped_units = read_unit_graph(cargo, root, &scoped_args)?;
    let divergences = diff_unit_graphs(&ws_units, &scoped_units);
    if divergences.is_empty() {
        return Ok(UnitGraphParity::Matched {
            extra_features: Vec::new(),
        });
    }

    if let Some(candidate) = candidate_unified_features(&divergences, workspace_crates) {
        let mut unified_args = scoped_args;
        unified_args.push("--features".to_owned());
        unified_args.push(candidate.join(","));
        if let Ok(unified_units) = read_unit_graph(cargo, root, &unified_args)
            && diff_unit_graphs(&ws_units, &unified_units).is_empty()
        {
            return Ok(UnitGraphParity::Matched {
                extra_features: candidate,
            });
        }
    }

    Ok(UnitGraphParity::Diverged { divergences })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use rstest::rstest;

    use super::{CompileScope, ScopeEvidence, UnitGraphParity, classify, verify_unit_graph_parity};
    use crate::affected::RepoPath;
    use crate::affected::workspace::{Crate, Ecosystem, Kennel, Package, Workspace};

    fn names(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn paths(items: &[&str]) -> Vec<RepoPath> {
        items.iter().map(|s| RepoPath::new(*s)).collect()
    }

    fn crate_entry(name: &str, folder: &str, dependencies: &[&str]) -> Crate {
        Crate {
            name: name.to_owned(),
            folder: RepoPath::new(folder),
            dependencies: names(dependencies),
            built_from: names(dependencies),
            benches: BTreeSet::new(),
            examples: BTreeSet::new(),
            executable: false,
            proc_macro: false,
            build_scripts: BTreeSet::new(),
            runs: BTreeSet::new(),
            reads: BTreeSet::new(),
        }
    }

    fn workspace_fixture() -> Workspace {
        let mut protocol = crate_entry("goodfetch-protocol", "crates/goodfetch-protocol", &[]);
        protocol.benches = names(&["wire"]);

        let engine = crate_entry(
            "goodfetch-engine",
            "crates/goodfetch-engine",
            &["goodfetch-protocol"],
        );
        let collie = crate_entry(
            "goodfetch-collie",
            "crates/goodfetch-collie",
            &["goodfetch-engine", "goodfetch-protocol"],
        );
        let mut foxhound = crate_entry(
            "goodfetch-foxhound",
            "crates/foxhound/goodfetch-foxhound",
            &["goodfetch-collie", "goodfetch-crawl"],
        );
        foxhound.examples = names(&["compat-writer"]);

        let crawl = crate_entry(
            "goodfetch-crawl",
            "crates/foxhound/goodfetch-crawl",
            &["goodfetch-protocol"],
        );
        let leaf_no_bench = crate_entry("xtask", "xtask", &[]);

        let mut proc_macro_crate = crate_entry(
            "goodfetch-macros",
            "crates/goodfetch-macros",
            &["goodfetch-protocol"],
        );
        proc_macro_crate.proc_macro = true;

        let hack = crate_entry(
            "goodfetch-workspace-hack",
            "crates/goodfetch-workspace-hack",
            &[],
        );
        let dev_hack = crate_entry(
            "goodfetch-dev-workspace-hack",
            "crates/goodfetch-dev-workspace-hack",
            &[],
        );

        let mut custom_build_crate =
            crate_entry("goodfetch-custom", "crates/goodfetch-custom", &[]);
        custom_build_crate
            .build_scripts
            .insert(RepoPath::new("crates/goodfetch-custom/custom_build.rs"));

        Workspace {
            crates: vec![
                protocol,
                engine,
                collie,
                foxhound,
                crawl,
                leaf_no_bench,
                proc_macro_crate,
                hack,
                dev_hack,
                custom_build_crate,
            ],
            packages: vec![Package {
                ecosystem: Ecosystem::TypeScript,
                name: "@goodfetch/collie".to_owned(),
                folder: RepoPath::new("sdks/typescript/collie"),
                dependencies: BTreeSet::new(),
                runtime_dependencies: BTreeSet::new(),
                runs: BTreeSet::new(),
                loaded_by_every_run: false,
            }],
            visual_tests: Vec::new(),
            models: Vec::new(),
            miri_crates: BTreeSet::new(),
            loom_crates: BTreeSet::new(),
            kennel: Kennel {
                dependencies: names(&["goodfetch-protocol"]),
                runs: BTreeSet::new(),
            },
        }
    }

    #[rstest]
    #[case::root_cargo_toml("Cargo.toml")]
    #[case::member_cargo_toml("crates/foxhound/goodfetch-crawl/Cargo.toml")]
    #[case::kennel_cargo_toml("kennel/Cargo.toml")]
    #[case::cargo_lock("Cargo.lock")]
    #[case::kennel_cargo_lock("kennel/Cargo.lock")]
    #[case::cargo_config(".cargo/config.toml")]
    #[case::rust_toolchain("rust-toolchain.toml")]
    #[case::clippy_toml("clippy.toml")]
    #[case::dot_clippy_toml(".clippy.toml")]
    #[case::deny_toml("deny.toml")]
    #[case::justfile("justfile")]
    #[case::ci_just_lint("ci/just/lint.just")]
    #[case::ci_just_test("ci/just/test.just")]
    #[case::ci_cross_compile("ci/cross-compile.sh")]
    #[case::ci_lint("ci/lint.sh")]
    #[case::ci_clippy_excluded("ci/clippy-excluded.sh")]
    #[case::ci_gate_build_env("ci/gate-build-env.sh")]
    #[case::ci_musl("ci/musl/toolchain.sh")]
    #[case::ci_windows("ci/windows/Containerfile")]
    #[case::ci_container("ci/container.sh")]
    #[case::ci_compiler_cache("ci/compiler-cache.sh")]
    #[case::vendor_reqwest("vendor/reqwest/src/lib.rs")]
    #[case::workspace_hack("crates/goodfetch-workspace-hack/src/lib.rs")]
    #[case::dev_workspace_hack("crates/goodfetch-dev-workspace-hack/src/lib.rs")]
    #[case::synthetic_proc_macro("crates/goodfetch-macros/src/lib.rs")]
    #[case::build_rs("crates/foxhound/goodfetch-crawl/build.rs")]
    #[case::custom_build_script("crates/goodfetch-custom/custom_build.rs")]
    #[case::unowned_non_docs_script("scripts/setup.sh")]
    #[case::unowned_workflow(".github/workflows/release-suite.yml")]
    fn mandatory_global_triggers_fail_closed_to_workspace(#[case] changed: &str) {
        let ws = workspace_fixture();
        let scope = classify(&ws, &paths(&[changed]), &ScopeEvidence::default());
        assert!(
            matches!(scope, CompileScope::Workspace { .. }),
            "expected Workspace for `{changed}`, got {scope:?}"
        );
    }

    #[test]
    fn leaf_xtask_test_edit_scopes_strictly_to_xtask_without_benches_or_exclusive_checks() {
        let ws = workspace_fixture();
        let scope = classify(
            &ws,
            &paths(&["xtask/tests/it/cross_compile.rs"]),
            &ScopeEvidence::default(),
        );
        assert_eq!(
            scope,
            CompileScope::Crates {
                crates: names(&["xtask"]),
                include_benches_examples: false,
                run_clippy_excluded: false,
                run_codegen: false,
                run_compat: false,
            }
        );
    }

    #[test]
    fn crawl_edit_expands_reverse_dependants_and_triggers_compat_and_benches_examples() {
        let ws = workspace_fixture();
        let scope = classify(
            &ws,
            &paths(&["crates/foxhound/goodfetch-crawl/src/lib.rs"]),
            &ScopeEvidence::default(),
        );
        assert_eq!(
            scope,
            CompileScope::Crates {
                crates: names(&["goodfetch-crawl", "goodfetch-foxhound"]),
                include_benches_examples: true,
                run_clippy_excluded: false,
                run_codegen: false,
                run_compat: true,
            }
        );
    }

    #[test]
    fn protocol_edit_triggers_proc_macro_fail_closed_when_proc_macro_depends_on_it() {
        let ws = workspace_fixture();
        // `goodfetch-macros` depends on `goodfetch-protocol`, so changing
        // `goodfetch-protocol` reaches a `proc-macro` crate and fails closed.
        let scope = classify(
            &ws,
            &paths(&["crates/goodfetch-protocol/src/lib.rs"]),
            &ScopeEvidence::default(),
        );
        assert!(
            matches!(&scope, CompileScope::Workspace { reason } if reason.contains("proc-macro")),
            "expected Workspace via proc-macro reverse dependant, got {scope:?}"
        );
    }

    #[test]
    fn protocol_edit_without_proc_macro_triggers_clippy_excluded_codegen_and_compat() {
        let mut ws = workspace_fixture();
        ws.crates.retain(|c| !c.proc_macro);
        let scope = classify(
            &ws,
            &paths(&["crates/goodfetch-protocol/src/catalog.rs"]),
            &ScopeEvidence::default(),
        );
        assert_eq!(
            scope,
            CompileScope::Crates {
                crates: names(&[
                    "goodfetch-protocol",
                    "goodfetch-engine",
                    "goodfetch-collie",
                    "goodfetch-crawl",
                    "goodfetch-foxhound",
                ]),
                include_benches_examples: true,
                run_clippy_excluded: true,
                run_codegen: true,
                run_compat: true,
            }
        );
    }

    #[test]
    fn kennel_and_connection_library_trigger_clippy_excluded() {
        let ws = workspace_fixture();
        let kennel_scope = classify(
            &ws,
            &paths(&["kennel/crates/kennel-core/src/lib.rs"]),
            &ScopeEvidence::default(),
        );
        assert_eq!(
            kennel_scope,
            CompileScope::Crates {
                crates: BTreeSet::new(),
                include_benches_examples: false,
                run_clippy_excluded: true,
                run_codegen: false,
                run_compat: false,
            }
        );

        let conn_lib_scope = classify(
            &ws,
            &paths(&[
                "crates/foxhound/goodfetch-foxhound/tests/libraries/connection-library/src/lib.rs",
            ]),
            &ScopeEvidence::default(),
        );
        assert_eq!(
            conn_lib_scope,
            CompileScope::Crates {
                crates: names(&["goodfetch-foxhound"]),
                include_benches_examples: true,
                run_clippy_excluded: true,
                run_codegen: false,
                run_compat: true,
            }
        );
    }

    #[test]
    fn compat_corpus_edit_triggers_run_compat() {
        let ws = workspace_fixture();
        let scope = classify(
            &ws,
            &paths(&["compat/audit-log/head/format.json"]),
            &ScopeEvidence::default(),
        );
        assert_eq!(
            scope,
            CompileScope::Crates {
                crates: BTreeSet::new(),
                include_benches_examples: false,
                run_clippy_excluded: false,
                run_codegen: false,
                run_compat: true,
            }
        );
    }

    #[test]
    fn unbounded_or_outside_crate_evidence_fails_closed() {
        let ws = workspace_fixture();
        let unbounded = ScopeEvidence {
            readers: BTreeMap::new(),
            unbounded_reason: Some("missing dep-info under target".to_owned()),
        };
        assert!(matches!(
            classify(&ws, &paths(&["xtask/tests/it/foo.rs"]), &unbounded),
            CompileScope::Workspace { .. }
        ));

        let outside = ScopeEvidence {
            readers: BTreeMap::from([(":unowned".to_owned(), "names docs/guide.md".to_owned())]),
            unbounded_reason: None,
        };
        assert!(matches!(
            classify(&ws, &paths(&["docs/guide.md"]), &outside),
            CompileScope::Workspace { .. }
        ));
    }

    #[test]
    fn dep_info_or_literal_reader_crate_joins_scoped_crates_and_reverse_dependants() {
        let ws = workspace_fixture();
        let evidence = ScopeEvidence {
            readers: BTreeMap::from([(
                "goodfetch-crawl".to_owned(),
                "its build read docs/guide.md".to_owned(),
            )]),
            unbounded_reason: None,
        };
        let scope = classify(&ws, &paths(&["docs/guide.md"]), &evidence);
        assert_eq!(
            scope,
            CompileScope::Crates {
                crates: names(&["goodfetch-crawl", "goodfetch-foxhound"]),
                include_benches_examples: true,
                run_clippy_excluded: false,
                run_codegen: false,
                run_compat: true,
            }
        );
    }

    #[test]
    fn unit_graph_parity_matches_goodfetch_crawl_and_fails_closed_on_reqwest_divergence() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask manifest dir has repo root parent");
        let cargo_os = std::ffi::OsStr::new("cargo");
        let workspace_crates = crate::affected::WorkspaceMembers::read(cargo_os, root)
            .expect("read workspace members")
            .crate_names();

        // 1. Leaf crate `goodfetch-crawl` matches `--workspace` with zero diffs.
        let crawl_only = names(&["goodfetch-crawl"]);
        let parity = verify_unit_graph_parity(
            cargo_os,
            root,
            &["check", "--all-targets"],
            &crawl_only,
            &workspace_crates,
        )
        .expect("unit-graph parity for goodfetch-crawl");
        assert_eq!(
            parity,
            UnitGraphParity::Matched {
                extra_features: Vec::new()
            },
            "expected zero-diff unit-graph parity for goodfetch-crawl"
        );

        // 2. Reverse-dependant closure of `goodfetch-crawl` dynamically unifies
        // workspace-member optional features (`goodfetch-collie/*`) and re-verifies 0-diff parity.
        let crawl_closure = names(&[
            "goodfetch-bench",
            "goodfetch-crawl",
            "goodfetch-foxhound",
            "goodfetch-foxhound-compile-fail",
            "goodfetch-partitioned-crawl",
        ]);
        let closure_parity = verify_unit_graph_parity(
            cargo_os,
            root,
            &["check", "--all-targets"],
            &crawl_closure,
            &workspace_crates,
        )
        .expect("unit-graph parity for goodfetch-crawl closure");
        match closure_parity {
            UnitGraphParity::Matched { extra_features } => {
                assert!(
                    extra_features
                        .iter()
                        .all(|f| f.starts_with("goodfetch-collie/")),
                    "expected only workspace-member extra features, got {extra_features:?}"
                );
            }
            UnitGraphParity::Diverged { divergences } => {
                panic!(
                    "expected exact parity after dynamic feature unification, got {divergences:?}"
                );
            }
        }

        // 3. `-p xtask` diverges on non-workspace `reqwest` (excluded from
        // goodfetch-dev-workspace-hack), proving fail-closed detection.
        let xtask_only = names(&["xtask"]);
        let xtask_parity = verify_unit_graph_parity(
            cargo_os,
            root,
            &["check", "--all-targets"],
            &xtask_only,
            &workspace_crates,
        )
        .expect("unit-graph parity for xtask");
        match xtask_parity {
            UnitGraphParity::Diverged { divergences } => {
                assert!(
                    divergences.iter().any(|d| d.pkg_id.contains("reqwest")),
                    "expected reqwest divergence for `-p xtask`, got {divergences:?}"
                );
            }
            UnitGraphParity::Matched { .. } => {
                // If hakari ever starts unifying reqwest, exact parity is also valid.
            }
        }
    }

    #[test]
    fn collie_client_and_its_transitive_deps_trigger_clippy_excluded() {
        let mut ws = workspace_fixture();
        ws.crates.push(crate_entry(
            "goodfetch-encoding",
            "crates/goodfetch-encoding",
            &[],
        ));
        ws.crates.push(crate_entry(
            "goodfetch-collie-client",
            "crates/goodfetch-collie-client",
            &["goodfetch-encoding"],
        ));

        let direct = classify(
            &ws,
            &paths(&["crates/goodfetch-collie-client/src/lib.rs"]),
            &ScopeEvidence::default(),
        );
        assert_eq!(
            direct,
            CompileScope::Crates {
                crates: names(&["goodfetch-collie-client"]),
                include_benches_examples: false,
                run_clippy_excluded: true,
                run_codegen: false,
                run_compat: false,
            }
        );

        let transitive = classify(
            &ws,
            &paths(&["crates/goodfetch-encoding/src/lib.rs"]),
            &ScopeEvidence::default(),
        );
        assert_eq!(
            transitive,
            CompileScope::Crates {
                crates: names(&["goodfetch-collie-client", "goodfetch-encoding"]),
                include_benches_examples: false,
                run_clippy_excluded: true,
                run_codegen: false,
                run_compat: false,
            }
        );
    }

    #[test]
    fn unit_graph_parity_covers_clippy_all_features_test_no_run_and_cross_targets() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask manifest dir has repo root parent");
        let cargo_os = std::ffi::OsStr::new("cargo");
        let workspace_crates = crate::affected::WorkspaceMembers::read(cargo_os, root)
            .expect("read workspace members")
            .crate_names();

        let crawl_only = names(&["goodfetch-crawl"]);
        let crawl_closure = names(&[
            "goodfetch-bench",
            "goodfetch-crawl",
            "goodfetch-foxhound",
            "goodfetch-foxhound-compile-fail",
            "goodfetch-partitioned-crawl",
        ]);
        let xtask_only = names(&["xtask"]);

        // 1. `clippy --all-targets --all-features` and `test --no-run` must succeed cleanly
        // (returning `Ok(Matched | Diverged)`, never `Err`) on leaf, closure, and xtask.
        for cargo_args in [
            &["clippy", "--all-targets", "--all-features"][..],
            &["test", "--no-run"][..],
            &[
                "check",
                "--target",
                "x86_64-unknown-linux-musl",
                "--all-targets",
            ][..],
            &[
                "check",
                "--target",
                "x86_64-pc-windows-msvc",
                "--all-targets",
            ][..],
        ] {
            for (label, set) in [
                ("goodfetch-crawl", &crawl_only),
                ("crawl_closure", &crawl_closure),
                ("xtask", &xtask_only),
            ] {
                let res =
                    verify_unit_graph_parity(cargo_os, root, cargo_args, set, &workspace_crates);
                assert!(
                    res.is_ok(),
                    "unit-graph parity errored for `{}` on `{label}`: {:?}",
                    cargo_args.join(" "),
                    res.err()
                );
            }
        }
    }
}
