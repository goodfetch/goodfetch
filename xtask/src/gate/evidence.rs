//! The evidence of what each workspace member actually read, checked apart
//! from `xtask affected`'s member graph before the incremental gate reuses
//! a member's result (ADR 0135): a member reruns when the evidence shows a
//! changed file among its inputs, and when its evidence is missing or
//! unreadable (fail closed).
//! - **Rust**: Cargo's dep-info (`target/<profile>/deps/*.d`), which lists
//!   every source file and `include_str!` or `include_bytes!` target of a
//!   crate's last build, and its build scripts' `rerun-if-changed` paths.
//! - **TypeScript**: Vitest's `--changed` and Playwright's `--only-changed`
//!   listings since the head, which follow each test's own module graph.
//! - **Every member**: a string literal naming a changed file that no member
//!   owns, such as a test reading `TESTING.md` at run time
//!   (`affected::literal_readers`, which the selection reads too).
//!
//! Python's imports are read into the selection itself (`xtask affected`).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result};

use super::plan::{UNOWNED, short};
use crate::affected::{Kind, RepoPath, WorkspaceMembers};
use crate::child_cargo::dep_info_paths;
use crate::metadata;
use crate::runners::Runner;
use crate::runners::listing::{self, Listed, Location};

/// What each crate's last build read, by crate, as repository paths.
pub(crate) struct RustInputs {
    /// What its library, executables, benchmarks and examples read, and
    /// its build script's `rerun-if-changed` paths: a change to one reaches
    /// the crate's dependants, as a change to its own files does.
    by_crate: BTreeMap<String, BTreeSet<String>>,
    /// What its integration tests, its `test` targets, alone read: a change
    /// to one reaches the crate's tests alone (#2238).
    by_tests: BTreeMap<String, BTreeSet<String>>,
    /// What each individual target `(crate_name, dep_info_name)` read from
    /// Cargo's dep-info (`target/<profile>/deps/<dep_info_name>-<hash>.d`).
    by_target: BTreeMap<(String, String), BTreeSet<String>>,
    /// Each crate's targets that a test build compiles (its library, its
    /// executables and its `tests/` targets), by their dep-info name.
    test_targets: BTreeMap<String, BTreeSet<String>>,
    /// Each crate's targets that have dep-info.
    seen: BTreeMap<String, BTreeSet<String>>,
    /// Where the dep-info was read, for the log.
    target: PathBuf,
}

/// The target kinds a crate's test build compiles.
const TESTED_KINDS: [&str; 7] = [
    "lib",
    "rlib",
    "dylib",
    "cdylib",
    "proc-macro",
    "bin",
    "test",
];

/// Each crate's `test` targets, by their dep-info name, when no other
/// target of the crate shares it, as a library's test build shares its
/// library's: what one of them alone read reaches the crate's tests.
fn integration_tests(packages: &[metadata::Package]) -> BTreeMap<String, BTreeSet<String>> {
    let name = |target: &metadata::Target| target.name.replace('-', "_");
    packages
        .iter()
        .map(|package| {
            let others: BTreeSet<String> = package
                .targets
                .iter()
                .filter(|target| target.kind.iter().any(|kind| kind != "test"))
                .map(name)
                .collect();
            let tests = package
                .targets
                .iter()
                .filter(|target| target.kind.iter().all(|kind| kind == "test"))
                .map(name)
                .filter(|test| !others.contains(test))
                .collect();
            (package.name.clone(), tests)
        })
        .collect()
}

fn collect_test_targets(packages: &[metadata::Package]) -> BTreeMap<String, BTreeSet<String>> {
    packages
        .iter()
        .map(|package| {
            let names = package
                .targets
                .iter()
                // A target that needs a feature builds only with it, so
                // its absence shows nothing.
                .filter(|target| {
                    target.required_features.is_empty()
                        && target
                            .kind
                            .iter()
                            .any(|kind| TESTED_KINDS.contains(&kind.as_str()))
                })
                .map(|target| target.name.replace('-', "_"))
                .collect();
            (package.name.clone(), names)
        })
        .collect()
}

/// Reads the dep-info and build-script outputs of every profile's build
/// under `target`, and the test targets `cargo metadata` lists.
pub(crate) fn rust_inputs(
    root: &Path,
    cargo: &OsStr,
    target: &Path,
    members: &WorkspaceMembers,
) -> Result<RustInputs> {
    let owned_packages;
    let packages = if members.cargo_packages().is_empty() {
        owned_packages = metadata::packages(cargo, root)?;
        owned_packages.as_slice()
    } else {
        members.cargo_packages()
    };
    let integration_tests = integration_tests(packages);
    let test_targets = collect_test_targets(packages);
    let mut seen: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let root = crate::tree::strip_verbatim_prefix(
        std::fs::canonicalize(root).with_context(|| format!("resolving {}", root.display()))?,
    );
    let crates: BTreeSet<String> = members
        .all()
        .filter(|(_, kind)| *kind == Kind::Crate)
        .map(|(name, _)| name)
        .collect();
    let mut by_crate: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut by_tests: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut by_target: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for profile in folders(target)? {
        for file in files(&profile.join("deps"))? {
            if file.extension() != Some(OsStr::new("d")) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let paths: Vec<String> = dep_info_paths(&text)
                .into_iter()
                .filter_map(|path| repository_path(&root, Path::new(&path)))
                .filter(|path| !RepoPath::new(path.as_str()).is_in("target"))
                .collect();
            let owner = paths
                .iter()
                .filter(|path| Path::new(path).extension() == Some(OsStr::new("rs")))
                .find_map(|path| members.owner(path).filter(|owner| crates.contains(owner)));
            if let Some(owner) = owner {
                let stem = file.file_stem().and_then(OsStr::to_str).unwrap_or_default();
                let name = stem.rsplit_once('-').map_or(stem, |(name, _hash)| name);
                seen.entry(owner.clone())
                    .or_default()
                    .insert(name.to_owned());
                by_target
                    .entry((owner.clone(), name.to_owned()))
                    .or_default()
                    .extend(paths.iter().cloned());
                let tests_alone = integration_tests
                    .get(&owner)
                    .is_some_and(|tests| tests.contains(name));
                let read = if tests_alone {
                    &mut by_tests
                } else {
                    &mut by_crate
                };
                read.entry(owner).or_default().extend(paths);
            }
        }
        for folder in folders(&profile.join("build"))? {
            let Some(name) = folder.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            let Some((krate, _hash)) = name.rsplit_once('-') else {
                continue;
            };
            let Some(crate_folder) = members.folder(krate) else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(folder.join("output")) else {
                continue;
            };
            for line in text.lines() {
                let value = line
                    .strip_prefix("cargo::rerun-if-changed=")
                    .or_else(|| line.strip_prefix("cargo:rerun-if-changed="));
                if let Some(value) = value {
                    let path = root.join(&crate_folder).join(value);
                    if let Some(path) = repository_path(&root, &path) {
                        by_crate.entry(krate.to_owned()).or_default().insert(path);
                    }
                }
            }
        }
    }
    Ok(RustInputs {
        by_crate,
        by_tests,
        by_target,
        test_targets,
        seen,
        target: target.to_path_buf(),
    })
}

/// Why the evidence reaches a crate, and how far.
pub(crate) struct Read {
    pub(crate) why: String,
    /// Whether only its integration tests read the change: it reaches the
    /// crate's tests, and none of its dependants (#2238).
    pub(crate) tests_alone: bool,
    /// True when the crate had missing Cargo dep-info rather than a concrete
    /// file-read hit, so compile/lint scoping must fail closed to `--workspace`.
    pub(crate) missing_dep_info: bool,
}

impl RustInputs {
    /// Repository paths read by `krate`'s library, binaries, benchmarks,
    /// examples, and build scripts (from Cargo dep-info).
    pub(crate) fn crate_inputs(&self, krate: &str) -> Option<&BTreeSet<String>> {
        self.by_crate.get(krate)
    }

    #[cfg(test)]
    pub(super) fn from_crate_inputs(by_crate: BTreeMap<String, BTreeSet<String>>) -> Self {
        Self {
            by_crate,
            by_tests: BTreeMap::new(),
            by_target: BTreeMap::new(),
            test_targets: BTreeMap::new(),
            seen: BTreeMap::new(),
            target: PathBuf::new(),
        }
    }

    /// Repository paths read solely by `krate`'s integration `test` targets.
    pub(crate) fn test_inputs(&self, krate: &str) -> Option<&BTreeSet<String>> {
        self.by_tests.get(krate)
    }

    /// Repository paths read by a specific Cargo target (`dep_info_name`, e.g.
    /// `"it_gate"` or `"xtask"`) of `krate`.
    pub(crate) fn target_inputs(
        &self,
        krate: &str,
        dep_info_name: &str,
    ) -> Option<&BTreeSet<String>> {
        self.by_target
            .get(&(krate.to_owned(), dep_info_name.to_owned()))
    }

    /// Returns a fail-closed reason when `krate` lacks Cargo dep-info for any
    /// target in `required_dep_info_names`.
    pub(crate) fn missing_targets_reason(
        &self,
        krate: &str,
        required_dep_info_names: &[String],
    ) -> Option<String> {
        let seen = self.seen.get(krate);
        if seen.is_none()
            && !self.by_crate.contains_key(krate)
            && !self.by_tests.contains_key(krate)
        {
            return Some(format!(
                "no dep-info of its build under {}, so nothing shows what it read",
                self.target.display()
            ));
        }
        for target in required_dep_info_names {
            if seen.is_none_or(|targets| !targets.contains(target)) {
                return Some(format!(
                    "no dep-info of its test target `{target}` under {}, so nothing shows what it read",
                    self.target.display()
                ));
            }
        }
        None
    }

    /// Each crate a changed path reaches through what its build read, and
    /// each crate with no dep-info, which reruns with its dependants.
    pub(crate) fn reached(
        &self,
        members: &WorkspaceMembers,
        changed: &BTreeSet<String>,
    ) -> BTreeMap<String, Read> {
        let mut reached = BTreeMap::new();
        let with_dependants = |why: String, missing_dep_info: bool| Read {
            why,
            tests_alone: false,
            missing_dep_info,
        };
        for (krate, _) in members.all().filter(|(_, kind)| *kind == Kind::Crate) {
            let built = self.by_crate.get(&krate);
            let tested = self.by_tests.get(&krate);
            if built.is_none() && tested.is_none() {
                reached.insert(
                    krate,
                    with_dependants(
                        format!(
                            "no dep-info of its build under {}, so nothing shows what it read",
                            self.target.display()
                        ),
                        true,
                    ),
                );
                continue;
            }
            let seen = self.seen.get(&krate);
            let missing = self.test_targets.get(&krate).and_then(|targets| {
                targets
                    .iter()
                    .find(|target| seen.is_none_or(|seen| !seen.contains(*target)))
            });
            if let Some(missing) = missing {
                reached.insert(
                    krate,
                    with_dependants(
                        format!(
                            "no dep-info of its test target `{missing}` under {}, so nothing shows what it read",
                            self.target.display()
                        ),
                        true,
                    ),
                );
            } else if let Some(path) = first_changed(built, changed) {
                reached.insert(
                    krate,
                    with_dependants(format!("its build read {path}"), false),
                );
            } else if let Some(path) = first_changed(tested, changed) {
                reached.insert(
                    krate,
                    Read {
                        why: format!("its integration tests read {path}"),
                        tests_alone: true,
                        missing_dep_info: false,
                    },
                );
            }
        }
        reached
    }
}

/// The first of `inputs` that `changed` holds.
fn first_changed<'a>(
    inputs: Option<&'a BTreeSet<String>>,
    changed: &BTreeSet<String>,
) -> Option<&'a String> {
    inputs?.iter().find(|input| changed.contains(*input))
}

/// `path`, absolute or relative to `root`, as a `/`-separated repository
/// path, with `.` and `..` resolved; `None` outside the repository.
fn repository_path(root: &Path, path: &Path) -> Option<String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let relative = crate::tree::strip_normalized_prefix(root, &absolute)?;
    let mut parts: Vec<String> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?.to_owned()),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn folders(folder: &Path) -> Result<Vec<PathBuf>> {
    Ok(entries(folder)?
        .into_iter()
        .filter(|path| path.is_dir())
        .collect())
}

fn files(folder: &Path) -> Result<Vec<PathBuf>> {
    Ok(entries(folder)?
        .into_iter()
        .filter(|path| path.is_file())
        .collect())
}

fn entries(folder: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", folder.display())),
    };
    let mut paths = Vec::new();
    for entry in entries {
        paths.push(
            entry
                .with_context(|| format!("reading {}", folder.display()))?
                .path(),
        );
    }
    paths.sort();
    Ok(paths)
}

/// The members whose tests Vitest's `--changed` and Playwright's
/// `--only-changed` list since `origin`, each with the test; when a listing
/// fails, every pnpm member and the unowned tests, with the failure.
pub(crate) fn listed_since(
    root: &Path,
    cargo: &OsStr,
    origin: &str,
    members: &WorkspaceMembers,
) -> BTreeMap<String, String> {
    match try_listed_since(root, cargo, origin, members) {
        Ok(reached) => reached,
        Err(error) => members
            .all()
            .filter(|(_, kind)| *kind == Kind::TypeScript)
            .map(|(name, _)| name)
            .chain([UNOWNED.to_owned()])
            .map(|member| {
                (
                    member,
                    format!(
                        "the runners' listing since {} failed, so nothing shows what its tests read ({error:#})",
                        short(origin)
                    ),
                )
            })
            .collect(),
    }
}

fn try_listed_since(
    root: &Path,
    cargo: &OsStr,
    origin: &str,
    members: &WorkspaceMembers,
) -> Result<BTreeMap<String, String>> {
    let canonical = crate::tree::strip_verbatim_prefix(
        std::fs::canonicalize(root).with_context(|| format!("resolving {}", root.display()))?,
    );
    let cache = listing::probe_cache(&canonical);
    let runners = [Runner::Vitest, Runner::Playwright];
    let outputs: Vec<(Runner, Result<Vec<u8>>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = runners
            .into_iter()
            .map(|runner| {
                let canonical = &canonical;
                let cache = cache.as_ref();
                scope.spawn(move || {
                    let options = listing::ListingOptions {
                        changed_since: Some(origin),
                        ..listing::ListingOptions::default()
                    };
                    (
                        runner,
                        listing::output_with_cache(cache, runner, canonical, cargo, &options),
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("invariant: listing worker thread panicked"))
            .collect()
    });
    let mut reached = BTreeMap::new();
    for (runner, result) in outputs {
        let output = result?;
        for Listed { test, location, .. } in listing::parse(runner, &canonical, &output)? {
            let member = match &location {
                Location::File {
                    path: Some(file), ..
                } => members.owner(file).unwrap_or_else(|| UNOWNED.to_owned()),
                Location::File { path: None, .. } | Location::Target { .. } => UNOWNED.to_owned(),
            };
            reached.entry(member).or_insert_with(|| {
                format!(
                    "{} lists its test `{test}` among those the change since {} reaches",
                    runner.name(),
                    short(origin)
                )
            });
        }
    }
    Ok(reached)
}

/// The test files no member owns, by the runners' file patterns: each
/// part reruns them, since no member's result covers them (the review's
/// F3).
pub(crate) fn unowned_tests(root: &Path, members: &WorkspaceMembers) -> Result<Vec<String>> {
    let text = crate::git::text(root, &["ls-files", "-z"])?;
    Ok(text
        .split('\0')
        .filter(|path| is_test_file(path))
        .filter(|path| members.owner(path).is_none())
        .map(str::to_owned)
        .collect())
}

/// Whether the path is a test file of Vitest, Playwright or pytest, outside
/// the fixtures, the proofs and the R&D archive.
fn is_test_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or_default();
    let script = [
        ".spec.ts",
        ".spec.tsx",
        ".test.ts",
        ".test.tsx",
        ".test.mts",
        ".test.js",
        ".test.mjs",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix));
    let stem = Path::new(name)
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let python = Path::new(name).extension() == Some(OsStr::new("py"))
        && (stem.starts_with("test_") || stem.ends_with("_test"));
    let excluded = path.contains("/fixtures/")
        || path.contains("node_modules/")
        || ["rnd", "ci/proofs"]
            .iter()
            .any(|folder| RepoPath::new(path).is_in(folder));
    (script || python) && !excluded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_read_from_the_repository_root() {
        let root = Path::new("/r");

        assert_eq!(
            repository_path(root, Path::new("crates/a/../../TESTING.md")).as_deref(),
            Some("TESTING.md")
        );
        assert_eq!(repository_path(root, Path::new("/elsewhere/x.rs")), None);
        assert_eq!(repository_path(root, Path::new("../x.rs")), None);
    }

    #[test]
    fn test_files_are_known_by_the_runners_patterns_outside_fixtures() {
        assert!(is_test_file("website/tests/pages.spec.ts"));
        assert!(is_test_file("sdks/python/x/tests/test_results.py"));
        assert!(!is_test_file(
            "xtask/tests/it/fixtures/stress/web/changed.test.ts"
        ));
        assert!(!is_test_file("ci/proofs/oxlint/a.test.ts"));
        assert!(!is_test_file("website/src/theme.tsx"));
    }
}
