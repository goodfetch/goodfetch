//! Measuring the base, then the head, in one job on one runner (ADR 0071),
//! in two steps so the job can deny outbound traffic between them (ADR
//! 0043):
//!
//! - **build**, before the deny: moves the base's own worktree, which stays
//!   from one build to the next beside the output folder, to the base, so
//!   Git rewrites only the files the base changed and Cargo rebuilds only
//!   what they reach; fetches what its lockfile needs, and builds the
//!   head's selected bench targets, then every bench target the base has in a
//!   selected crate, then the pinned reference build (unless cached locally),
//!   one tree at a time with batched `cargo bench --no-run` invocations so
//!   each build uses all host cores uncontended and a failing head build
//!   aborts before building base or reference;
//! - **run**, under the deny: runs the base targets with
//!   `--save-baseline=base`, then the head targets with `--baseline=base`,
//!   then twenty more runs of each head target holding a benchmark the base
//!   lacks (its admission), each set as many processes at once as the host
//!   has cores, since counts under Callgrind and DHAT do not depend on what
//!   else runs; each side's report keeps the plan's order of targets,
//!   and size-limit on the base and the head when the head
//!   has a `.size-limit.json`. It writes every report into the output folder
//!   and a copy into `target/junit/perf/`, which the job uploads with its
//!   JUnit files, and leaves the comparison to `compare`.
//!
//! gungraun keeps its baselines in its own folder under the output folder, so
//! no earlier run's baseline is ever compared with.
//!
//! A reference build `ci/perf-reference.toml` pins (`drift.reference`, ADR
//! 0140) goes through the same steps as the base, in its own worktree and
//! target folder: the selected targets it has, and size-limit when it has a
//! `.size-limit.json`, so its figures come from this job and this runner, or
//! reuses a strictly host-local fingerprinted cache (`reference_cache`).
//!
//! Size: one concern, the paired base/head/reference build-and-run
//! orchestrator for `xtask perf` (ADR 0071), sharing the plan schema, worktree
//! management, and parallel process coordination across `build` and `run`.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-process, blocking-fs and thread bans target async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{base_console, gate_key, git, metadata, output};

use super::{BENCH_FEATURE_UNIFIER_MANIFEST, BENCH_FEATURE_UNIFIER_PACKAGE};

use super::budget;
use super::gungraun;
use super::protocol;
use super::reference;
use super::reference_cache::{self, HostFingerprint, Lookup};

/// The output folder, under the workspace's `target/`.
pub(crate) const OUT: &str = "target/perf";
/// Where the job's JUnit files are uploaded from; the reports join them.
const JUNIT: &str = "target/junit";
/// The size-limit configuration whose presence turns size-limit on.
const SIZE_LIMIT_CONFIG: &str = ".size-limit.json";
/// The base's target folder, inside the workspace's.
pub(crate) const BASE_TARGET: &str = "perf-base";
/// The base's worktree, relative to the repository.
const BASE_TREE: &str = "target/perf-base-tree";
/// The reference build's target folder, inside the workspace's, for the
/// base's reason.
const REFERENCE_TARGET: &str = "perf-reference";
/// The gungraun baseline the base is saved as.
const BASELINE: &str = "base";

/// Options controlling `xtask perf build` walkback and host-local reference
/// caching (amended ADR 0071, #4161).
pub(crate) struct BuildOptions<'a> {
    pub(crate) base: &'a str,
    pub(crate) targets: &'a [String],
    pub(crate) records: Option<&'a Path>,
    pub(crate) reference_cache: Option<&'a Path>,
    pub(crate) fingerprint: Option<HostFingerprint>,
}

/// Options controlling `xtask perf run` host-local reference caching.
pub(crate) struct RunOptions<'a> {
    pub(crate) reference_cache: Option<&'a Path>,
    pub(crate) fingerprint: Option<HostFingerprint>,
}

/// What `build` prepared, for `run`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    /// The resolved base commit (walked back to `perf.base` when gate records
    /// show an earlier last-green `perf` checkpoint).
    base: String,
    /// `<crate>/<bench target>`, as `xtask affected` selects them.
    head_targets: Vec<String>,
    /// The selected targets the base has too.
    base_targets: Vec<String>,
    target_directory: PathBuf,
    /// The pinned reference build, when one is pinned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reference: Option<Reference>,
    /// Host-local cache path used for `drift.reference`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reference_cache: Option<PathBuf>,
    /// Host fingerprint observed during `build`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fingerprint: Option<HostFingerprint>,
}

/// The pinned reference build, as `build` checked it out (or matched in the
/// host-local cache).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    commit: String,
    /// The selected targets it has too.
    targets: Vec<String>,
    /// Selected HEAD targets checked against `commit` that do not exist in the
    /// reference tree, recorded in the cache so future runs do not miss on them.
    #[serde(default)]
    absent_targets: BTreeSet<String>,
    /// True when `build` found a valid host-local cache entry and skipped
    /// checking out and compiling the reference build.
    #[serde(default)]
    cached: bool,
}

impl Plan {
    /// The base's own target folder. Cargo names a workspace member's
    /// artifacts by its path relative to the workspace root, so the base's
    /// and the head's would overwrite each other in one folder, and a head
    /// file older than the base's build would be taken as built. The
    /// cache-warming job builds the bench targets here too (`just warm`).
    fn base_target_directory(&self) -> PathBuf {
        self.target_directory.join(BASE_TARGET)
    }
}

/// The reports `run` wrote, relative to the workspace.
pub(crate) struct Reports {
    pub(crate) base: PathBuf,
    pub(crate) head: PathBuf,
    pub(crate) admission: Option<PathBuf>,
    pub(crate) size_base: Option<PathBuf>,
    pub(crate) size_head: Option<PathBuf>,
    pub(crate) protocol_base: Option<PathBuf>,
    pub(crate) protocol_head: Option<PathBuf>,
    pub(crate) reference: Option<PathBuf>,
    pub(crate) size_reference: Option<PathBuf>,
    pub(crate) protocol_reference: Option<PathBuf>,
}

fn out(root: &Path) -> PathBuf {
    root.join(OUT)
}

/// The base's worktree, kept from one build to the next outside the output
/// folder each build clears: a fresh checkout would give every file a new
/// time, and Cargo, which judges a build by its files' times, would rebuild
/// every workspace crate of the base.
fn base_tree(root: &Path) -> PathBuf {
    root.join(BASE_TREE)
}

fn reference_tree(root: &Path) -> PathBuf {
    out(root).join("reference")
}

/// Resolves `base` against optional gate `records`, walking back to `perf.base`
/// (the last green full/T3 `perf` checkpoint verified with ADR 0135's
/// HMAC-SHA256 gate key) when earlier quick merges landed between the last
/// green `perf` run and `base` (amended ADR 0071, #4161).
pub(crate) fn resolve_perf_base(root: &Path, base: &str, records: Option<&Path>) -> Result<String> {
    let base_commit = git::commit(root, base)?;
    let Some(records) = records else {
        return Ok(base_commit);
    };
    Ok(gate_key::resolve_signed_perf_base(root, &base_commit, records)?.unwrap_or(base_commit))
}

/// Checks out `base` (walked back to `perf.base` when `options.records` is
/// given), and the reference build when one is pinned and not cached locally,
/// and builds their and the head's `targets`.
pub(crate) fn build(cargo: &OsStr, root: &Path, options: &BuildOptions<'_>) -> Result<()> {
    let commit = resolve_perf_base(root, options.base, options.records)?;
    let targets = options.targets;
    let reference = reference::pinned(root)?
        .map(|revision| {
            git::commit(root, &revision)
                .with_context(|| format!("resolving the revision {} pins", reference::PIN_FILE))
        })
        .transpose()?;
    remove_reference_tree(root)?;
    let out = out(root);
    if out.exists() {
        std::fs::remove_dir_all(&out).with_context(|| format!("removing {}", out.display()))?;
    }
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let tree = base_tree(root);
    move_tree(root, &tree, &commit)?;
    let target_directory = metadata::target_directory(cargo, root)?;
    let cache_path = options.reference_cache.map_or_else(
        || reference_cache::default_path(&target_directory),
        Path::to_path_buf,
    );
    let fingerprint = options
        .fingerprint
        .clone()
        .unwrap_or_else(|| HostFingerprint::detect(root));
    // Every bench target the base has in a selected crate, so a target the
    // change renamed or removed is still measured on the base, and its
    // ceilings find their figures missing from the head (ADR 0134).
    let base_targets: Vec<String> = if targets.is_empty() {
        Vec::new()
    } else {
        let crates: BTreeSet<&str> = targets
            .iter()
            .filter_map(|target| target.split_once('/').map(|(package, _)| package))
            .collect();
        bench_targets(cargo, &tree)?
            .into_iter()
            .filter(|target| {
                target
                    .split_once('/')
                    .is_some_and(|(package, _)| crates.contains(package))
            })
            .collect()
    };
    // Build `[head]`, then `[base]`, then `[reference]` sequentially so each
    // batched `cargo bench --no-run` gets all host cores uncontended (avoiding
    // dual-Cargo CPU/L3/thin-LTO contention) and a failing head build aborts
    // immediately before fetching or building base/reference.
    build_batches("head", cargo, root, &target_directory, targets)?;
    build_side(
        cargo,
        &Side {
            name: "base",
            tree: &tree,
            target_directory: &target_directory.join(BASE_TARGET),
        },
        &base_targets,
    )?;
    let reference = reference
        .map(|ref_commit| {
            prepare_reference(
                cargo,
                root,
                &target_directory,
                &ref_commit,
                targets,
                &cache_path,
                &fingerprint,
            )
        })
        .transpose()?;
    let plan = Plan {
        base: commit,
        head_targets: targets.to_vec(),
        base_targets,
        target_directory,
        reference,
        reference_cache: Some(cache_path),
        fingerprint: Some(fingerprint),
    };
    std::fs::write(out.join("plan.json"), serde_json::to_vec_pretty(&plan)?)
        .context("writing the plan")?;
    Ok(())
}

fn prepare_reference(
    cargo: &OsStr,
    root: &Path,
    target_directory: &Path,
    ref_commit: &str,
    targets: &[String],
    cache_path: &Path,
    fingerprint: &HostFingerprint,
) -> Result<Reference> {
    let short = &ref_commit[..ref_commit.len().min(9)];
    match reference_cache::lookup(cache_path, ref_commit, targets, fingerprint) {
        Lookup::Hit(entry) => {
            output::error(&format!(
                "drift.reference: reusing host-local cache {} for {short} ({})",
                cache_path.display(),
                fingerprint.cpu_model
            ));
            return Ok(Reference {
                commit: ref_commit.to_owned(),
                targets: entry.present_targets(targets),
                absent_targets: BTreeSet::new(),
                cached: true,
            });
        }
        Lookup::Miss(reason) => {
            output::error(&format!(
                "drift.reference: cache miss ({reason}); building reference {short}"
            ));
        }
    }
    let tree = reference_tree(root);
    check_out(root, &tree, ref_commit)?;
    let has = bench_targets(cargo, &tree)?;
    let mut ref_targets = Vec::new();
    let mut absent_targets = BTreeSet::new();
    for target in targets {
        if has.contains(target) {
            ref_targets.push(target.clone());
        } else {
            absent_targets.insert(target.clone());
        }
    }
    build_side(
        cargo,
        &Side {
            name: "reference",
            tree: &tree,
            target_directory: &target_directory.join(REFERENCE_TARGET),
        },
        &ref_targets,
    )?;
    Ok(Reference {
        commit: ref_commit.to_owned(),
        targets: ref_targets,
        absent_targets,
        cached: false,
    })
}

/// Moves the kept worktree at `tree` to `commit`, leaving none of an
/// earlier build's files in it, or checks `commit` out there when no
/// worktree is (a first build, or a folder deleted without Git).
fn move_tree(root: &Path, tree: &Path, commit: &str) -> Result<()> {
    if !tree.join(".git").exists() {
        return check_out(root, tree, commit);
    }
    git::text(
        tree,
        &["checkout", "--force", "--detach", "--quiet", commit],
    )?;
    git::text(tree, &["clean", "-ffdxq"])?;
    Ok(())
}

/// Checks `commit` out at `tree`.
fn check_out(root: &Path, tree: &Path, commit: &str) -> Result<()> {
    // `--force`: a tree whose folder went without Git (a cleared `target/`)
    // leaves its record, which a plain `add` refuses to reuse.
    git::text(
        root,
        &[
            "worktree",
            "add",
            "--force",
            "--detach",
            "--quiet",
            &tree.to_string_lossy(),
            commit,
        ],
    )?;
    Ok(())
}

/// A build measured beside the head: the base, or the reference.
struct Side<'a> {
    name: &'static str,
    tree: &'a Path,
    target_directory: &'a Path,
}

/// Builds `side`'s `targets`, after its own Console when its tree still has
/// one.
fn build_side(cargo: &OsStr, side: &Side<'_>, targets: &[String]) -> Result<()> {
    if !targets.is_empty() {
        run_side_command(
            side.name,
            cargo_command(cargo, side.tree, side.target_directory).args(["fetch", "--locked"]),
            &format!("cargo fetch in the {}", side.name),
        )?;
        // A side that predates the Console's removal builds its own Console
        // first (issue 2516).
        if base_console::in_tree(side.tree) {
            run_side_command(
                side.name,
                &mut base_console::install(side.tree),
                &format!("installing the {}'s packages", side.name),
            )?;
            run_side_command(
                side.name,
                &mut base_console::build(cargo, side.tree, side.target_directory),
                &format!("building the {}'s Console", side.name),
            )?;
        }
    }
    build_batches(side.name, cargo, side.tree, side.target_directory, targets)
}

/// Runs batched `cargo bench --no-run` commands for `side` so all selected
/// bench targets compile and thin-LTO-link in parallel across all host cores.
fn build_batches(
    side: &str,
    cargo: &OsStr,
    folder: &Path,
    target_directory: &Path,
    targets: &[String],
) -> Result<()> {
    for (label, mut command) in cargo_bench_batches(cargo, folder, target_directory, targets) {
        run_side_command(
            side,
            &mut command,
            &format!("building the {side}'s {label}"),
        )?;
    }
    Ok(())
}

/// Runs `command` for `side`, writing each line of its stdout and stderr as
/// `[side] <line>` to the same stream.
fn run_side_command(side: &str, command: &mut Command, what: &str) -> Result<()> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("{what}: starting"))?;
    let stdout = child.stdout.take().expect("invariant: stdout is piped");
    let stderr = child.stderr.take().expect("invariant: stderr is piped");
    let (relayed_stdout, relayed_stderr) = std::thread::scope(|scope| {
        let relayed_stdout = scope.spawn(|| relay(stdout, side, output::line));
        let relayed_stderr = relay(stderr, side, output::error);
        let relayed_stdout = relayed_stdout
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (relayed_stdout, relayed_stderr)
    });
    let status = child.wait().with_context(|| format!("{what}: waiting"))?;
    relayed_stdout.with_context(|| format!("{what}: reading its stdout"))?;
    relayed_stderr.with_context(|| format!("{what}: reading its stderr"))?;
    if !status.success() {
        bail!("{what} failed with {status}");
    }
    Ok(())
}

/// Writes each line `from` gives as `[side] <line>` through `write`, until
/// `from` ends.
fn relay(from: impl Read, side: &str, write: fn(&str)) -> std::io::Result<()> {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    while from.read_until(b'\n', &mut line)? > 0 {
        let text = String::from_utf8_lossy(&line);
        write(&format!("[{side}] {}", text.trim_end_matches(['\n', '\r'])));
        line.clear();
    }
    Ok(())
}

/// Measures the base, then the head, as `build` planned.
pub(crate) fn run(cargo: &OsStr, root: &Path, options: &RunOptions<'_>) -> Result<Reports> {
    let out = out(root);
    let plan: Plan = serde_json::from_slice(
        &std::fs::read(out.join("plan.json"))
            .context("reading target/perf/plan.json: run `xtask perf build` first")?,
    )
    .context("parsing target/perf/plan.json")?;
    let tree = base_tree(root);
    // Absolute, since the base's targets run in the base's tree.
    let gungraun_home =
        std::path::absolute(out.join("gungraun")).context("resolving gungraun's folder")?;
    let base_report = out.join("base.jsonl");
    let head_report = out.join("head.jsonl");
    File::create(&base_report).context("creating base.jsonl")?;
    File::create(&head_report).context("creating head.jsonl")?;
    measure_at_once("base", &plan.base_targets, &base_report, |target| {
        let mut command = cargo_bench(cargo, &tree, &plan.base_target_directory(), target);
        command
            .env("GUNGRAUN_HOME", &gungraun_home)
            .args(["--", &format!("--save-baseline={BASELINE}")]);
        command
    })?;
    measure_at_once("head", &plan.head_targets, &head_report, |target| {
        let mut command = cargo_bench(cargo, root, &plan.target_directory, target);
        command
            .env("GUNGRAUN_HOME", &gungraun_home)
            .args(["--", &format!("--baseline={BASELINE}")]);
        command
    })?;
    let admission = admit(cargo, root, &plan, &head_report)?;
    let (reference_report, size_reference, protocol_reference) =
        resolve_reference_reports(cargo, root, &plan, options)?;
    let (size_base, size_head) = if root.join(SIZE_LIMIT_CONFIG).is_file() {
        let size_base = tree
            .join(SIZE_LIMIT_CONFIG)
            .is_file()
            .then(|| size_limit(root, &tree, &out.join("size-base.json")))
            .transpose()?;
        let size_head = size_limit(root, root, &out.join("size-head.json"))?;
        (size_base, Some(size_head))
    } else {
        (None, None)
    };
    let (protocol_base, protocol_head) = if protocol::has_snapshots(root) {
        let protocol_base = protocol::has_snapshots(&tree)
            .then(|| protocol::extract_tree(&tree, &out.join("protocol-base.json")))
            .transpose()?;
        let protocol_head = protocol::extract_tree(root, &out.join("protocol-head.json"))?;
        (protocol_base, Some(protocol_head))
    } else {
        (None, None)
    };
    copy_reports(root)?;
    remove_reference_tree(root)?;
    let relative = |path: &Path| path.strip_prefix(root).unwrap_or(path).to_path_buf();
    Ok(Reports {
        base: relative(&base_report),
        head: relative(&head_report),
        admission: admission.as_deref().map(relative),
        size_base: size_base.as_deref().map(relative),
        size_head: size_head.as_deref().map(relative),
        protocol_base: protocol_base.as_deref().map(relative),
        protocol_head: protocol_head.as_deref().map(relative),
        reference: reference_report.as_deref().map(relative),
        size_reference: size_reference.as_deref().map(relative),
        protocol_reference: protocol_reference.as_deref().map(relative),
    })
}

fn resolve_reference_reports(
    cargo: &OsStr,
    root: &Path,
    plan: &Plan,
    options: &RunOptions<'_>,
) -> Result<(Option<PathBuf>, Option<PathBuf>, Option<PathBuf>)> {
    let Some(reference) = plan.reference.as_ref() else {
        return Ok((None, None, None));
    };
    let out = out(root);
    let cache_path = options
        .reference_cache
        .map(Path::to_path_buf)
        .or_else(|| plan.reference_cache.clone())
        .unwrap_or_else(|| reference_cache::default_path(&plan.target_directory));
    let fingerprint = options
        .fingerprint
        .clone()
        .or_else(|| plan.fingerprint.clone())
        .unwrap_or_else(|| HostFingerprint::detect(root));
    if reference.cached {
        let entry = match reference_cache::lookup(
            &cache_path,
            &reference.commit,
            &reference.targets,
            &fingerprint,
        ) {
            Lookup::Hit(entry) => entry,
            Lookup::Miss(reason) => bail!(
                "drift.reference cache invalidated between `xtask perf build` and `xtask perf run` ({reason}); rerun `xtask perf build`"
            ),
        };
        let report = out.join("reference.jsonl");
        std::fs::write(&report, entry.jsonl_for(&reference.targets))
            .context("writing cached reference.jsonl")?;
        let size_ref = entry
            .size_json
            .as_deref()
            .map(|json| -> Result<PathBuf> {
                let path = out.join("size-reference.json");
                std::fs::write(&path, json).context("writing cached size-reference.json")?;
                Ok(path)
            })
            .transpose()?;
        let protocol_ref = entry
            .protocol_json
            .as_deref()
            .map(|json| -> Result<PathBuf> {
                let path = out.join("protocol-reference.json");
                std::fs::write(&path, json).context("writing cached protocol-reference.json")?;
                Ok(path)
            })
            .transpose()?;
        return Ok((Some(report), size_ref, protocol_ref));
    }
    let (reference_report, measured_by_target) = measure_reference(cargo, root, plan, reference)?;
    let size_reference = if root.join(SIZE_LIMIT_CONFIG).is_file()
        && reference_tree(root).join(SIZE_LIMIT_CONFIG).is_file()
    {
        Some(size_limit(
            root,
            &reference_tree(root),
            &out.join("size-reference.json"),
        )?)
    } else {
        None
    };
    let protocol_reference =
        if protocol::has_snapshots(root) && protocol::has_snapshots(&reference_tree(root)) {
            Some(protocol::extract_tree(
                &reference_tree(root),
                &out.join("protocol-reference.json"),
            )?)
        } else {
            None
        };
    let size_json = size_reference
        .as_deref()
        .map(std::fs::read_to_string)
        .transpose()
        .context("reading size-reference.json for cache")?;
    let protocol_json = protocol_reference
        .as_deref()
        .map(std::fs::read_to_string)
        .transpose()
        .context("reading protocol-reference.json for cache")?;
    reference_cache::merge_and_save(
        &cache_path,
        &reference.commit,
        &fingerprint,
        measured_by_target,
        reference.absent_targets.clone(),
        size_json,
        protocol_json,
    )?;
    Ok((Some(reference_report), size_reference, protocol_reference))
}

/// Measures the `side`'s `targets` as many at once as the host has cores, each
/// into a report of its own, then appends the reports to `report` in the
/// order of `targets`: concurrent writers to one file could interleave
/// their summaries. A failed measurement stops the others. Returns each
/// target's raw JSONL chunk for additive caching.
fn measure_at_once(
    side: &str,
    targets: &[String],
    report: &Path,
    command: impl Fn(&str) -> Command,
) -> Result<BTreeMap<String, String>> {
    let workers = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    measure_at_once_with_workers(side, targets, report, workers, command)
}

fn measure_at_once_with_workers(
    side: &str,
    targets: &[String],
    report: &Path,
    workers: usize,
    command: impl Fn(&str) -> Command,
) -> Result<BTreeMap<String, String>> {
    let folder = report.with_extension("parts");
    if folder.exists() {
        std::fs::remove_dir_all(&folder)
            .with_context(|| format!("removing {}", folder.display()))?;
    }
    std::fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
    let workers = workers.max(1);
    let mut parts = Vec::with_capacity(targets.len());
    let mut runs = Runs::default();
    for (index, target) in targets.iter().enumerate() {
        if runs.running.len() >= workers {
            runs.wait_oldest()?;
        }
        let part = folder.join(format!("{index}.jsonl"));
        File::create(&part).with_context(|| format!("creating {}", part.display()))?;
        let what = format!("measuring the {side}'s {target}");
        let child = spawn_measured(&mut command(target), &part, &what)?;
        runs.running.push_back((child, what));
        parts.push((target, part));
    }
    while !runs.running.is_empty() {
        runs.wait_oldest()?;
    }
    let mut by_target = BTreeMap::new();
    let mut out = std::fs::OpenOptions::new()
        .append(true)
        .open(report)
        .with_context(|| format!("opening {}", report.display()))?;
    for (target, part) in &parts {
        let chunk =
            std::fs::read_to_string(part).with_context(|| format!("reading {}", part.display()))?;
        out.write_all(chunk.as_bytes())
            .with_context(|| format!("appending {}", part.display()))?;
        if !chunk.is_empty() && !chunk.ends_with('\n') {
            out.write_all(b"\n")
                .with_context(|| format!("appending newline after {}", part.display()))?;
        }
        by_target.insert((*target).clone(), chunk);
    }
    std::fs::remove_dir_all(&folder).with_context(|| format!("removing {}", folder.display()))?;
    Ok(by_target)
}

/// Measures the reference's targets in parallel (bounded to host cores) and
/// returns both their combined report and per-target raw JSONL chunks for
/// additive host-local caching: gungraun's `new` is the reference's figure,
/// so a folder of its own holds no baseline.
fn measure_reference(
    cargo: &OsStr,
    root: &Path,
    plan: &Plan,
    reference: &Reference,
) -> Result<(PathBuf, BTreeMap<String, String>)> {
    let out = out(root);
    let report = out.join("reference.jsonl");
    File::create(&report).context("creating reference.jsonl")?;
    let gungraun_home = std::path::absolute(out.join("gungraun-reference"))
        .context("resolving gungraun's folder")?;
    let target_directory = plan.target_directory.join(REFERENCE_TARGET);
    let tree = reference_tree(root);
    let by_target = measure_at_once("reference", &reference.targets, &report, |target| {
        let mut command = cargo_bench(cargo, &tree, &target_directory, target);
        command.env("GUNGRAUN_HOME", &gungraun_home).arg("--");
        command
    })?;
    Ok((report, by_target))
}

/// Runs each head target that holds a benchmark the base lacks 20 more
/// times, one report and one gungraun folder a run of a target, several
/// runs at once, and returns the reports' folder, or `None` when no
/// benchmark is new.
fn admit(cargo: &OsStr, root: &Path, plan: &Plan, head_report: &Path) -> Result<Option<PathBuf>> {
    let new_targets: BTreeSet<String> = gungraun::read(&[head_report])?
        .into_iter()
        .filter(|measured| measured.base.is_none())
        .filter_map(|measured| {
            let (package, rest) = measured.subject.split_once('/')?;
            let file = rest.split("::").next()?;
            Some(format!("{package}/{file}"))
        })
        .filter(|target| plan.head_targets.contains(target))
        .collect();
    if new_targets.is_empty() {
        return Ok(None);
    }
    let folder = out(root).join("admission");
    std::fs::create_dir_all(&folder).context("creating the admission folder")?;
    let gungraun_homes = std::path::absolute(out(root).join("admission-gungraun"))
        .context("resolving gungraun's admission folder")?;
    let workers = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let mut runs = Runs::default();
    for run in 1..=budget::ADMISSION_RUNS {
        for (index, target) in new_targets.iter().enumerate() {
            if runs.running.len() >= workers {
                runs.wait_oldest()?;
            }
            let name = format!("run-{run:02}-{index}");
            let report = folder.join(format!("{name}.jsonl"));
            File::create(&report).context("creating an admission report")?;
            let what = format!("admission run {run} of {target}");
            let child = spawn_measured(
                cargo_bench(cargo, root, &plan.target_directory, target)
                    .env("GUNGRAUN_HOME", gungraun_homes.join(&name))
                    .arg("--"),
                &report,
                &what,
            )?;
            runs.running.push_back((child, what));
        }
    }
    while !runs.running.is_empty() {
        runs.wait_oldest()?;
    }
    Ok(Some(folder))
}

/// The admission runs still running, oldest first. Dropped before they all
/// finished (a run failed), it stops the others.
#[derive(Default)]
struct Runs {
    running: VecDeque<(Child, String)>,
}

impl Runs {
    fn wait_oldest(&mut self) -> Result<()> {
        let Some((mut child, what)) = self.running.pop_front() else {
            return Ok(());
        };
        let status = child.wait().with_context(|| format!("{what}: waiting"))?;
        if !status.success() {
            bail!("{what} failed with {status}");
        }
        Ok(())
    }
}

impl Drop for Runs {
    fn drop(&mut self) {
        for (child, _) in &mut self.running {
            // A run that already ended has nothing to stop.
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Runs size-limit in `folder` (the head's workspace or the base's tree),
/// with the head's installed packages, and writes its JSON report.
fn size_limit(root: &Path, folder: &Path, report: &Path) -> Result<PathBuf> {
    let root_abs =
        std::fs::canonicalize(root).with_context(|| format!("resolving {}", root.display()))?;
    let folder_abs =
        std::fs::canonicalize(folder).with_context(|| format!("resolving {}", folder.display()))?;
    let root_modules = root_abs.join("node_modules");
    if folder_abs != root_abs {
        link_node_modules(&root_modules, &folder_abs.join("node_modules"))?;
    }
    let output = Command::new(root_modules.join(".bin/size-limit"))
        .arg("--json")
        .current_dir(&folder_abs)
        .stderr(Stdio::inherit())
        .output()
        .context("running size-limit")?;
    // size-limit exits non-zero when an entry passes its own `limit`; the
    // report is still whole, and `compare` holds the limits.
    let _: serde_json::Value = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("size-limit wrote no JSON report in {}", folder.display()))?;
    std::fs::write(report, &output.stdout)
        .with_context(|| format!("writing {}", report.display()))?;
    Ok(report.to_path_buf())
}

fn link_node_modules(root_modules: &Path, modules: &Path) -> Result<()> {
    match std::fs::symlink_metadata(modules) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if std::fs::read_link(modules).ok().as_deref() == Some(root_modules) {
                return Ok(());
            }
            std::fs::remove_file(modules)
                .with_context(|| format!("removing stale symlink {}", modules.display()))?;
        }
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("inspecting {}", modules.display()));
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root_modules, modules)
            .context("linking the head's node_modules into the base")?;
        Ok(())
    }
    #[cfg(not(unix))]
    bail!("size-limit on the base needs a Unix host to link node_modules")
}

/// Copies every report into the JUnit folder the job uploads.
fn copy_reports(root: &Path) -> Result<()> {
    let out = out(root);
    let junit = root.join(JUNIT).join("perf");
    std::fs::create_dir_all(&junit).context("creating target/junit/perf")?;
    for name in [
        "base.jsonl",
        "head.jsonl",
        "size-base.json",
        "size-head.json",
        "protocol-base.json",
        "protocol-head.json",
        "reference.jsonl",
        "size-reference.json",
        "protocol-reference.json",
    ] {
        let from = out.join(name);
        if from.is_file() {
            std::fs::copy(&from, junit.join(name))
                .with_context(|| format!("copying {}", from.display()))?;
        }
    }
    let admission = out.join("admission");
    if admission.is_dir() {
        let to = junit.join("admission");
        std::fs::create_dir_all(&to).context("creating target/junit/perf/admission")?;
        for entry in std::fs::read_dir(&admission).context("reading the admission folder")? {
            let entry = entry?;
            std::fs::copy(entry.path(), to.join(entry.file_name()))
                .with_context(|| format!("copying {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// The workspace's `<crate>/<bench target>`s at `root`.
fn bench_targets(cargo: &OsStr, root: &Path) -> Result<BTreeSet<String>> {
    // A base from before the workspace existed has no bench target.
    if !root.join("Cargo.toml").is_file() {
        return Ok(BTreeSet::new());
    }
    Ok(metadata::packages(cargo, root)?
        .into_iter()
        .flat_map(|package| {
            package
                .targets
                .into_iter()
                .filter(|target| target.kind.iter().any(|kind| kind == "bench"))
                .map(move |target| format!("{}/{}", package.name, target.name))
        })
        .collect())
}

/// Removes the reference build's worktree, which each build checks out
/// afresh, and its record, and nothing else: the base's stays for the next
/// build, and never a repository-wide `git worktree prune`, which in the
/// container (where only this worktree is mounted) would drop the record of
/// every other unlocked worktree, whose folders it cannot see.
fn remove_reference_tree(root: &Path) -> Result<()> {
    let tree = reference_tree(root);
    if tree.exists() {
        git::text(
            root,
            &["worktree", "remove", "--force", &tree.to_string_lossy()],
        )?;
    }
    Ok(())
}

fn cargo_command(cargo: &OsStr, folder: &Path, target_directory: &Path) -> Command {
    let mut command = crate::child_cargo::command(cargo);
    command
        .current_dir(folder)
        .env("CARGO_TARGET_DIR", target_directory);
    command
}

/// Packages whose feature sets diverge from the workspace's library bench
/// crates (and from each other): `goodfetch-collie`'s `[dev-dependencies]`
/// activates `opentelemetry` and `test-util` on itself, and
/// `goodfetch-foxhound/executable` enables `reqwest/json` (absent from
/// `goodfetch-dev-workspace-hack` and `goodfetch-fetch-tier`) and, on older
/// reference commits without `goodfetch-dev-workspace-hack`, pulls
/// `tokio/{rt-multi-thread,signal}` and `opentelemetry/logs` into library
/// crates. Always partitioning `goodfetch-foxhound` and `goodfetch-collie`
/// away from library bench crates (up to 3 feature-isolated partitions) keeps
/// every batched `--no-run` build's feature set identical to per-target
/// `perf run` invocations.
const COLLIE_PACKAGE: &str = "goodfetch-collie";
const FOXHOUND_PACKAGE: &str = "goodfetch-foxhound";

/// Groups `targets` (`<crate>/<bench>`) into batched `cargo bench --no-run`
/// commands so all targets of a tree compile and thin-LTO-link in parallel
/// without building unused lib bench harnesses (as `--benches` would),
/// without cross-contaminating features between library crates,
/// `goodfetch-foxhound`, and `goodfetch-collie`, and without compiling
/// unselected Cartesian-product benches on asymmetric target lists.
fn cargo_bench_batches(
    cargo: &OsStr,
    folder: &Path,
    target_directory: &Path,
    targets: &[String],
) -> Vec<(String, Command)> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut lib_by_pkg: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut foxhound_by_pkg: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut collie_by_pkg: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for target in targets {
        let (package, bench) = target.split_once('/').unwrap_or((target, target));
        let partition = match package {
            FOXHOUND_PACKAGE => &mut foxhound_by_pkg,
            COLLIE_PACKAGE => &mut collie_by_pkg,
            _ => &mut lib_by_pkg,
        };
        partition.entry(package).or_default().insert(bench);
    }
    let mut batches = Vec::new();
    for partition in [lib_by_pkg, foxhound_by_pkg, collie_by_pkg] {
        let mut by_benches: BTreeMap<BTreeSet<&str>, BTreeSet<&str>> = BTreeMap::new();
        for (package, benches) in partition {
            by_benches.entry(benches).or_default().insert(package);
        }
        for (benches, packages) in by_benches {
            batches.push(cargo_bench_batch(
                cargo,
                folder,
                target_directory,
                &packages,
                &benches,
            ));
        }
    }
    batches
}

fn cargo_bench_batch(
    cargo: &OsStr,
    folder: &Path,
    target_directory: &Path,
    packages: &BTreeSet<&str>,
    benches: &BTreeSet<&str>,
) -> (String, Command) {
    let mut command = cargo_command(cargo, folder, target_directory);
    command.args(["bench", "--locked"]);
    for package in packages {
        command.args(["--package", package]);
    }
    if !packages.contains(BENCH_FEATURE_UNIFIER_PACKAGE)
        && folder.join(BENCH_FEATURE_UNIFIER_MANIFEST).is_file()
    {
        command.args(["--package", BENCH_FEATURE_UNIFIER_PACKAGE]);
    }
    for bench in benches {
        command.args(["--bench", bench]);
    }
    command.arg("--no-run");
    let count = packages.len() * benches.len();
    let label = if count == 1 {
        let package = packages.iter().next().copied().unwrap_or_default();
        let bench = benches.iter().next().copied().unwrap_or_default();
        format!("{package}/{bench}")
    } else {
        format!(
            "{count} targets ({})",
            packages.iter().copied().collect::<Vec<_>>().join(", ")
        )
    };
    (label, command)
}

/// `cargo bench` of one `<crate>/<bench target>`, with the `bench` profile.
///
/// When the workspace at `folder` includes [`BENCH_FEATURE_UNIFIER_PACKAGE`],
/// selects it alongside `package` so Cargo resolver 3 unifies features identically
/// with `xtask counts --deep` and `[head]` reuses its warm `--profile bench`
/// artifacts.
fn cargo_bench(cargo: &OsStr, folder: &Path, target_directory: &Path, target: &str) -> Command {
    let (package, bench) = target.split_once('/').unwrap_or((target, target));
    let mut command = cargo_command(cargo, folder, target_directory);
    command.args(["bench", "--locked", "--package", package]);
    if package != BENCH_FEATURE_UNIFIER_PACKAGE
        && folder.join(BENCH_FEATURE_UNIFIER_MANIFEST).is_file()
    {
        command.args(["--package", BENCH_FEATURE_UNIFIER_PACKAGE]);
    }
    command.args(["--bench", bench]);
    command
}

/// Starts `command` with gungraun's JSON output, appending its stdout to
/// `report`.
fn spawn_measured(command: &mut Command, report: &Path, what: &str) -> Result<Child> {
    gungraun_output(command, report)?
        .spawn()
        .with_context(|| format!("{what}: starting"))
}

/// `command` set up to write gungraun's JSON summaries to the end of
/// `report`.
pub(crate) fn gungraun_output<'command>(
    command: &'command mut Command,
    report: &Path,
) -> Result<&'command mut Command> {
    let file = std::fs::OpenOptions::new()
        .append(true)
        .open(report)
        .with_context(|| format!("opening {}", report.display()))?;
    Ok(command
        .env("GUNGRAUN_OUTPUT_FORMAT", "json")
        .env("GUNGRAUN_NOSUMMARY", "true")
        // A container's default seccomp profile refuses the personality
        // call that turns ASLR off, which only Callgrind's cache simulation
        // is sensitive to; no gated figure uses it, and admission catches
        // any spread.
        .env("GUNGRAUN_ALLOW_ASLR", "yes")
        .stdout(file))
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
