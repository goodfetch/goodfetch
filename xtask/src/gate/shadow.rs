//! Shadow per-step and per-member content-addressed input keys (`R5`, spec
//! `#4342` / `#4349`).
//!
//! Computes deterministic SHA-256 content keys for every gate step and member
//! unit from its declared inputs and records them alongside actual observed
//! verdicts in an isolated `<records>/shadow/` store. Shadow keys and
//! comparisons are strictly observational: they never alter `plan` actions,
//! step execution, signed gate records (`.tsv`/`.plan`), or `verify` verdicts,
//! and any shadow I/O or comparison error degrades to a stderr diagnostic.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use sha2::{Digest as _, Sha256};

use super::evidence::RustInputs;
use super::host::FingerprintInput;
use super::plan::{self, Layer, Status, UNOWNED, short, unit};
use super::runs::RecordKey;
use super::steps::{self, Form, Reach, Step};
use crate::affected::{Kind, RepoPath, WorkspaceMembers};
use crate::{git, output};

const SHADOW_KEY_VERSION: &str = "goodfetch-gate-shadow-key-v1";
const SHADOW_PLAN_VERSION: &str = "1";
const SHADOW_DIR: &str = "shadow";
const SHADOW_PLANS_DIR: &str = "plans";
const SHADOW_VERDICTS_FILE: &str = "verdicts.tsv";

/// Validated 64-character lowercase hex SHA-256 shadow content key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ShadowKey(String);

impl ShadowKey {
    /// Parses a 64-character lowercase hexadecimal SHA-256 shadow key.
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        ensure!(
            raw.len() == 64
                && raw
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
            "invalid shadow key {raw:?}: expected 64 lowercase hexadecimal characters"
        );
        Ok(Self(raw.to_owned()))
    }

    #[cfg(test)]
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ShadowKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Result of comparing an observed `(unit, shadow_key, status)` against prior
/// shadow verdict entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShadowMatch {
    /// No prior shadow verdict recorded for `(unit, shadow_key)`.
    Miss,
    /// Prior shadow verdict(s) for `(unit, shadow_key)` agree with `status`.
    Hit { prior_head: String },
    /// Identical `(unit, shadow_key)` produced a disagreeing verdict (e.g.,
    /// prior `pass` vs current `fail`), indicating an undeclared input or
    /// non-determinism.
    FalseHit {
        prior_status: Status,
        prior_head: String,
    },
}

impl ShadowMatch {
    const fn kind_str(&self) -> &'static str {
        match self {
            Self::Miss => "miss",
            Self::Hit { .. } => "hit",
            Self::FalseHit { .. } => "false-hit",
        }
    }
}

/// One persisted row in `<records>/shadow/verdicts.tsv`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShadowEntry {
    pub(crate) recorded_at: u64,
    pub(crate) head: String,
    pub(crate) form: String,
    pub(crate) unit: String,
    pub(crate) key: ShadowKey,
    pub(crate) status: Status,
    pub(crate) comparison: ShadowMatch,
}

/// Per-run table of computed shadow keys persisted under
/// `<records>/shadow/plans/<stem>.tsv`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShadowPlan {
    pub(crate) head: String,
    pub(crate) tree: String,
    pub(crate) base: String,
    pub(crate) form: String,
    pub(crate) host: String,
    pub(crate) keys: BTreeMap<String, ShadowKey>,
}

/// One detected shadow disagreement (`FalseHit`) where identical declared
/// inputs yielded a different actual verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Disagreement {
    pub(crate) unit: String,
    pub(crate) key: ShadowKey,
    pub(crate) prior_status: Status,
    pub(crate) current_status: Status,
    pub(crate) prior_head: String,
    pub(crate) current_head: String,
}

/// Aggregated shadow telemetry for a recorded step.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TelemetrySummary {
    pub(crate) hits: usize,
    pub(crate) misses: usize,
    pub(crate) false_hits: usize,
    pub(crate) disagreements: Vec<Disagreement>,
    pub(crate) warnings: Vec<String>,
}

/// Sorted snapshot of tracked `(repo_path, git_blob_oid)` entries for a tree.
#[derive(Clone, Debug, Default)]
pub(crate) struct TreeSnapshot {
    entries: Vec<(String, String)>,
}

impl TreeSnapshot {
    /// Reads every tracked blob `(path, oid)` in `tree` with a single
    /// `git ls-tree -r -z` invocation.
    pub(crate) fn from_git(root: &Path, tree: &str) -> Result<Self> {
        let raw = git::bytes(root, &["ls-tree", "-r", "-z", tree])
            .with_context(|| format!("listing tracked tree blobs for {tree}"))?;
        let text = String::from_utf8(raw).context("git ls-tree output is not UTF-8")?;
        let mut entries = Vec::new();
        for record in text.split('\0').filter(|entry| !entry.is_empty()) {
            let Some((meta, path)) = record.split_once('\t') else {
                bail!("malformed git ls-tree entry: {record:?}");
            };
            let mut parts = meta.split_whitespace();
            let _mode = parts.next();
            let _kind = parts.next();
            let Some(oid) = parts.next() else {
                bail!("malformed git ls-tree metadata: {meta:?}");
            };
            entries.push((path.to_owned(), oid.to_owned()));
        }
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(Self { entries })
    }

    /// Pure constructor from a map of `(repo_path -> blob_oid)`.
    #[cfg(test)]
    pub(crate) fn from_entries(map: BTreeMap<String, String>) -> Self {
        Self {
            entries: map.into_iter().collect(),
        }
    }

    /// Returns the tracked git blob OID for `path`, if present.
    pub(crate) fn blob(&self, path: &str) -> Option<&str> {
        self.entries
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(path))
            .ok()
            .map(|idx| self.entries[idx].1.as_str())
    }

    /// Appends every tracked `(path, oid)` equal to or nested inside `prefix`.
    pub(crate) fn collect_under<'a>(&'a self, prefix: &str, out: &mut Vec<(&'a str, &'a str)>) {
        let trimmed = prefix.trim_end_matches('/');
        if trimmed.is_empty() {
            return;
        }
        let start = self
            .entries
            .partition_point(|(path, _)| path.as_str() < trimmed);
        for (path, oid) in &self.entries[start..] {
            if path == trimmed {
                out.push((path.as_str(), oid.as_str()));
            } else if let Some(rest) = path.strip_prefix(trimmed) {
                if rest.starts_with('/') {
                    out.push((path.as_str(), oid.as_str()));
                } else if rest.as_bytes().first().is_some_and(|&byte| byte > b'/') {
                    break;
                }
            } else {
                break;
            }
        }
    }

    /// Appends root runner config files (`vitest.config.*`, `playwright.config.*`)
    /// tracked in this tree.
    fn collect_root_ts_configs<'a>(&'a self, out: &mut Vec<(&'a str, &'a str)>) {
        for (path, oid) in &self.entries {
            if !path.contains('/')
                && (path.starts_with("vitest.config.") || path.starts_with("playwright.config."))
            {
                out.push((path.as_str(), oid.as_str()));
            }
        }
    }

    /// Computes the deterministic SHA-256 digest of all tracked files in
    /// `GATE_INPUTS` that are NOT carved out by `NARROWED` or
    /// `ZERO_STEP_NARROWED`.
    pub(crate) fn shared_gate_inputs_digest(&self) -> String {
        let mut hasher = Sha256::new();
        for (path, oid) in &self.entries {
            let repo_path = RepoPath::new(path.as_str());
            if plan::is_gate_input_path(&repo_path) && plan::narrowed(&repo_path).is_none() {
                hash_kv(&mut hasher, "shared", path, oid);
            }
        }
        format!("{:x}", hasher.finalize())
    }
}

/// Complete declared inputs used to derive one unit's deterministic SHA-256
/// shadow content key.
pub(crate) struct DeclaredKeyInputs<'a> {
    pub(crate) step: Step,
    pub(crate) member: Option<&'a str>,
    pub(crate) form: Form,
    pub(crate) layer: Layer,
    pub(crate) head: &'a str,
    pub(crate) base: &'a str,
    pub(crate) tree: &'a str,
    pub(crate) shuffled: bool,
    pub(crate) host_fingerprint: &'a str,
    pub(crate) host_inputs: &'a [FingerprintInput],
    pub(crate) shared_gate_inputs_digest: &'a str,
    pub(crate) narrowed_blobs: Vec<(&'a str, &'a str)>,
    pub(crate) source_blobs: Vec<(&'a str, &'a str)>,
    pub(crate) dep_info_digests: Vec<(&'a str, String)>,
}

/// Computes the deterministic SHA-256 [`ShadowKey`] from `inputs`.
pub(crate) fn compute_key(inputs: &DeclaredKeyInputs<'_>) -> ShadowKey {
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "schema", SHADOW_KEY_VERSION);
    hash_field(&mut hasher, "unit", &unit(inputs.step, inputs.member));
    hash_field(&mut hasher, "step", inputs.step.name());
    hash_field(&mut hasher, "member", inputs.member.unwrap_or(""));
    hash_field(&mut hasher, "form", inputs.form.name());
    hash_field(&mut hasher, "reach", &reach_label(inputs.step.reach()));
    for arg in steps::just(inputs.step, inputs.form) {
        hash_field(&mut hasher, "just_arg", arg);
    }

    if inputs.step.reads_the_base() || inputs.step.reads_the_commits() {
        hash_field(&mut hasher, "base", inputs.base);
    }
    if matches!(inputs.step.reach(), Reach::Always) {
        hash_field(&mut hasher, "head", inputs.head);
    }
    let tree_ordered = inputs.step.orders_by_the_head()
        && (inputs.form != Form::T2 || inputs.layer == Layer::Release)
        && inputs.shuffled;
    if matches!(inputs.step.reach(), Reach::Always | Reach::Tree) || tree_ordered {
        hash_field(&mut hasher, "tree", inputs.tree);
    }

    if inputs.host_inputs.is_empty() {
        hash_field(&mut hasher, "host_fingerprint", inputs.host_fingerprint);
    } else {
        let mut sorted_host: Vec<(&str, &str)> = inputs
            .host_inputs
            .iter()
            .map(|entry| (entry.name.as_str(), entry.digest.as_str()))
            .collect();
        sorted_host.sort_unstable();
        sorted_host.dedup();
        for (name, digest) in sorted_host {
            hash_kv(&mut hasher, "host_input", name, digest);
        }
    }

    hash_field(
        &mut hasher,
        "shared_gate_inputs",
        inputs.shared_gate_inputs_digest,
    );

    hash_sorted_pairs(&mut hasher, "narrowed", &inputs.narrowed_blobs);
    hash_sorted_pairs(&mut hasher, "source", &inputs.source_blobs);

    let mut dep_info: Vec<(&str, &str)> = inputs
        .dep_info_digests
        .iter()
        .map(|(path, digest)| (*path, digest.as_str()))
        .collect();
    dep_info.sort_unstable();
    dep_info.dedup();
    for (path, digest) in dep_info {
        hash_kv(&mut hasher, "dep_info", path, digest);
    }

    ShadowKey(format!("{:x}", hasher.finalize()))
}

fn reach_label(reach: Reach) -> String {
    match reach {
        Reach::Always => "always".to_owned(),
        Reach::Tree => "tree".to_owned(),
        Reach::Crates => "crates".to_owned(),
        Reach::Members => "members".to_owned(),
        Reach::Job(job) => format!("job:{}", job.id()),
    }
}

fn hash_field(hasher: &mut Sha256, tag: &str, value: &str) {
    hasher.update((tag.len() as u64).to_le_bytes());
    hasher.update(tag.as_bytes());
    hasher.update(b":");
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
    hasher.update(b"\n");
}

fn hash_kv(hasher: &mut Sha256, tag: &str, key: &str, value: &str) {
    hasher.update((tag.len() as u64).to_le_bytes());
    hasher.update(tag.as_bytes());
    hasher.update(b":");
    hasher.update((key.len() as u64).to_le_bytes());
    hasher.update(key.as_bytes());
    hasher.update(b"=");
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
    hasher.update(b"\n");
}

fn hash_sorted_pairs(hasher: &mut Sha256, tag: &str, pairs: &[(&str, &str)]) {
    let mut sorted = pairs.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    for (path, digest) in sorted {
        hash_kv(hasher, tag, path, digest);
    }
}

/// Workspace context passed from `xtask gate plan` to compute the full
/// [`ShadowPlan`] for a planned run.
pub(crate) struct PlanShadowContext<'a> {
    pub(crate) root: &'a Path,
    pub(crate) head: &'a str,
    pub(crate) tree: &'a str,
    pub(crate) base: &'a str,
    pub(crate) form: Form,
    pub(crate) layer: Layer,
    pub(crate) host_fingerprint: &'a str,
    pub(crate) host_inputs: &'a [FingerprintInput],
    pub(crate) workspace: &'a WorkspaceMembers,
    pub(crate) members: &'a BTreeSet<String>,
    pub(crate) shuffled: &'a BTreeSet<String>,
    pub(crate) unowned: &'a [String],
    pub(crate) rust_inputs: Option<&'a RustInputs>,
}

/// Computes the deterministic [`ShadowPlan`] for every step and member unit of
/// the planned run.
pub(crate) fn compute_plan(ctx: &PlanShadowContext<'_>) -> Result<ShadowPlan> {
    let snapshot = TreeSnapshot::from_git(ctx.root, ctx.tree)?;
    let shared_digest = snapshot.shared_gate_inputs_digest();
    let member_sources = precompute_member_sources(ctx, &snapshot);
    let member_dep_info = precompute_member_dep_info(ctx, &snapshot);
    let crate_sources = collect_crate_sources(ctx.workspace, &snapshot);
    let all_crate_dep_info =
        collect_all_crate_dep_info(ctx.workspace, ctx.rust_inputs, ctx.root, &snapshot);

    let mut keys = BTreeMap::new();
    for step in Step::ALL {
        if step.per_member() {
            for member in ctx.members {
                let narrowed_blobs = collect_narrowed_blobs(step, Some(member), &snapshot);
                let source_blobs = member_sources.get(member).cloned().unwrap_or_default();
                let dep_info_digests = member_dep_info.get(member).cloned().unwrap_or_default();
                let key = compute_key(&DeclaredKeyInputs {
                    step,
                    member: Some(member),
                    form: ctx.form,
                    layer: ctx.layer,
                    head: ctx.head,
                    base: ctx.base,
                    tree: ctx.tree,
                    shuffled: ctx.shuffled.contains(member),
                    host_fingerprint: ctx.host_fingerprint,
                    host_inputs: ctx.host_inputs,
                    shared_gate_inputs_digest: &shared_digest,
                    narrowed_blobs,
                    source_blobs,
                    dep_info_digests,
                });
                keys.insert(unit(step, Some(member)), key);
            }
        } else {
            let narrowed_blobs = collect_narrowed_blobs(step, None, &snapshot);
            let (source_blobs, dep_info_digests) = match step.reach() {
                Reach::Crates => (crate_sources.clone(), all_crate_dep_info.clone()),
                Reach::Job(job) => (
                    collect_job_sources(ctx.workspace, job, &snapshot),
                    collect_job_dep_info(ctx.workspace, job, ctx.rust_inputs, ctx.root, &snapshot),
                ),
                Reach::Always | Reach::Tree | Reach::Members => (Vec::new(), Vec::new()),
            };
            let key = compute_key(&DeclaredKeyInputs {
                step,
                member: None,
                form: ctx.form,
                layer: ctx.layer,
                head: ctx.head,
                base: ctx.base,
                tree: ctx.tree,
                shuffled: false,
                host_fingerprint: ctx.host_fingerprint,
                host_inputs: ctx.host_inputs,
                shared_gate_inputs_digest: &shared_digest,
                narrowed_blobs,
                source_blobs,
                dep_info_digests,
            });
            keys.insert(unit(step, None), key);
        }
    }

    Ok(ShadowPlan {
        head: ctx.head.to_owned(),
        tree: ctx.tree.to_owned(),
        base: ctx.base.to_owned(),
        form: ctx.form.name().to_owned(),
        host: ctx.host_fingerprint.to_owned(),
        keys,
    })
}

fn collect_narrowed_blobs<'a>(
    step: Step,
    member: Option<&str>,
    snapshot: &'a TreeSnapshot,
) -> Vec<(&'a str, &'a str)> {
    let mut blobs = Vec::new();
    for path in plan::narrowed_paths_for(step, member) {
        snapshot.collect_under(path, &mut blobs);
    }
    blobs
}

fn collect_crate_sources<'a>(
    workspace: &WorkspaceMembers,
    snapshot: &'a TreeSnapshot,
) -> Vec<(&'a str, &'a str)> {
    let mut blobs = Vec::new();
    for (name, kind) in workspace.all() {
        if kind == Kind::Crate
            && let Some(folder) = workspace.folder(&name)
        {
            snapshot.collect_under(&folder, &mut blobs);
        }
    }
    blobs
}

fn collect_job_sources<'a>(
    workspace: &WorkspaceMembers,
    job: crate::affected::Job,
    snapshot: &'a TreeSnapshot,
) -> Vec<(&'a str, &'a str)> {
    let mut blobs = Vec::new();
    for path in workspace.job_input_paths(job) {
        snapshot.collect_under(&path, &mut blobs);
    }
    if job == crate::affected::Job::Docs {
        blobs.retain(|(path, _)| {
            !crate::affected::UNPUBLISHED_DOCS_FOLDERS
                .iter()
                .any(|folder| path.starts_with(folder))
        });
    }
    blobs
}

fn precompute_member_sources<'a>(
    ctx: &PlanShadowContext<'_>,
    snapshot: &'a TreeSnapshot,
) -> BTreeMap<String, Vec<(&'a str, &'a str)>> {
    let mut by_member = BTreeMap::new();
    for member in ctx.members {
        let mut blobs = Vec::new();
        if member == UNOWNED {
            for path in ctx.unowned {
                snapshot.collect_under(path, &mut blobs);
            }
            for (name, _) in ctx.workspace.all() {
                if let Some(folder) = ctx.workspace.folder(&name) {
                    snapshot.collect_under(&folder, &mut blobs);
                }
            }
            snapshot.collect_root_ts_configs(&mut blobs);
        } else {
            for folder in ctx.workspace.transitive_dependency_folders(member) {
                snapshot.collect_under(&folder, &mut blobs);
            }
            if ctx.workspace.kind(member) == Some(Kind::TypeScript) {
                snapshot.collect_root_ts_configs(&mut blobs);
            }
        }
        by_member.insert(member.clone(), blobs);
    }
    by_member
}

fn resolve_dep_info_paths<'a>(
    paths: BTreeSet<&'a str>,
    root: &Path,
    snapshot: &TreeSnapshot,
) -> Vec<(&'a str, String)> {
    paths
        .into_iter()
        .map(|path| {
            let digest = if let Some(oid) = snapshot.blob(path) {
                format!("blob:{oid}")
            } else if let Ok(bytes) = std::fs::read(root.join(path)) {
                format!("file:{:x}", Sha256::digest(bytes))
            } else {
                "missing".to_owned()
            };
            (path, digest)
        })
        .collect()
}

fn precompute_member_dep_info<'a>(
    ctx: &PlanShadowContext<'a>,
    snapshot: &TreeSnapshot,
) -> BTreeMap<String, Vec<(&'a str, String)>> {
    let Some(rust) = ctx.rust_inputs else {
        return BTreeMap::new();
    };
    let mut by_member = BTreeMap::new();
    for member in ctx.members {
        let mut dep_paths: BTreeSet<&str> = BTreeSet::new();
        for krate in ctx.workspace.transitive_dependency_crates(member) {
            if let Some(inputs) = rust.crate_inputs(&krate) {
                dep_paths.extend(inputs.iter().map(String::as_str));
            }
        }
        if let Some(test_inputs) = rust.test_inputs(member) {
            dep_paths.extend(test_inputs.iter().map(String::as_str));
        }
        if !dep_paths.is_empty() {
            by_member.insert(
                member.clone(),
                resolve_dep_info_paths(dep_paths, ctx.root, snapshot),
            );
        }
    }
    by_member
}

fn collect_crate_dep_info_for_names<'a>(
    crates: impl IntoIterator<Item = String>,
    rust_inputs: Option<&'a RustInputs>,
    root: &Path,
    snapshot: &TreeSnapshot,
) -> Vec<(&'a str, String)> {
    let Some(rust) = rust_inputs else {
        return Vec::new();
    };
    let mut dep_paths: BTreeSet<&str> = BTreeSet::new();
    for name in crates {
        if let Some(inputs) = rust.crate_inputs(&name) {
            dep_paths.extend(inputs.iter().map(String::as_str));
        }
        if let Some(inputs) = rust.test_inputs(&name) {
            dep_paths.extend(inputs.iter().map(String::as_str));
        }
    }
    resolve_dep_info_paths(dep_paths, root, snapshot)
}

fn collect_all_crate_dep_info<'a>(
    workspace: &WorkspaceMembers,
    rust_inputs: Option<&'a RustInputs>,
    root: &Path,
    snapshot: &TreeSnapshot,
) -> Vec<(&'a str, String)> {
    let crates = workspace
        .all()
        .filter_map(|(name, kind)| (kind == Kind::Crate).then_some(name));
    collect_crate_dep_info_for_names(crates, rust_inputs, root, snapshot)
}

fn collect_job_dep_info<'a>(
    workspace: &WorkspaceMembers,
    job: crate::affected::Job,
    rust_inputs: Option<&'a RustInputs>,
    root: &Path,
    snapshot: &TreeSnapshot,
) -> Vec<(&'a str, String)> {
    let crates = workspace.job_dependency_crates(job);
    if crates.is_empty() {
        return Vec::new();
    }
    collect_crate_dep_info_for_names(crates, rust_inputs, root, snapshot)
}

/// Root folder for isolated shadow artifacts under `records`.
pub(crate) fn shadow_dir(records: &Path) -> PathBuf {
    records.join(SHADOW_DIR)
}

/// Path to the isolated per-run shadow plan keys file.
pub(crate) fn plan_file(records: &Path, id: &RecordKey) -> PathBuf {
    shadow_dir(records)
        .join(SHADOW_PLANS_DIR)
        .join(format!("{}.tsv", id.stem()))
}

/// Path to the isolated shadow verdict and telemetry log.
pub(crate) fn verdicts_file(records: &Path) -> PathBuf {
    shadow_dir(records).join(SHADOW_VERDICTS_FILE)
}

/// Serializes `plan` as a deterministic TSV file.
pub(crate) fn render_plan(plan: &ShadowPlan) -> String {
    let mut text = String::new();
    let _ = writeln!(text, "version\t{SHADOW_PLAN_VERSION}");
    let _ = writeln!(text, "head\t{}", plan.head);
    let _ = writeln!(text, "tree\t{}", plan.tree);
    let _ = writeln!(text, "base\t{}", plan.base);
    let _ = writeln!(text, "form\t{}", plan.form);
    let _ = writeln!(text, "host\t{}", plan.host);
    for (unit_name, key) in &plan.keys {
        let _ = writeln!(text, "key\t{unit_name}\t{key}");
    }
    text
}

/// Parses a serialized [`ShadowPlan`] file.
pub(crate) fn parse_plan(text: &str) -> Result<ShadowPlan> {
    let mut version = None;
    let mut head = None;
    let mut tree = None;
    let mut base = None;
    let mut form = None;
    let mut host = None;
    let mut keys = BTreeMap::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields.as_slice() {
            ["version", value] => version = Some(*value),
            ["head", value] => head = Some((*value).to_owned()),
            ["tree", value] => tree = Some((*value).to_owned()),
            ["base", value] => base = Some((*value).to_owned()),
            ["form", value] => form = Some((*value).to_owned()),
            ["host", value] => host = Some((*value).to_owned()),
            ["key", unit_name, key_hex] => {
                keys.insert((*unit_name).to_owned(), ShadowKey::parse(key_hex)?);
            }
            _ => bail!("malformed shadow plan line: {line:?}"),
        }
    }
    ensure!(
        version == Some(SHADOW_PLAN_VERSION),
        "unsupported shadow plan version: {version:?}"
    );
    Ok(ShadowPlan {
        head: head.context("shadow plan missing `head`")?,
        tree: tree.context("shadow plan missing `tree`")?,
        base: base.context("shadow plan missing `base`")?,
        form: form.context("shadow plan missing `form`")?,
        host: host.context("shadow plan missing `host`")?,
        keys,
    })
}

/// Writes `plan` into `<records>/shadow/plans/<stem>.tsv`.
pub(crate) fn write_plan(records: &Path, id: &RecordKey, plan: &ShadowPlan) -> Result<()> {
    let path = plan_file(records, id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(&path, render_plan(plan)).with_context(|| format!("writing {}", path.display()))
}

/// Reads the persisted [`ShadowPlan`] for `id`.
pub(crate) fn read_plan(records: &Path, id: &RecordKey) -> Result<ShadowPlan> {
    let path = plan_file(records, id);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    parse_plan(&text).with_context(|| format!("parsing {}", path.display()))
}

fn parse_status(raw: &str) -> Result<Status> {
    match raw {
        "pass" => Ok(Status::Pass),
        "fail" => Ok(Status::Fail),
        "waived" => Ok(Status::Waived),
        "not-run" => Ok(Status::NotRun),
        other => bail!("unknown shadow verdict status {other:?}"),
    }
}

fn render_entry(entry: &ShadowEntry) -> String {
    let (prior_status, prior_head) = match &entry.comparison {
        ShadowMatch::Miss => ("-", "-"),
        ShadowMatch::Hit { prior_head } => (entry.status.as_str(), prior_head.as_str()),
        ShadowMatch::FalseHit {
            prior_status,
            prior_head,
        } => (prior_status.as_str(), prior_head.as_str()),
    };
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{prior_status}\t{prior_head}\n",
        entry.recorded_at,
        entry.head,
        entry.form,
        entry.unit,
        entry.key,
        entry.status.as_str(),
        entry.comparison.kind_str(),
    )
}

fn parse_entry(line: &str) -> Result<ShadowEntry> {
    let fields: Vec<&str> = line.split('\t').collect();
    let [
        recorded_at,
        head,
        form,
        unit_name,
        key_hex,
        status,
        kind,
        prior_status,
        prior_head,
    ] = fields.as_slice()
    else {
        bail!(
            "expected 9 tab-separated shadow verdict fields, got {}",
            fields.len()
        );
    };
    let recorded_at = recorded_at
        .parse()
        .with_context(|| format!("invalid shadow timestamp {recorded_at:?}"))?;
    let key = ShadowKey::parse(key_hex)?;
    let status = parse_status(status)?;
    let comparison = match *kind {
        "miss" => ShadowMatch::Miss,
        "hit" => ShadowMatch::Hit {
            prior_head: (*prior_head).to_owned(),
        },
        "false-hit" => ShadowMatch::FalseHit {
            prior_status: parse_status(prior_status)?,
            prior_head: (*prior_head).to_owned(),
        },
        other => bail!("unknown shadow comparison kind {other:?}"),
    };
    Ok(ShadowEntry {
        recorded_at,
        head: (*head).to_owned(),
        form: (*form).to_owned(),
        unit: (*unit_name).to_owned(),
        key,
        status,
        comparison,
    })
}

/// Reads prior shadow entries from `<records>/shadow/verdicts.tsv`, collecting
/// parse warnings for any malformed lines without failing the read.
pub(crate) fn read_verdicts(records: &Path) -> Result<(Vec<ShadowEntry>, Vec<String>)> {
    let path = verdicts_file(records);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()));
        }
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        match parse_entry(line) {
            Ok(entry) => entries.push(entry),
            Err(error) => warnings.push(format!(
                "ignoring malformed shadow verdict line {} in {}: {error:#}",
                idx + 1,
                path.display()
            )),
        }
    }
    Ok((entries, warnings))
}

/// Compares `(unit_name, key, current_status)` against `prior` recorded shadow
/// entries for the same `(unit, key)`.
pub(crate) fn compare_against(
    prior: &[ShadowEntry],
    unit_name: &str,
    key: &ShadowKey,
    current_status: Status,
) -> ShadowMatch {
    let matching: Vec<&ShadowEntry> = prior
        .iter()
        .filter(|entry| entry.unit == unit_name && entry.key == *key)
        .collect();
    if matching.is_empty() {
        return ShadowMatch::Miss;
    }
    // Prioritize surfacing a prior `pass` that flipped to `fail`/`waived`.
    if !current_status.is_pass()
        && let Some(prior_pass) = matching.iter().rev().find(|entry| entry.status.is_pass())
    {
        return ShadowMatch::FalseHit {
            prior_status: prior_pass.status,
            prior_head: prior_pass.head.clone(),
        };
    }
    if let Some(disagreeing) = matching
        .iter()
        .rev()
        .find(|entry| entry.status != current_status)
    {
        return ShadowMatch::FalseHit {
            prior_status: disagreeing.status,
            prior_head: disagreeing.head.clone(),
        };
    }
    let latest = matching[matching.len() - 1];
    ShadowMatch::Hit {
        prior_head: latest.head.clone(),
    }
}

/// Compares and records shadow verdicts for `units` observed on `id` at `now`.
pub(crate) fn record_and_compare(
    records: &Path,
    id: &RecordKey,
    now: u64,
    units: &[(String, Status)],
) -> Result<TelemetrySummary> {
    let plan = read_plan(records, id)?;
    let (prior, warnings) = read_verdicts(records)?;
    let mut summary = TelemetrySummary {
        warnings,
        ..TelemetrySummary::default()
    };
    let mut buffer = String::new();
    for (unit_name, status) in units {
        if status.is_not_run() {
            continue;
        }
        let Some(key) = plan.keys.get(unit_name) else {
            summary.warnings.push(format!(
                "no planned shadow key for unit `{unit_name}` in {}",
                plan_file(records, id).display()
            ));
            continue;
        };
        let comparison = compare_against(&prior, unit_name, key, *status);
        match &comparison {
            ShadowMatch::Miss => summary.misses += 1,
            ShadowMatch::Hit { .. } => summary.hits += 1,
            ShadowMatch::FalseHit {
                prior_status,
                prior_head,
            } => {
                summary.false_hits += 1;
                summary.disagreements.push(Disagreement {
                    unit: unit_name.clone(),
                    key: key.clone(),
                    prior_status: *prior_status,
                    current_status: *status,
                    prior_head: prior_head.clone(),
                    current_head: plan.head.clone(),
                });
            }
        }
        let entry = ShadowEntry {
            recorded_at: now,
            head: plan.head.clone(),
            form: plan.form.clone(),
            unit: unit_name.clone(),
            key: key.clone(),
            status: *status,
            comparison,
        };
        buffer.push_str(&render_entry(&entry));
    }
    if !buffer.is_empty() {
        let dir = shadow_dir(records);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        output::append(&verdicts_file(records), &buffer)?;
    }
    Ok(summary)
}

/// Best-effort hook called by `xtask gate plan`: computes and writes the
/// isolated shadow plan keys file, emitting a diagnostic on any failure
/// without affecting planning or signed records.
pub(crate) fn write_plan_keys_best_effort(
    records: &Path,
    id: &RecordKey,
    ctx: &PlanShadowContext<'_>,
) {
    let result = compute_plan(ctx).and_then(|plan| write_plan(records, id, &plan));
    if let Err(error) = result {
        output::error(&format!(
            "Gate shadow: failed computing or writing shadow plan keys for {}: {error:#}",
            id.stem()
        ));
    }
}

/// Best-effort hook called by `xtask gate record`: compares and appends shadow
/// verdict telemetry, emitting diagnostics on false hits or shadow errors
/// without failing a green gate run or masking a red gate verdict.
pub(crate) fn record_step_telemetry_best_effort(
    records: &Path,
    id: &RecordKey,
    now: u64,
    step: Step,
    units: &[(String, Status)],
) {
    match record_and_compare(records, id, now, units) {
        Ok(summary) => {
            for warning in &summary.warnings {
                output::error(&format!("Gate shadow: {warning}"));
            }
            for disagreement in &summary.disagreements {
                output::error(&format!(
                    "Gate shadow [false-hit]: unit={} key={} prior={} ({}) current={} ({})",
                    disagreement.unit,
                    disagreement.key,
                    disagreement.prior_status.as_str(),
                    short(&disagreement.prior_head),
                    disagreement.current_status.as_str(),
                    short(&disagreement.current_head),
                ));
            }
            if summary.hits + summary.misses + summary.false_hits > 0 {
                output::error(&format!(
                    "Gate shadow: step={} hits={} misses={} false_hits={}",
                    step.name(),
                    summary.hits,
                    summary.misses,
                    summary.false_hits,
                ));
            }
        }
        Err(error) => {
            output::error(&format!(
                "Gate shadow: telemetry error for {} on {}: {error:#}",
                step.name(),
                id.stem()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_host_inputs() -> Vec<FingerprintInput> {
        vec![
            FingerprintInput {
                name: "probe:rustc".to_owned(),
                digest: "a".repeat(64),
            },
            FingerprintInput {
                name: "tool:just".to_owned(),
                digest: "b".repeat(64),
            },
        ]
    }

    fn base_declared<'a>(
        host_inputs: &'a [FingerprintInput],
        shared: &'a str,
    ) -> DeclaredKeyInputs<'a> {
        DeclaredKeyInputs {
            step: Step::T2Suite,
            member: Some("goodfetch-engine"),
            form: Form::T2,
            layer: Layer::Merge,
            head: "1111111111111111111111111111111111111111",
            base: "0000000000000000000000000000000000000000",
            tree: "2222222222222222222222222222222222222222",
            shuffled: false,
            host_fingerprint: "host-fp-v1",
            host_inputs,
            shared_gate_inputs_digest: shared,
            narrowed_blobs: vec![("ci/just/test.just", "blob-test-just-1")],
            source_blobs: vec![
                ("crates/goodfetch-engine/src/lib.rs", "blob-engine-1"),
                ("crates/goodfetch-protocol/src/lib.rs", "blob-proto-1"),
            ],
            dep_info_digests: vec![(
                "crates/goodfetch-engine/limits.txt",
                "blob:limits-1".to_owned(),
            )],
        }
    }

    #[test]
    fn identical_inputs_produce_identical_sha256_keys_independent_of_order() {
        let host = sample_host_inputs();
        let a = compute_key(&base_declared(&host, "shared-digest-1"));
        assert_eq!(a.as_str().len(), 64);
        assert!(ShadowKey::parse(a.as_str()).is_ok());

        // Permuting host_inputs and source_blobs order must not change the key.
        let reversed_host: Vec<FingerprintInput> = host.iter().rev().cloned().collect();
        let mut permuted = base_declared(&reversed_host, "shared-digest-1");
        permuted.source_blobs.reverse();
        let b = compute_key(&permuted);
        assert_eq!(a, b);
    }

    #[test]
    fn modifying_any_declared_input_changes_key() {
        let host = sample_host_inputs();
        let baseline = compute_key(&base_declared(&host, "shared-1"));

        // Source file change
        let mut changed = base_declared(&host, "shared-1");
        changed.source_blobs[0].1 = "blob-engine-2";
        assert_ne!(baseline, compute_key(&changed));

        // Transitive dependency change
        let mut changed = base_declared(&host, "shared-1");
        changed.source_blobs[1].1 = "blob-proto-2";
        assert_ne!(baseline, compute_key(&changed));

        // Dep-info input change
        let mut changed = base_declared(&host, "shared-1");
        changed.dep_info_digests[0].1 = "blob:limits-2".to_owned();
        assert_ne!(baseline, compute_key(&changed));

        // Narrowed CI/recipe input change
        let mut changed = base_declared(&host, "shared-1");
        changed.narrowed_blobs[0].1 = "blob-test-just-2";
        assert_ne!(baseline, compute_key(&changed));

        // Shared un-narrowed gate input change
        let changed = base_declared(&host, "shared-2");
        assert_ne!(baseline, compute_key(&changed));

        // Host/tool fingerprint input change
        let mut modified_host = sample_host_inputs();
        modified_host[0].digest = "c".repeat(64);
        assert_ne!(
            baseline,
            compute_key(&base_declared(&modified_host, "shared-1"))
        );

        // Execution form change
        let mut changed = base_declared(&host, "shared-1");
        changed.form = Form::All;
        assert_ne!(baseline, compute_key(&changed));

        // Step / member identity change
        let mut changed = base_declared(&host, "shared-1");
        changed.member = Some("goodfetch-cli");
        assert_ne!(baseline, compute_key(&changed));
    }

    #[test]
    fn tree_and_base_affect_only_steps_that_depend_on_them() {
        let host = sample_host_inputs();

        // Untouched non-Rust shuffled member in Form::T2 (N7/P12) does not
        // depend on whole-repo tree hash; in Form::All it does.
        let mut t2_ts = base_declared(&host, "shared-1");
        t2_ts.shuffled = true;
        t2_ts.form = Form::T2;
        let k1 = compute_key(&t2_ts);
        t2_ts.tree = "3333333333333333333333333333333333333333";
        assert_eq!(k1, compute_key(&t2_ts));

        t2_ts.form = Form::All;
        let all_k1 = compute_key(&t2_ts);
        t2_ts.tree = "4444444444444444444444444444444444444444";
        assert_ne!(all_k1, compute_key(&t2_ts));

        // Step that reads_the_base (Perf) changes key when base changes.
        let mut perf = base_declared(&host, "shared-1");
        perf.step = Step::Perf;
        perf.member = None;
        let perf_k1 = compute_key(&perf);
        perf.base = "9999999999999999999999999999999999999999";
        assert_ne!(perf_k1, compute_key(&perf));
    }

    #[test]
    fn shared_gate_inputs_excludes_narrowed_and_zero_step_paths() {
        let base_tree = BTreeMap::from([
            ("justfile".to_owned(), "oid-justfile-1".to_owned()),
            ("ci/just/dev.just".to_owned(), "oid-dev-1".to_owned()),
            ("ci/just/perf.just".to_owned(), "oid-perf-1".to_owned()),
            (
                "ci/deslop-please.allow".to_owned(),
                "oid-deslop-1".to_owned(),
            ),
            (
                "crates/alpha/src/lib.rs".to_owned(),
                "oid-alpha-1".to_owned(),
            ),
        ]);
        let snap1 = TreeSnapshot::from_entries(base_tree.clone());

        // Mutating zero-step narrowed or step-narrowed paths must NOT alter
        // the shared un-narrowed gate inputs digest.
        let mut mutated_narrowed = base_tree.clone();
        mutated_narrowed.insert("ci/just/dev.just".to_owned(), "oid-dev-2".to_owned());
        mutated_narrowed.insert("ci/just/perf.just".to_owned(), "oid-perf-2".to_owned());
        mutated_narrowed.insert(
            "ci/deslop-please.allow".to_owned(),
            "oid-deslop-2".to_owned(),
        );
        let snap2 = TreeSnapshot::from_entries(mutated_narrowed);
        assert_eq!(
            snap1.shared_gate_inputs_digest(),
            snap2.shared_gate_inputs_digest()
        );

        // Mutating an un-narrowed shared gate input (`justfile`) MUST alter it.
        let mut mutated_shared = base_tree;
        mutated_shared.insert("justfile".to_owned(), "oid-justfile-2".to_owned());
        let snap3 = TreeSnapshot::from_entries(mutated_shared);
        assert_ne!(
            snap1.shared_gate_inputs_digest(),
            snap3.shared_gate_inputs_digest()
        );
    }

    #[test]
    fn planted_undeclared_input_detects_false_hit_and_declaring_it_eliminates_it() {
        let temp = tempfile::tempdir().unwrap();
        let records = temp.path();
        let host = sample_host_inputs();
        let unit_name = unit(Step::T2Suite, Some("goodfetch-engine"));

        // Run 1 (commit A): planted input omitted -> pass -> Miss
        let key_a = compute_key(&base_declared(&host, "shared-1"));
        let id_a = RecordKey::for_host("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "host1");
        let plan_a = ShadowPlan {
            head: id_a.head.clone(),
            tree: "t1".to_owned(),
            base: "b1".to_owned(),
            form: "t2".to_owned(),
            host: "host1".to_owned(),
            keys: BTreeMap::from([(unit_name.clone(), key_a.clone())]),
        };
        write_plan(records, &id_a, &plan_a).unwrap();
        let s1 =
            record_and_compare(records, &id_a, 100, &[(unit_name.clone(), Status::Pass)]).unwrap();
        assert_eq!((s1.hits, s1.misses, s1.false_hits), (0, 1, 0));

        // Run 2 (commit B): identical shadow key, agreeing pass -> Hit
        let id_b = RecordKey::for_host("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "host1");
        let plan_b = ShadowPlan {
            head: id_b.head.clone(),
            keys: BTreeMap::from([(unit_name.clone(), key_a.clone())]),
            ..plan_a.clone()
        };
        write_plan(records, &id_b, &plan_b).unwrap();
        let s2 =
            record_and_compare(records, &id_b, 200, &[(unit_name.clone(), Status::Pass)]).unwrap();
        assert_eq!((s2.hits, s2.misses, s2.false_hits), (1, 0, 0));

        // Run 3 (commit C): undeclared input mutated -> step flips pass -> fail
        // under the IDENTICAL shadow key -> FalseHit detected!
        let id_c = RecordKey::for_host("cccccccccccccccccccccccccccccccccccccccc", "host1");
        let plan_c = ShadowPlan {
            head: id_c.head.clone(),
            keys: BTreeMap::from([(unit_name.clone(), key_a.clone())]),
            ..plan_a.clone()
        };
        write_plan(records, &id_c, &plan_c).unwrap();
        let s3 =
            record_and_compare(records, &id_c, 300, &[(unit_name.clone(), Status::Fail)]).unwrap();
        assert_eq!((s3.hits, s3.misses, s3.false_hits), (0, 0, 1));
        assert_eq!(s3.disagreements.len(), 1);
        assert_eq!(s3.disagreements[0].prior_status, Status::Pass);
        assert_eq!(s3.disagreements[0].current_status, Status::Fail);
        assert_eq!(s3.disagreements[0].key, key_a);

        // Run 4 & 5: declare the planted input in declared key inputs -> key
        // changes between "ok" and "broken", eliminating the shadow false hit!
        let mut declared_ok = base_declared(&host, "shared-1");
        declared_ok
            .dep_info_digests
            .push(("runtime-flag.txt", "blob:oid-ok".to_owned()));
        let key_declared_ok = compute_key(&declared_ok);

        let mut declared_broken = base_declared(&host, "shared-1");
        declared_broken
            .dep_info_digests
            .push(("runtime-flag.txt", "blob:oid-broken".to_owned()));
        let key_declared_broken = compute_key(&declared_broken);
        assert_ne!(key_declared_ok, key_declared_broken);

        let id_d = RecordKey::for_host("dddddddddddddddddddddddddddddddddddddddd", "host1");
        write_plan(
            records,
            &id_d,
            &ShadowPlan {
                head: id_d.head.clone(),
                keys: BTreeMap::from([(unit_name.clone(), key_declared_ok)]),
                ..plan_a.clone()
            },
        )
        .unwrap();
        let s4 =
            record_and_compare(records, &id_d, 400, &[(unit_name.clone(), Status::Pass)]).unwrap();
        assert_eq!((s4.hits, s4.misses, s4.false_hits), (0, 1, 0));

        let id_e = RecordKey::for_host("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee", "host1");
        write_plan(
            records,
            &id_e,
            &ShadowPlan {
                head: id_e.head.clone(),
                keys: BTreeMap::from([(unit_name.clone(), key_declared_broken)]),
                ..plan_a
            },
        )
        .unwrap();
        let s5 = record_and_compare(records, &id_e, 500, &[(unit_name, Status::Fail)]).unwrap();
        assert_eq!((s5.hits, s5.misses, s5.false_hits), (0, 1, 0));
        assert_eq!(s5.disagreements, Vec::new());
    }

    #[test]
    fn perf_job_inputs_include_testing_md_and_mutating_it_changes_perf_shadow_keys() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("invariant: xtask lives inside repo root");
        let members = WorkspaceMembers::read(std::ffi::OsStr::new("cargo"), root)
            .expect("load workspace members");
        let perf_paths = members.job_input_paths(crate::affected::Job::Perf);
        assert!(
            perf_paths.contains(crate::register::TESTING_FILE),
            "Job::Perf input paths must include TESTING.md: {perf_paths:?}"
        );

        let snap1 = TreeSnapshot::from_entries(BTreeMap::from([(
            "TESTING.md".to_owned(),
            "oid-testing-1".to_owned(),
        )]));
        let snap2 = TreeSnapshot::from_entries(BTreeMap::from([(
            "TESTING.md".to_owned(),
            "oid-testing-2".to_owned(),
        )]));
        let host = sample_host_inputs();
        for step in [Step::Counts, Step::CountsFast, Step::Perf] {
            let mut k1_in = base_declared(&host, "shared-1");
            k1_in.step = step;
            k1_in.member = None;
            k1_in.source_blobs = collect_job_sources(&members, crate::affected::Job::Perf, &snap1);
            let mut k2_in = base_declared(&host, "shared-1");
            k2_in.step = step;
            k2_in.member = None;
            k2_in.source_blobs = collect_job_sources(&members, crate::affected::Job::Perf, &snap2);
            assert_ne!(
                compute_key(&k1_in),
                compute_key(&k2_in),
                "mutating TESTING.md must change shadow key for {}",
                step.name()
            );
        }
    }

    #[test]
    fn dep_info_resolves_untracked_files_consistently_and_scopes_job_crates() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("invariant: xtask lives inside repo root");
        let members = WorkspaceMembers::read(std::ffi::OsStr::new("cargo"), root)
            .expect("load workspace members");
        let temp = tempfile::tempdir().unwrap();
        let gen_rel = "xtask/generated-dep.txt";
        let gen_abs = temp.path().join(gen_rel);
        std::fs::create_dir_all(gen_abs.parent().unwrap()).unwrap();
        std::fs::write(&gen_abs, b"generated-v1").unwrap();

        let rust_inputs = RustInputs::from_crate_inputs(BTreeMap::from([(
            "xtask".to_owned(),
            BTreeSet::from([gen_rel.to_owned()]),
        )]));
        let empty_snap = TreeSnapshot::from_entries(BTreeMap::new());

        // Untracked dep-info resolves via filesystem fallback consistently for
        // Reach::Crates (same as Reach::Members).
        let all_deps =
            collect_all_crate_dep_info(&members, Some(&rust_inputs), temp.path(), &empty_snap);
        assert!(
            all_deps
                .iter()
                .any(|(p, d)| *p == gen_rel && d.starts_with("file:")),
            "expected file:<sha256> digest for untracked dep-info, got {all_deps:?}"
        );

        // Unrelated crate (xtask) dep-info must NOT pollute Job::Miri,
        // Job::Loom, or Job::Perf shadow keys.
        for job in [
            crate::affected::Job::Miri,
            crate::affected::Job::Loom,
            crate::affected::Job::Perf,
        ] {
            let job_deps =
                collect_job_dep_info(&members, job, Some(&rust_inputs), temp.path(), &empty_snap);
            assert!(
                !job_deps.iter().any(|(p, _)| *p == gen_rel),
                "unrelated xtask dep-info must not enter {job:?} shadow key: {job_deps:?}"
            );
        }
    }
}
