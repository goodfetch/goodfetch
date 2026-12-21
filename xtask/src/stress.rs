//! The stress run before merge (ADR 0064; TESTING.md, Before merge).
//! - **select**: each runner's tests at the head that are new (absent from
//!   the base's listing, so a renamed test too) or changed (their file
//!   changed, plus what Vitest's `--changed` and Playwright's
//!   `--only-changed` reach) run 20 times; a test the change takes off the
//!   quarantine list, on it at the base or at any of the change's commits and
//!   not at the head, runs 50 times (lightweight) or 20 times (heavy `T3`),
//!   whatever its file's state. A test still
//!   on the list runs never, as in every suite. The base's listings are read
//!   from those the cache-warming job saved for its commit, else listed from
//!   a checkout of the base in the same job.
//!   The incremental gate (ADR 0135) narrows it `--within` the members the
//!   change since an earlier gate run reaches, and adds every test whose
//!   file that change (`--since` the earlier run's head) changed. A test with
//!   clean passes the plan kept (`--earned`, #2233) runs what its count still
//!   owes, so it has its whole count across those runs.
//!   Stress runs are always scoped to the pull request's merge base (cumulative
//!   `stress.base` walkback was retired in spec #4186 / #4205), tiered into
//!   synchronous `T2` (`--tier t2`, lightweight PR-diff tests 20x) and
//!   asynchronous `T3` (`--tier t3`, heavy browser/container/E2E/Valgrind/
//!   harness tests 20x), with stratified quarantine exit (`50` lightweight /
//!   `20` heavy; ADR 0064 amended 2026-12-02 in `#4368`).
//!   A test the base lists and the head does not fails the selection,
//!   unless a `Quality-change` trailer of the change names its ID (the
//!   Floor; `deleted`).
//! - **listings**: saves the head's four listings for later changes' bases.
//!
//! A test's count is never lowered and nothing skips the run.
//!
//! Size: stress selection, base-listing validation/atomic persistence, and the
//! `xtask stress` CLI form one cohesive command workflow (deleted-test Floor
//! judging already lives in `stress/deleted.rs`).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]

mod deleted;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitCode};

use anyhow::{Context as _, Result, bail};

use crate::affected::{Kind, UNOWNED, WorkspaceMembers};
use crate::check::{self, Finding};
use crate::environment::Environment;
use crate::gate;
use crate::git;
use crate::known_failures;
use crate::metadata::{self, Package};
use crate::output;
use crate::quarantine;
use crate::runners::listing::{self, Listed, Location};
use crate::runners::{Runner, TestId};

/// How many times a new or changed test runs (ADR 0064).
const CHANGED_RUNS: u32 = 20;

/// Cost tier for stress test selection (ADR 0064, amended 2026-11-30;
/// spec #4186, #4205).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum StressTier {
    /// Synchronous `T2` stress: strictly lightweight (`hermetic`, non-browser,
    /// non-container, non-E2E) new/changed tests of the current PR diff.
    #[default]
    T2,
    /// Asynchronous `T3` stress: heavy (`browser`, `container`, E2E, `lazyfs`,
    /// `soak`, `journeys`) tests deferred out of synchronous `T2`.
    T3,
    /// Both lightweight and heavy tests (diagnostic / full cross-runner checks).
    All,
}

impl StressTier {
    fn includes(self, heavy: bool) -> bool {
        match self {
            Self::T2 => !heavy,
            Self::T3 => heavy,
            Self::All => true,
        }
    }
}

/// Canonical heavy-test cost-tier classifier owned by `runners` (#4205, #4214).
#[cfg(test)]
use crate::runners::is_heavy_test;

/// The file a runner's saved listing is written to, in its commit's folder.
fn saved_file(runner: Runner) -> &'static str {
    match runner {
        Runner::Nextest => "nextest.json",
        Runner::Vitest => "vitest.json",
        Runner::Playwright => "playwright.json",
        Runner::Pytest => "pytest.txt",
    }
}

/// A test to run, and how many times this run owes it.
struct Selected {
    count: u32,
    runner: Runner,
    test: TestId,
}

/// What `select` chose, and what the change deleted.
struct Selection {
    stressed: Vec<Selected>,
    /// A `quality-change` note for each deleted test a trailer names.
    accepted: Vec<Finding>,
    /// A `deleted-test` finding for each one no trailer names.
    deleted: Vec<Finding>,
}

/// Where the runners run, and how nextest builds.
struct Runners<'a> {
    cargo: &'a OsStr,
    cargo_profile: Option<&'a str>,
}

impl Runners<'_> {
    fn output_with_cache(
        &self,
        cache: Option<&listing::ListingCache>,
        runner: Runner,
        root: &Path,
        changed_since: Option<&str>,
    ) -> Result<Vec<u8>> {
        listing::output_with_cache(
            cache,
            runner,
            root,
            self.cargo,
            &listing::ListingOptions {
                cargo_profile: self.cargo_profile,
                changed_since,
                ..listing::ListingOptions::default()
            },
        )
    }

    /// A checkout's listing. nextest builds it into its own target folder:
    /// beside the head's, a crate of the same name and relative path would
    /// share its artifacts, and Cargo would take one build for the other.
    fn checkout_output(
        &self,
        runner: Runner,
        checkout: &Path,
        target_directory: &Path,
    ) -> Result<Vec<u8>> {
        listing::output(
            runner,
            checkout,
            self.cargo,
            self.cargo_profile,
            Some(target_directory),
            None,
        )
    }
}

/// The base's target folder, within the head's, as `xtask perf` keeps its own.
const BASE_TARGET: &str = "stress-base";

/// The incremental gate's narrowing of a stress run (ADR 0135).
struct Narrowing {
    /// The members whose new and changed tests run: crates by name, pnpm
    /// and uv packages by folder; a runner none of them is tested by lists
    /// nothing.
    within: BTreeSet<String>,
    /// The earlier gate run's head: each test whose file changed since then
    /// runs too. Such a file lies in a member the change reaches, so its
    /// runner lists.
    since: Option<String>,
    members: WorkspaceMembers,
    /// Each test's clean passes from earlier runs, which the plan found still
    /// hold (#2233): they count toward its count.
    earned: BTreeMap<String, u32>,
}

impl Narrowing {
    /// A note for each member within that the workspace no longer has, which
    /// has nothing left to stress.
    fn members_gone(&self) -> Vec<Finding> {
        let members: BTreeSet<String> = self.members.all().map(|(name, _)| name).collect();
        self.within
            .iter()
            .filter(|member| *member != UNOWNED && !members.contains(*member))
            .map(|member| {
                Finding::new(
                    "member-gone",
                    member.clone(),
                    "the workspace no longer has it, so it has nothing left to stress",
                )
            })
            .collect()
    }

    /// Whether some member within is tested by `runner`.
    fn lists(&self, runner: Runner) -> bool {
        let kind = match runner {
            Runner::Nextest => Kind::Crate,
            Runner::Vitest | Runner::Playwright => Kind::TypeScript,
            Runner::Pytest => Kind::Python,
        };
        let unowned = kind != Kind::Crate && self.within.contains(UNOWNED);
        unowned
            || self
                .members
                .all()
                .any(|(name, member)| member == kind && self.within.contains(&name))
    }

    /// Whether the test lies within: its member is, or it lies in no member
    /// and [`UNOWNED`] is within.
    fn holds(&self, location: &Location) -> bool {
        let member = match location {
            Location::Target { package, .. } => Some(package.clone()),
            Location::File {
                path: Some(file), ..
            } => self.members.owner(file),
            Location::File { path: None, .. } => None,
        };
        self.within.contains(member.as_deref().unwrap_or(UNOWNED))
    }
}

/// The paths the working tree at `root` changes since `commit`.
fn changed_since(root: &Path, commit: &str) -> Result<BTreeSet<String>> {
    Ok(git::text(
        root,
        &["diff", "--name-only", "--no-renames", "-z", commit, "--"],
    )?
    .split('\0')
    .filter(|path| !path.is_empty())
    .map(str::to_owned)
    .collect())
}

/// Evaluates the required stress count for a single listed test after
/// applying quarantine exit stratification, tier filtering, and earned passes.
#[expect(
    clippy::too_many_arguments,
    reason = "selection inputs are distinct read-only sets from select()"
)]
fn owed_count(
    runner: Runner,
    listed: &Listed,
    test_file: Option<&str>,
    listed_in_the_change: &BTreeSet<(Runner, TestId)>,
    listed_at_base: &BTreeSet<TestId>,
    reached: &BTreeSet<TestId>,
    changed: &BTreeSet<String>,
    since: &BTreeSet<String>,
    narrowing: Option<&Narrowing>,
    tier: StressTier,
    deferred_heavy: &mut usize,
) -> Option<u32> {
    let exit_tier = quarantine::exit_tier_with_tags(runner, &listed.test, test_file, &listed.tags);
    let heavy = exit_tier.is_heavy();
    let unquarantined_runs = exit_tier.runs();
    let pull_request = if listed_in_the_change.contains(&(runner, listed.test.clone())) {
        Some(unquarantined_runs)
    } else if !listed_at_base.contains(&listed.test)
        || reached.contains(&listed.test)
        || test_file.is_some_and(|file| changed.contains(file))
    {
        Some(CHANGED_RUNS)
    } else {
        None
    }
    .filter(|_| narrowing.is_none_or(|narrowing| narrowing.holds(&listed.location)));
    let changed_since_earlier = test_file
        .is_some_and(|file| since.contains(file))
        .then_some(CHANGED_RUNS);
    let count = pull_request.max(changed_since_earlier)?;
    if !tier.includes(heavy) {
        if heavy && tier == StressTier::T2 {
            *deferred_heavy += 1;
        }
        return None;
    }
    let earned = narrowing
        .and_then(|narrowing| narrowing.earned.get(listed.test.as_str()))
        .copied()
        .unwrap_or(0);
    let owed = count.saturating_sub(earned);
    (owed > 0).then_some(owed)
}

/// Pre-existing baseline failures listed in `ci/known-failures.toml` are
/// excluded from synchronous `T2` stress (`--tier t2`, no-new-red ratchet mode)
/// so a PR touching a shared test file is not blocked by an unrelated tracked
/// baseline failure; `T3` and `all` stress runs still include them.
fn read_t2_known_failures(
    root: &Path,
    tier: StressTier,
) -> Result<BTreeMap<Runner, BTreeSet<String>>> {
    let mut known: BTreeMap<Runner, BTreeSet<String>> = BTreeMap::new();
    if tier != StressTier::T2 || !root.join(known_failures::MANIFEST).is_file() {
        return Ok(known);
    }
    for entry in known_failures::read(root)? {
        if let Some(runner) = Runner::from_name(&entry.runner) {
            known.entry(runner).or_default().insert(entry.id);
        }
    }
    Ok(known)
}

/// The tests the change from `base` to the workspace at `root` stresses,
/// and those it deletes.
struct HeadListing {
    runner: Runner,
    full: Vec<u8>,
    reached: Option<Vec<u8>>,
}

/// Collects HEAD full listings (plus `--changed`/`--only-changed` listings for
/// Vitest and Playwright) in parallel across `active_runners`, sharing the
/// per-`HEAD` cache when `root` is clean.
fn collect_head_listings(
    root: &Path,
    runners: &Runners<'_>,
    base: &str,
    active_runners: &[Runner],
) -> Result<Vec<HeadListing>> {
    let cache = listing::probe_cache(root);
    let results: Vec<Result<HeadListing>> = std::thread::scope(|scope| {
        let handles: Vec<_> = active_runners
            .iter()
            .copied()
            .map(|runner| {
                let cache = cache.as_ref();
                let full_handle =
                    scope.spawn(move || runners.output_with_cache(cache, runner, root, None));
                let reached_handle =
                    matches!(runner, Runner::Vitest | Runner::Playwright).then(|| {
                        scope.spawn(move || {
                            runners.output_with_cache(cache, runner, root, Some(base))
                        })
                    });
                (runner, full_handle, reached_handle)
            })
            .collect();
        handles
            .into_iter()
            .map(|(runner, full_h, reached_h)| {
                let full = full_h
                    .join()
                    .expect("invariant: stress listing worker panicked")?;
                let reached = reached_h
                    .map(|h| {
                        h.join()
                            .expect("invariant: stress changed-listing worker panicked")
                    })
                    .transpose()?;
                Ok(HeadListing {
                    runner,
                    full,
                    reached,
                })
            })
            .collect()
    });
    results.into_iter().collect()
}

fn select(
    root: &Path,
    runners: &Runners<'_>,
    base: &str,
    saved: Option<&Path>,
    narrowing: Option<&Narrowing>,
    tier: StressTier,
) -> Result<Selection> {
    let base = git::commit(root, base)?;
    let changed = changed_since(root, &base)?;
    let since = match narrowing.and_then(|narrowing| narrowing.since.as_deref()) {
        Some(since) => changed_since(root, &git::commit(root, since)?)?,
        None => BTreeSet::new(),
    };
    let lists = |runner: Runner| narrowing.is_none_or(|narrowing| narrowing.lists(runner));
    let quarantined = |entries: Vec<quarantine::Entry>| -> BTreeSet<(Runner, TestId)> {
        entries
            .into_iter()
            .map(|entry| (entry.runner, entry.test))
            .collect()
    };
    let head_list = if root.join(quarantine::LIST).is_file() {
        quarantined(quarantine::read(root)?)
    } else {
        BTreeSet::new()
    };
    let t2_known_failures = read_t2_known_failures(root, tier)?;
    let listed_in_the_change = quarantined(lists_in_the_change(root, &base)?);
    let base_listings = base_listings(root, runners, &base, saved, &lists)?;
    let packages = metadata::packages(runners.cargo, root)?;
    let root = canonical(root)?;

    let active_runners: Vec<Runner> = Runner::ALL
        .into_iter()
        .filter(|runner| lists(*runner))
        .collect();
    let collected = collect_head_listings(&root, runners, &base, &active_runners)?;

    let mut selection = Vec::new();
    let mut deferred_heavy = 0usize;
    let mut head_listings = BTreeMap::new();
    for HeadListing {
        runner,
        full,
        reached: reached_bytes,
    } in collected
    {
        let head = listing::parse(runner, &root, &full)?;
        head_listings.insert(
            runner,
            head.iter()
                .map(|listed| listed.test.clone())
                .collect::<BTreeSet<TestId>>(),
        );
        let reached: BTreeSet<TestId> = match reached_bytes {
            Some(bytes) => listing::parse(runner, &root, &bytes)?
                .into_iter()
                .map(|listed| listed.test)
                .collect(),
            None => BTreeSet::new(),
        };
        let listed_at_base = &base_listings[&runner];
        for listed in head {
            if head_list.contains(&(runner, listed.test.clone()))
                || t2_known_failures
                    .get(&runner)
                    .is_some_and(|ids| ids.contains(listed.test.as_str()))
            {
                continue;
            }
            let test_file = file(&root, &packages, &listed.location, &listed.test);
            let Some(owed) = owed_count(
                runner,
                &listed,
                test_file.as_deref(),
                &listed_in_the_change,
                listed_at_base,
                &reached,
                &changed,
                &since,
                narrowing,
                tier,
                &mut deferred_heavy,
            ) else {
                continue;
            };
            selection.push(Selected {
                count: owed,
                runner,
                test: listed.test,
            });
        }
    }
    if deferred_heavy > 0 {
        output::error(&format!(
            "stress(t2): deferred {deferred_heavy} heavy (browser/container/E2E) test(s) to asynchronous T3 stress (ADR 0064)"
        ));
    }
    let deleted = deleted::judge(&root, &base, &base_listings, &head_listings)?;
    Ok(Selection {
        stressed: selection,
        accepted: deleted.accepted,
        deleted: deleted.refused,
    })
}

/// Every entry the quarantine list holds at `base` or at a commit of the
/// change: a test the change's commits put on the list and take off leaves it
/// in this change, though the base never held it.
fn lists_in_the_change(root: &Path, base: &str) -> Result<Vec<quarantine::Entry>> {
    let mut entries = quarantine_at(root, base)?;
    let range = format!("{base}..HEAD");
    // Git's default history of a file leaves out a merged branch that left the
    // file as it found it, which is what putting an entry on and taking it off
    // does.
    let commits = git::text(
        root,
        &["rev-list", "--full-history", &range, "--", quarantine::LIST],
    )?;
    for commit in commits.lines() {
        entries.extend(quarantine_at(root, commit)?);
    }
    Ok(entries)
}

/// A commit's quarantine list; none when it has no list.
fn quarantine_at(root: &Path, commit: &str) -> Result<Vec<quarantine::Entry>> {
    let object = format!("{commit}:{}", quarantine::LIST);
    if !git::succeeds(root, &["cat-file", "-e", "--end-of-options", &object])? {
        return Ok(Vec::new());
    }
    quarantine::parse(&git::text(root, &["show", "--end-of-options", &object])?)
        .with_context(|| format!("reading {object}"))
}

struct ListedRunner {
    runner: Runner,
    raw_output: Vec<u8>,
    ids: BTreeSet<TestId>,
}

/// Each runner's tests at `base`: from the listings saved for it when they
/// exist, else listed from a checkout of it.
fn base_listings(
    root: &Path,
    runners: &Runners<'_>,
    base: &str,
    saved: Option<&Path>,
    lists: &dyn Fn(Runner) -> bool,
) -> Result<BTreeMap<Runner, BTreeSet<TestId>>> {
    let mut listings = BTreeMap::new();
    let mut missing = Vec::new();
    for runner in Runner::ALL.into_iter().filter(|runner| lists(*runner)) {
        let file = saved.map(|folder| folder.join(base).join(saved_file(runner)));
        match file {
            Some(file) if file.is_file() => {
                let output =
                    std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
                if let Some(parsed) = parse_saved_listing(runner, root, &file, &output)? {
                    output::error(&format!(
                        "{}: the base's listing is the one saved in {}",
                        runner.name(),
                        file.display()
                    ));
                    listings.insert(runner, parsed);
                } else {
                    missing.push(runner);
                }
            }
            _ => missing.push(runner),
        }
    }
    if !missing.is_empty() {
        let target_directory = metadata::target_directory(runners.cargo, root)?.join(BASE_TARGET);
        let checkout = Checkout::new(root, base)?;
        let listed = checkout
            .extract_docs_samples()
            .and_then(|()| {
                for &runner in &missing {
                    output::error(&format!(
                        "{}: no listing is saved for the base, so it is listed from a checkout of {base}",
                        runner.name()
                    ));
                }
                let checkout_path = checkout.path();
                let target_dir = target_directory.as_path();
                let results: Vec<Result<ListedRunner>> = std::thread::scope(|scope| {
                    let handles: Vec<_> = missing
                        .iter()
                        .copied()
                        .map(|runner| {
                            scope.spawn(move || {
                                let raw_output =
                                    runners.checkout_output(runner, checkout_path, target_dir)?;
                                let ids = ids(runner, checkout_path, &raw_output)?;
                                let raw_output = if runner == Runner::Pytest && ids.is_empty() {
                                    pytest_empty_receipt_bytes()
                                } else {
                                    raw_output
                                };
                                Ok(ListedRunner {
                                    runner,
                                    raw_output,
                                    ids,
                                })
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join()
                                .expect("invariant: base listing worker panicked")
                        })
                        .collect()
                });
                results.into_iter().collect::<Result<Vec<_>>>()
            });
        checkout.remove()?;
        let listed = listed?;
        if let Some(dir) = saved {
            persist_saved_listings(dir, base, &listed);
        }
        for item in listed {
            listings.insert(item.runner, item.ids);
        }
    }
    Ok(listings)
}

fn pytest_empty_receipt_bytes() -> Vec<u8> {
    format!("{}\n", listing::PYTEST_EMPTY_RECEIPT).into_bytes()
}

/// Parses a saved base listing file, rejecting 0-byte or unreceipted empty
/// `pytest.txt` files (`Ok(None)`) so `base_listings` falls back to listing
/// the base from a checkout rather than silently hiding deleted Python tests
/// (`R-6c`, `#4526`).
fn parse_saved_listing(
    runner: Runner,
    root: &Path,
    file: &Path,
    output: &[u8],
) -> Result<Option<BTreeSet<TestId>>> {
    if runner == Runner::Pytest {
        if output.is_empty() || output.iter().all(u8::is_ascii_whitespace) {
            output::error(&format!(
                "pytest: ignoring empty saved listing {}; listing base from a checkout",
                file.display()
            ));
            return Ok(None);
        }
        let parsed = ids(runner, root, output)?;
        if parsed.is_empty() && !listing::is_pytest_empty_receipt(output) {
            output::error(&format!(
                "pytest: ignoring saved listing {} with no tests and no empty-suite receipt; listing base from a checkout",
                file.display()
            ));
            return Ok(None);
        }
        return Ok(Some(parsed));
    }
    Ok(Some(ids(runner, root, output)?))
}

/// Validates a runner's listing output before persistence and normalizes an
/// empty `pytest` collection to [`listing::PYTEST_EMPTY_RECEIPT`] so saved
/// `pytest.txt` is never 0-byte (`X-21`, `R-6c`, `#4526`).
fn prepare_saved_listing(runner: Runner, root: &Path, output: Vec<u8>) -> Result<Vec<u8>> {
    let listed = listing::parse(runner, root, &output)
        .with_context(|| format!("validating {} listing before saving", runner.name()))?;
    if runner == Runner::Pytest && listed.is_empty() {
        return Ok(pytest_empty_receipt_bytes());
    }
    Ok(output)
}

/// Persists a single runner's validated listing atomically via a temporary
/// file in `dir`, `sync_all`, and rename into place (`X-21`, `#4526`).
fn write_saved_listing_atomic(dir: &Path, runner: Runner, payload: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let dest = dir.join(saved_file(runner));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("creating temporary listing in {}", dir.display()))?;
    tmp.write_all(payload)
        .with_context(|| format!("writing temporary listing {}", tmp.path().display()))?;
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("syncing temporary listing {}", tmp.path().display()))?;
    tmp.persist(&dest)
        .map_err(|err| err.error)
        .with_context(|| format!("persisting listing {}", dest.display()))?;
    Ok(())
}

/// Best-effort atomic write-back of freshly listed base outputs into `--saved`
/// so later runs for the same base commit skip the checkout and listing step.
/// Failures warn via stderr and never fail a selection whose listings already
/// succeeded.
fn persist_saved_listings(dir: &Path, base: &str, listed: &[ListedRunner]) {
    let base_dir = dir.join(base);
    if let Err(err) = std::fs::create_dir_all(&base_dir) {
        output::error(&format!(
            "stress: warning: could not create saved base listings folder {}: {err}",
            base_dir.display()
        ));
        return;
    }
    for item in listed {
        let dest = base_dir.join(saved_file(item.runner));
        let payload: std::borrow::Cow<'_, [u8]> = if item.runner == Runner::Pytest
            && item.raw_output.iter().all(u8::is_ascii_whitespace)
        {
            std::borrow::Cow::Owned(pytest_empty_receipt_bytes())
        } else {
            std::borrow::Cow::Borrowed(&item.raw_output)
        };
        if let Err(err) = write_saved_listing_atomic(&base_dir, item.runner, &payload) {
            output::error(&format!(
                "stress: warning: could not cache {} base listing at {}: {err:#}",
                item.runner.name(),
                dest.display()
            ));
        }
    }
}

fn ids(runner: Runner, root: &Path, output: &[u8]) -> Result<BTreeSet<TestId>> {
    Ok(listing::parse(runner, root, output)?
        .into_iter()
        .map(|listed| listed.test)
        .collect())
}

/// A test's file, `/`-separated from the workspace's canonical folder.
fn file(root: &Path, packages: &[Package], location: &Location, test: &TestId) -> Option<String> {
    match location {
        Location::File { path, .. } => path.clone(),
        Location::Target {
            package,
            kind,
            name,
        } => {
            let source = target_source(packages, package, kind, name)?;
            let modules: Vec<&str> = test.nextest_name().split("::").collect();
            let file = module_file(&source, &modules[..modules.len().saturating_sub(1)]);
            listing::relative(root, &file)
        }
    }
}

/// The root source file of a package's target, as nextest names the target:
/// its kind and its name, with `-` read as `_`.
fn target_source(packages: &[Package], package: &str, kind: &str, name: &str) -> Option<PathBuf> {
    const LIBRARIES: [&str; 6] = ["lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"];
    let normal = |name: &str| name.replace('-', "_");
    packages
        .iter()
        .find(|candidate| candidate.name == package)?
        .targets
        .iter()
        .find(|target| {
            normal(&target.name) == normal(name)
                && target.kind.iter().any(|target_kind| {
                    target_kind == kind
                        || (kind == "lib" && LIBRARIES.contains(&target_kind.as_str()))
                })
        })
        .map(|target| target.src_path.clone())
}

/// The file that defines the module path `modules` in the crate whose root
/// is `root_file`: each module in `<name>.rs` or `<name>/mod.rs` beside its
/// parent's folder, the deepest that exists; a module with no file of its own
/// is inline in its parent's.
fn module_file(root_file: &Path, modules: &[&str]) -> PathBuf {
    let mut file = root_file.to_path_buf();
    let Some(mut folder) = root_file.parent().map(Path::to_path_buf) else {
        return file;
    };
    for module in modules {
        let flat = folder.join(format!("{module}.rs"));
        let nested = folder.join(module).join("mod.rs");
        if flat.is_file() {
            file = flat;
        } else if nested.is_file() {
            file = nested;
        } else {
            break;
        }
        folder = folder.join(module);
    }
    file
}

/// A checkout of a commit in a temporary folder, with its own npm packages
/// and Python environment installed, so its runners list its tests.
struct Checkout<'a> {
    root: &'a Path,
    _folder: tempfile::TempDir,
    path: PathBuf,
}

impl<'a> Checkout<'a> {
    fn new(root: &'a Path, commit: &str) -> Result<Self> {
        let folder = tempfile::tempdir().context("creating a folder for the base's checkout")?;
        let path = folder.path().join("base");
        git::text(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                "--quiet",
                "--end-of-options",
                &path.to_string_lossy(),
                commit,
            ],
        )?;
        let checkout = Self {
            root,
            _folder: folder,
            path,
        };
        let setup =
            repair_worktree_toolchain_link(root, &checkout.path).and_then(|()| checkout.install());
        match setup {
            Ok(()) => Ok(checkout),
            Err(error) => {
                checkout.remove()?;
                Err(error)
            }
        }
    }

    /// Installs the commit's npm packages and Python environment from its
    /// own lockfiles, as `just fetch` does, from the package store and uv's
    /// cache where it can.
    /// The head's would not do: pnpm links each workspace package to the
    /// head's sources, and uv installs each workspace member editable from
    /// them, so the commit's Vitest and Playwright configs and its pytest
    /// tests would import the head's test support and SDKs, and fail to
    /// load where they lack what is imported.
    fn install(&self) -> Result<()> {
        let pnpm_offline = env_flag_is_truthy(std::env::var_os("npm_config_offline").as_deref());
        self.run_install(
            Process::new(pnpm_program())
                .args(pnpm_install_args(pnpm_offline))
                .env("PNPM_CONFIG_MANAGE_PACKAGE_MANAGER_VERSIONS", "false")
                .env("NO_UPDATE_NOTIFIER", "1")
                .env("npm_config_update_notifier", "false"),
            "pnpm install",
        )?;
        // A project environment set for the head would be synced to the
        // base's lockfile; the checkout's runners use its own `.venv`.
        let uv_offline = env_flag_is_truthy(std::env::var_os("UV_OFFLINE").as_deref());
        self.run_install(
            Process::new("uv")
                .args(uv_sync_args(uv_offline))
                .env("PIP_DISABLE_PIP_VERSION_CHECK", "1")
                .env_remove("UV_PROJECT_ENVIRONMENT"),
            "uv sync",
        )
    }

    /// Extracts the checkout's own docs samples into its `target/docs-samples/`
    /// when the head workspace has an extracted manifest, so base and head
    /// share identical manifest presence during pytest listing (avoiding
    /// `[NOTSET]` placeholders in the base checkout that `stress` would
    /// otherwise report as `error[deleted-test]`).
    fn extract_docs_samples(&self) -> Result<()> {
        extract_docs_samples_if_present(self.root, &self.path)
    }

    fn run_install(&self, command: &mut Process, name: &str) -> Result<()> {
        let output = command
            .current_dir(&self.path)
            .output()
            .with_context(|| format!("running {name}"))?;
        if !output.status.success() {
            bail!(
                "{name} in the checkout of the base failed: {}{}",
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn remove(self) -> Result<()> {
        #[cfg(windows)]
        if self.root.join(".toolchain").is_dir() {
            let _ = std::fs::remove_dir(self.path.join(".toolchain"));
        }
        git::text(
            self.root,
            &[
                "worktree",
                "remove",
                "--force",
                "--end-of-options",
                &self.path.to_string_lossy(),
            ],
        )?;
        Ok(())
    }
}

/// Repairs a fixture workspace's `.toolchain` directory link inside a freshly
/// created `git worktree` checkout.
///
/// On Windows, `git worktree add` can check out a committed `.toolchain`
/// directory symlink as a plain text file or file symlink (breaking
/// `file:.toolchain/...` lookups in `pnpm` and Node). When `root/.toolchain`
/// is a directory and `worktree/.toolchain` is not, replace the placeholder
/// with a real directory symlink (falling back to an NTFS junction on Windows
/// hosts without symlink privilege), stripping Windows' `\\?\` verbatim prefix.
fn repair_worktree_toolchain_link(root: &Path, worktree: &Path) -> Result<()> {
    let root_toolchain = root.join(".toolchain");
    if !root_toolchain.is_dir() {
        return Ok(());
    }
    let wt_toolchain = worktree.join(".toolchain");
    if wt_toolchain.is_dir() {
        return Ok(());
    }
    if std::fs::symlink_metadata(&wt_toolchain).is_ok()
        && std::fs::remove_file(&wt_toolchain).is_err()
    {
        std::fs::remove_dir(&wt_toolchain).with_context(|| {
            format!(
                "removing non-directory .toolchain placeholder at {}",
                wt_toolchain.display()
            )
        })?;
    }
    let target = crate::tree::strip_verbatim_prefix(
        std::fs::canonicalize(&root_toolchain)
            .with_context(|| format!("canonicalizing {}", root_toolchain.display()))?,
    );
    create_dir_link(&target, &wt_toolchain)
}

#[cfg(unix)]
fn create_dir_link(target: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link).with_context(|| {
        format!(
            "creating .toolchain directory symlink {} -> {}",
            link.display(),
            target.display()
        )
    })
}

#[cfg(windows)]
fn create_dir_link(target: &Path, link: &Path) -> Result<()> {
    match std::os::windows::fs::symlink_dir(target, link) {
        Ok(()) => Ok(()),
        Err(symlink_err) => {
            let output = Process::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .with_context(|| {
                    format!(
                        "creating .toolchain directory symlink failed ({symlink_err}); falling back to mklink /J {} -> {}",
                        link.display(),
                        target.display()
                    )
                })?;
            if !output.status.success() {
                bail!(
                    "creating .toolchain directory symlink failed ({symlink_err}) and mklink /J {} -> {} failed: {}{}",
                    link.display(),
                    target.display(),
                    String::from_utf8_lossy(&output.stdout).trim(),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(())
        }
    }
}

fn env_flag_is_truthy(value: Option<&OsStr>) -> bool {
    let Some(value) = value else {
        return false;
    };
    let text = value.to_string_lossy();
    let trimmed = text.trim();
    !trimmed.is_empty()
        && !matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
}

fn pnpm_install_args(offline: bool) -> Vec<&'static str> {
    if offline {
        vec!["install", "--frozen-lockfile", "--offline"]
    } else {
        vec!["install", "--frozen-lockfile", "--prefer-offline"]
    }
}

fn uv_sync_args(offline: bool) -> Vec<&'static str> {
    let mut args = vec!["sync", "--frozen", "--all-extras"];
    if offline {
        args.push("--offline");
    }
    args
}

fn extract_docs_samples_if_present(root: &Path, checkout: &Path) -> Result<()> {
    if !root.join(crate::docs_samples::MANIFEST_PATH).is_file() {
        return Ok(());
    }
    let exit = crate::docs_samples::extract_to(checkout, output::error)
        .context("extracting docs samples in the checkout of the base")?;
    if exit != ExitCode::SUCCESS {
        bail!("xtask docs-samples extract in the checkout of the base failed");
    }
    Ok(())
}

/// Writes the four listings of the workspace at `root` into
/// `<folder>/<HEAD's commit>/`, for later changes whose base it is.
fn save(root: &Path, runners: &Runners<'_>, folder: &Path) -> Result<PathBuf> {
    let commit = git::commit(root, "HEAD")?;
    let out = folder.join(&commit);
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let cache = listing::probe_cache(root);
    let results: Vec<(Runner, Result<Vec<u8>>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = Runner::ALL
            .into_iter()
            .map(|runner| {
                let cache = cache.as_ref();
                scope.spawn(move || (runner, runners.output_with_cache(cache, runner, root, None)))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("invariant: save listing worker panicked"))
            .collect()
    });
    let mut validated = Vec::with_capacity(results.len());
    for (runner, output) in results {
        let payload = prepare_saved_listing(runner, root, output?)?;
        validated.push((runner, payload));
    }
    for (runner, payload) in validated {
        write_saved_listing_atomic(&out, runner, &payload)?;
    }
    Ok(out)
}

/// Resolves the `pnpm` executable name: on Windows, Corepack/npm installs
/// `pnpm.cmd` (not `pnpm.exe`), which `Command::new("pnpm")` cannot find on
/// `PATH`, and an extensionless `#!/bin/sh` shim would fail `CreateProcessW`
/// with `os error 193`.
fn pnpm_program() -> &'static str {
    if cfg!(windows) {
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                if dir.join("pnpm.exe").is_file() {
                    return "pnpm.exe";
                }
                if dir.join("pnpm.cmd").is_file() {
                    return "pnpm.cmd";
                }
            }
        }
        "pnpm.cmd"
    } else {
        "pnpm"
    }
}

fn canonical(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path)
        .map(crate::tree::strip_verbatim_prefix)
        .with_context(|| format!("resolving {}", path.display()))
}

/// `xtask stress`'s commands.
#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Prints the tests a change stresses, as `<count>\t<runner>\t<test ID>`
    /// lines: each new or changed test 20 times, each test the change takes
    /// off the quarantine list 50 times (lightweight) or 20 times (heavy `T3`),
    /// less the clean passes `--earned` gives it.
    Select {
        /// The commit the head is compared with: the change's base, or the
        /// head of the last full gate from `just merge`'s full gate.
        #[arg(long)]
        base: String,
        /// The folder of the listings the cache-warming job saved, one
        /// folder per commit; a base with none is listed from a checkout.
        #[arg(long)]
        saved: Option<PathBuf>,
        /// The Cargo profile nextest builds its listings with.
        #[arg(long)]
        cargo_profile: Option<String>,
        /// Only the new and changed tests of these members, crates by name
        /// and pnpm or uv packages by folder, `:unowned` for the tests no
        /// member owns (the incremental gate, ADR 0135); repeatable.
        #[arg(long)]
        within: Vec<String>,
        /// The earlier gate run's head, with `--within`: each test whose
        /// file changed since then runs too.
        #[arg(long, requires = "within")]
        since: Option<String>,
        /// The earned file `xtask gate plan` wrote, with `--within`: each
        /// test's clean passes from earlier runs. Missing or unreadable, it
        /// counts none.
        #[arg(long, requires = "within")]
        earned: Option<PathBuf>,
        /// With `--within`: every commit from the base to HEAD is on `main`
        /// already, as for the backstop's stress run. Each merge's own gate
        /// judged the tests it deleted, so a test deleted since the base, or
        /// a member of `--within` the workspace no longer has, is noted and
        /// does not fail the selection.
        #[arg(long, requires = "within")]
        merged: bool,
        /// Cost tier to select (`t2` lightweight-only [default], `t3` heavy-only,
        /// or `all`; ADR 0064, amended 2026-11-30).
        #[arg(long, value_enum, default_value_t = StressTier::T2)]
        tier: StressTier,
    },
    /// Saves each runner's listing of the workspace into `<out>/<HEAD's
    /// commit>/`, for the changes whose base it is.
    Listings {
        #[arg(long)]
        out: PathBuf,
        /// The Cargo profile nextest builds its listing with.
        #[arg(long)]
        cargo_profile: Option<String>,
    },
}

pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    let root = environment.root.as_path();
    match command {
        Command::Select {
            base,
            saved,
            cargo_profile,
            within,
            since,
            earned,
            merged,
            tier,
        } => {
            let runners = Runners {
                cargo: &environment.cargo,
                cargo_profile: cargo_profile.as_deref(),
            };
            let saved = saved.map(|folder| environment.path(&folder));
            let narrowing = if within.is_empty() {
                None
            } else {
                Some(Narrowing {
                    within: within.into_iter().collect(),
                    since,
                    members: WorkspaceMembers::read(&environment.cargo, root)?,
                    earned: earned.map_or_else(BTreeMap::new, |file| {
                        gate::earned_passes(&environment.path(&file))
                    }),
                })
            };
            let selection = select(
                root,
                &runners,
                &base,
                saved.as_deref(),
                narrowing.as_ref(),
                tier,
            )?;
            // Stdout is the selection, which `just stress` reads.
            check::note_to(&selection.accepted, output::error);
            if merged {
                check::note_to(&selection.deleted, output::error);
                if let Some(narrowing) = &narrowing {
                    check::note_to(&narrowing.members_gone(), output::error);
                }
            } else if !selection.deleted.is_empty() {
                return Ok(check::report_to(&selection.deleted, output::error));
            }
            for selected in selection.stressed {
                output::line(&format!(
                    "{}\t{}\t{}",
                    selected.count,
                    selected.runner.name(),
                    selected.test
                ));
            }
        }
        Command::Listings { out, cargo_profile } => {
            let runners = Runners {
                cargo: &environment.cargo,
                cargo_profile: cargo_profile.as_deref(),
            };
            let written = save(root, &runners, &environment.path(&out))?;
            output::line(&format!("wrote {}", written.display()));
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heavy_classification_defers_real_container_browser_and_compile_fail_modules() {
        let heavy_cases = [
            "goodfetch-sink::it postgres::writes_rows",
            "goodfetch-sink::it cloud_stores::s3_roundtrip",
            "goodfetch-sink::it mysql_duckdb_smtp::mysql_insert",
            "goodfetch-sink::it sftp_ftp::upload_and_read",
            "goodfetch-collie::it navigation_egress::blocks_private_ip",
            "goodfetch-collie::it request_kinds::blocks_fonts",
            "goodfetch-collie::it page::navigates_to_url",
            "goodfetch-collie::it page_events::emits_console",
            "goodfetch-collie::it locator::clicks_button",
            "goodfetch-collie::it sessions::isolates_cookies",
            "goodfetch-collie::it source_build::smoke",
            "goodfetch-foxhound::it light_browser::renders_page",
            "goodfetch-fetch-tier::it light_browser::fallback",
            "goodfetch-foxhound-compile-fail::it compile_fail::rejects_invalid_state",
        ];
        for raw in heavy_cases {
            let id = TestId::parse(Runner::Nextest, raw).unwrap();
            assert!(
                is_heavy_test(Runner::Nextest, &id, None),
                "expected heavy T3 classification for `{raw}`"
            );
        }

        let lightweight_cases = [
            "goodfetch-engine::goodfetch-engine router::matches_path",
            "goodfetch-sink::goodfetch-sink batch::flushes_on_limit",
            "goodfetch-collie::goodfetch-collie selector::parses_css",
        ];
        for raw in lightweight_cases {
            let id = TestId::parse(Runner::Nextest, raw).unwrap();
            assert!(
                !is_heavy_test(Runner::Nextest, &id, None),
                "expected lightweight T2 classification for `{raw}`"
            );
        }
    }

    #[test]
    fn t2_stress_excludes_known_failures_while_t3_and_all_keep_them() {
        let dir = tempfile::tempdir().unwrap();
        let ci = dir.path().join("ci");
        std::fs::create_dir_all(&ci).unwrap();
        std::fs::write(
            ci.join("known-failures.toml"),
            r##"[[failure]]
runner = "nextest"
id = "goodfetch-foxhound::it exports::an_export_of_a_logged_in_crawl_carries_no_session_cookie_or_storage"
issue = "#4258"
recorded_at = "2026-12-02"
reason = "Pre-existing baseline failure"
"##,
        )
        .unwrap();

        let t2 = read_t2_known_failures(dir.path(), StressTier::T2).unwrap();
        assert!(
            t2.get(&Runner::Nextest).is_some_and(|ids| ids.contains(
                "goodfetch-foxhound::it exports::an_export_of_a_logged_in_crawl_carries_no_session_cookie_or_storage"
            ))
        );
        assert!(
            read_t2_known_failures(dir.path(), StressTier::T3)
                .unwrap()
                .is_empty()
        );
        assert!(
            read_t2_known_failures(dir.path(), StressTier::All)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn owed_count_uses_20x_changed_50x_lightweight_20x_heavy_and_defers_heavy_t3() {
        let light = Listed {
            test: TestId::parse(Runner::Nextest, "goodfetch-engine::it router::matches").unwrap(),
            location: Location::File {
                path: None,
                line: None,
            },
            tags: Vec::new(),
        };
        let heavy = Listed {
            test: TestId::parse(
                Runner::Nextest,
                "goodfetch-foxhound::it exports::whole_after_kill",
            )
            .unwrap(),
            location: Location::File {
                path: None,
                line: None,
            },
            tags: Vec::new(),
        };
        let empty = BTreeSet::new();
        let empty_files = BTreeSet::new();
        let eval = |listed: &Listed,
                    quarantined: &BTreeSet<(Runner, TestId)>,
                    tier: StressTier,
                    deferred: &mut usize| {
            owed_count(
                Runner::Nextest,
                listed,
                None,
                quarantined,
                &empty,
                &empty,
                &empty_files,
                &empty_files,
                None,
                tier,
                deferred,
            )
        };

        let empty_q = BTreeSet::new();
        let mut deferred = 0;
        // New lightweight test: 20x in T2, skipped in T3.
        assert_eq!(
            eval(&light, &empty_q, StressTier::T2, &mut deferred),
            Some(20)
        );
        assert_eq!(deferred, 0);
        assert_eq!(eval(&light, &empty_q, StressTier::T3, &mut deferred), None);

        // New HeavyT3 test (`exports::`): deferred in T2, selected at 20x in T3.
        assert_eq!(eval(&heavy, &empty_q, StressTier::T2, &mut deferred), None);
        assert_eq!(deferred, 1);
        assert_eq!(
            eval(&heavy, &empty_q, StressTier::T3, &mut deferred),
            Some(20)
        );

        // Unquarantined tests: 50x lightweight in T2, 20x heavy in T3.
        let quarantined = BTreeSet::from([
            (Runner::Nextest, light.test.clone()),
            (Runner::Nextest, heavy.test.clone()),
        ]);
        assert_eq!(
            eval(&light, &quarantined, StressTier::T2, &mut deferred),
            Some(50)
        );
        assert_eq!(
            eval(&heavy, &quarantined, StressTier::T3, &mut deferred),
            Some(20)
        );
    }

    #[test]
    fn extract_docs_samples_mirrors_head_manifest_presence_and_fails_closed() {
        let root = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let docs = checkout.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(
            docs.join("guide.md"),
            "# Guide\n\n```python\nprint('hello')\n```\n",
        )
        .unwrap();

        let checkout_manifest = checkout.path().join(crate::docs_samples::MANIFEST_PATH);

        // When head has no extracted manifest, base checkout skips extraction.
        extract_docs_samples_if_present(root.path(), checkout.path()).unwrap();
        assert!(!checkout_manifest.exists());

        // When head has an extracted manifest, base checkout extracts its own.
        let root_manifest = root.path().join(crate::docs_samples::MANIFEST_PATH);
        std::fs::create_dir_all(root_manifest.parent().unwrap()).unwrap();
        std::fs::write(&root_manifest, "{\"samples\":[]}\n").unwrap();

        extract_docs_samples_if_present(root.path(), checkout.path()).unwrap();
        let manifest_text = std::fs::read_to_string(&checkout_manifest).unwrap();
        assert!(
            manifest_text.contains("docs/guide.md"),
            "expected extracted manifest to contain docs/guide.md, got: {manifest_text}"
        );

        // Malformed docs samples in the base checkout fail closed.
        std::fs::write(
            docs.join("guide.md"),
            "# Guide\n\n```json mcp-answer\n{\"ok\": true}\n```\n",
        )
        .unwrap();
        let err = extract_docs_samples_if_present(root.path(), checkout.path()).unwrap_err();
        assert!(
            err.to_string().contains("docs-samples extract"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn persist_saved_listings_writes_atomically_and_handles_errors_best_effort() {
        let base = "0123456789abcdef0123456789abcdef01234567";
        let listed = vec![
            ListedRunner {
                runner: Runner::Nextest,
                raw_output: br#"{"rust-suites":{}}"#.to_vec(),
                ids: BTreeSet::new(),
            },
            ListedRunner {
                runner: Runner::Pytest,
                raw_output: b"tests/test_smoke.py::test_ok\n".to_vec(),
                ids: BTreeSet::new(),
            },
        ];

        // Cache-miss persistence writes both runner files atomically with no temp files left behind.
        let saved = tempfile::tempdir().unwrap();
        persist_saved_listings(saved.path(), base, &listed);
        let base_dir = saved.path().join(base);
        assert_eq!(
            std::fs::read(base_dir.join("nextest.json")).unwrap(),
            br#"{"rust-suites":{}}"#
        );
        assert_eq!(
            std::fs::read(base_dir.join("pytest.txt")).unwrap(),
            b"tests/test_smoke.py::test_ok\n"
        );
        let entries: Vec<_> = std::fs::read_dir(&base_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            entries.len(),
            2,
            "expected no leaked temp files in {}",
            base_dir.display()
        );

        // Uncreatable saved root (regular file blocking directory creation) degrades cleanly.
        let blocked = tempfile::tempdir().unwrap();
        let blocked_root = blocked.path().join("not-a-dir");
        std::fs::write(&blocked_root, b"file").unwrap();
        persist_saved_listings(&blocked_root, base, &listed);
        assert_eq!(std::fs::read(&blocked_root).unwrap(), b"file");

        // Per-file persist failure (destination is a directory) warns and still caches sibling runners
        // without leaking temp files.
        let partial = tempfile::tempdir().unwrap();
        let partial_base = partial.path().join(base);
        std::fs::create_dir_all(partial_base.join("nextest.json")).unwrap();
        persist_saved_listings(partial.path(), base, &listed);
        assert!(partial_base.join("nextest.json").is_dir());
        assert_eq!(
            std::fs::read(partial_base.join("pytest.txt")).unwrap(),
            b"tests/test_smoke.py::test_ok\n"
        );
        let partial_entries: Vec<_> = std::fs::read_dir(&partial_base)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            partial_entries.len(),
            2,
            "expected no leaked temp files after persist error in {}",
            partial_base.display()
        );
    }

    #[test]
    fn parse_saved_listing_rejects_zero_byte_or_unreceipted_pytest_and_accepts_empty_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pytest.txt");

        assert!(
            parse_saved_listing(Runner::Pytest, dir.path(), &file, b"")
                .unwrap()
                .is_none(),
            "0-byte pytest.txt must be rejected"
        );
        assert!(
            parse_saved_listing(Runner::Pytest, dir.path(), &file, b"  \n\t\n")
                .unwrap()
                .is_none(),
            "whitespace-only pytest.txt must be rejected"
        );
        assert!(
            parse_saved_listing(
                Runner::Pytest,
                dir.path(),
                &file,
                b"tests/test_truncated.py"
            )
            .unwrap()
            .is_none(),
            "truncated pytest.txt without test IDs or empty receipt must be rejected"
        );

        let empty_receipt = format!("{}\n", listing::PYTEST_EMPTY_RECEIPT);
        let parsed_empty =
            parse_saved_listing(Runner::Pytest, dir.path(), &file, empty_receipt.as_bytes())
                .unwrap()
                .expect("positive empty-suite receipt must be accepted");
        assert!(parsed_empty.is_empty());

        let parsed_non_empty = parse_saved_listing(
            Runner::Pytest,
            dir.path(),
            &file,
            b"tests/test_smoke.py::test_ok\n",
        )
        .unwrap()
        .expect("non-empty pytest listing must be accepted");
        let parsed_names: Vec<&str> = parsed_non_empty.iter().map(TestId::as_str).collect();
        assert_eq!(parsed_names, vec!["tests/test_smoke.py::test_ok"]);
    }

    #[test]
    fn prepare_saved_listing_rejects_corrupt_nextest_and_preserves_non_empty_pytest() {
        let dir = tempfile::tempdir().unwrap();

        // Corrupt/truncated JSON fails validation before persistence.
        assert!(prepare_saved_listing(Runner::Nextest, dir.path(), b"{".to_vec()).is_err());

        // Non-empty pytest output is preserved verbatim.
        let non_empty = b"tests/test_smoke.py::test_ok\n".to_vec();
        assert_eq!(
            prepare_saved_listing(Runner::Pytest, dir.path(), non_empty.clone()).unwrap(),
            non_empty
        );
    }

    #[rstest::rstest]
    #[case::empty_bytes(b"")]
    #[case::exit_5_summary(b"no tests collected in 0.01s\n")]
    fn prepare_saved_listing_emits_pytest_empty_receipt(#[case] raw: &[u8]) {
        let dir = tempfile::tempdir().unwrap();
        let prepared = prepare_saved_listing(Runner::Pytest, dir.path(), raw.to_vec()).unwrap();
        let text = String::from_utf8(prepared).unwrap();
        assert_eq!(text, "# goodfetch-pytest-listing-empty\n");
        assert!(!text.contains("::"));
    }

    #[test]
    fn write_saved_listing_atomic_leaves_no_zero_byte_or_truncated_file_on_write_error() {
        // Persist error (destination blocked by a directory) leaves no leaked temp files.
        let blocked = tempfile::tempdir().unwrap();
        std::fs::create_dir(blocked.path().join("pytest.txt")).unwrap();
        assert!(
            write_saved_listing_atomic(
                blocked.path(),
                Runner::Pytest,
                b"tests/test_smoke.py::test_ok\n",
            )
            .is_err()
        );
        let blocked_entries: Vec<_> = std::fs::read_dir(blocked.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(blocked_entries.len(), 1, "{blocked_entries:?}");

        // Write error on a read-only directory leaves neither a 0-byte target file nor truncates
        // a pre-existing valid listing.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let ro_empty = tempfile::tempdir().unwrap();
            std::fs::set_permissions(ro_empty.path(), std::fs::Permissions::from_mode(0o555))
                .unwrap();
            let res = write_saved_listing_atomic(
                ro_empty.path(),
                Runner::Pytest,
                b"tests/test_smoke.py::test_ok\n",
            );
            let _ =
                std::fs::set_permissions(ro_empty.path(), std::fs::Permissions::from_mode(0o755));
            if res.is_err() {
                assert!(
                    !ro_empty.path().join("pytest.txt").exists(),
                    "failed atomic write must not leave a 0-byte target file behind"
                );
            }

            let ro_existing = tempfile::tempdir().unwrap();
            let existing = ro_existing.path().join("pytest.txt");
            let original = b"tests/test_smoke.py::test_original\n";
            std::fs::write(&existing, original).unwrap();
            std::fs::set_permissions(ro_existing.path(), std::fs::Permissions::from_mode(0o555))
                .unwrap();
            let res = write_saved_listing_atomic(
                ro_existing.path(),
                Runner::Pytest,
                b"tests/test_smoke.py::test_new\n",
            );
            let _ = std::fs::set_permissions(
                ro_existing.path(),
                std::fs::Permissions::from_mode(0o755),
            );
            if res.is_err() {
                assert_eq!(
                    std::fs::read(&existing).unwrap(),
                    original,
                    "failed atomic write must never truncate an existing target file"
                );
            }
        }
    }

    #[test]
    fn repair_worktree_toolchain_link_replaces_non_dir_placeholders_with_dir_link() {
        let temp = tempfile::tempdir().unwrap();
        let real_store = temp.path().join("real-node-modules");
        std::fs::create_dir_all(&real_store).unwrap();
        std::fs::write(real_store.join("marker.txt"), b"ok").unwrap();

        let root_without = temp.path().join("root-without");
        let wt_without = temp.path().join("wt-without");
        std::fs::create_dir_all(&root_without).unwrap();
        std::fs::create_dir_all(&wt_without).unwrap();
        repair_worktree_toolchain_link(&root_without, &wt_without).unwrap();
        assert!(!wt_without.join(".toolchain").exists());

        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        create_dir_link(&real_store, &root.join(".toolchain")).unwrap();

        // Plain-file placeholder (Git for Windows symlink checkout fallback).
        let wt_file = temp.path().join("wt-file");
        std::fs::create_dir_all(&wt_file).unwrap();
        std::fs::write(wt_file.join(".toolchain"), b"../real-node-modules").unwrap();
        repair_worktree_toolchain_link(&root, &wt_file).unwrap();
        assert!(wt_file.join(".toolchain").is_dir());
        assert_eq!(
            std::fs::read(wt_file.join(".toolchain/marker.txt")).unwrap(),
            b"ok"
        );

        // Missing `.toolchain` in worktree.
        let wt_missing = temp.path().join("wt-missing");
        std::fs::create_dir_all(&wt_missing).unwrap();
        repair_worktree_toolchain_link(&root, &wt_missing).unwrap();
        assert!(wt_missing.join(".toolchain").is_dir());
        assert_eq!(
            std::fs::read(wt_missing.join(".toolchain/marker.txt")).unwrap(),
            b"ok"
        );

        // Broken symlink placeholder.
        #[cfg(unix)]
        {
            let wt_broken = temp.path().join("wt-broken");
            std::fs::create_dir_all(&wt_broken).unwrap();
            std::os::unix::fs::symlink(
                temp.path().join("does-not-exist"),
                wt_broken.join(".toolchain"),
            )
            .unwrap();
            repair_worktree_toolchain_link(&root, &wt_broken).unwrap();
            assert!(wt_broken.join(".toolchain").is_dir());
            assert_eq!(
                std::fs::read(wt_broken.join(".toolchain/marker.txt")).unwrap(),
                b"ok"
            );
        }

        // Already-valid directory link stays untouched (idempotent).
        repair_worktree_toolchain_link(&root, &wt_file).unwrap();
        assert!(wt_file.join(".toolchain").is_dir());
    }

    #[test]
    fn checkout_install_args_respect_offline_env_flags() {
        assert!(!env_flag_is_truthy(None));
        assert!(!env_flag_is_truthy(Some(OsStr::new(""))));
        assert!(!env_flag_is_truthy(Some(OsStr::new("   "))));
        assert!(!env_flag_is_truthy(Some(OsStr::new("0"))));
        assert!(!env_flag_is_truthy(Some(OsStr::new("false"))));
        assert!(!env_flag_is_truthy(Some(OsStr::new("FALSE"))));
        assert!(!env_flag_is_truthy(Some(OsStr::new("off"))));
        assert!(env_flag_is_truthy(Some(OsStr::new("1"))));
        assert!(env_flag_is_truthy(Some(OsStr::new("true"))));
        assert!(env_flag_is_truthy(Some(OsStr::new("TRUE"))));
        assert!(env_flag_is_truthy(Some(OsStr::new("yes"))));

        assert_eq!(
            pnpm_install_args(false),
            vec!["install", "--frozen-lockfile", "--prefer-offline"]
        );
        assert_eq!(
            pnpm_install_args(true),
            vec!["install", "--frozen-lockfile", "--offline"]
        );
        assert_eq!(
            uv_sync_args(false),
            vec!["sync", "--frozen", "--all-extras"]
        );
        assert_eq!(
            uv_sync_args(true),
            vec!["sync", "--frozen", "--all-extras", "--offline"]
        );
    }
}
