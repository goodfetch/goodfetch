//! Competitor manifest, `licenses.toml`, and lockfile pin verification plus
//! canonical competitor configuration digest computation (ADR 0025; #2452, #179).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::builds::RunSources;
use super::git::{GitInspector, normalize_git_rel_path};
use super::types::{CommitSha, PublishError, PublishVersion, is_first_party_arm, sha256_prefixed};
use crate::competitor::{
    COMPETITOR_LICENSES_FILE, COMPETITOR_MANIFEST_FILE, competitor_dir_candidates,
};
use crate::identity::HostIdentity;
use crate::stats::StandingComparison;
use crate::trial_schema::Layer3TrialRecord;
use crate::views::CellThreePlusOneViews;

/// Computes the canonical configuration digest (`sha256:<hex>`) for a competitor
/// from its `competitor.toml` text and sorted crawl program files.
///
/// Strips `version`, `lockfile`, and `profiles.*.notes` from `competitor.toml`
/// and strips pinned version numbers from `Cargo.toml`, `package.json`, and
/// `pyproject.toml` (preserving dependency names, features/extras, and crawl
/// program sources) so a version bump alone never changes the digest (`#2452`, `#179`).
///
/// # Errors
///
/// Returns [`PublishError::InvalidRunData`] if `manifest_toml` is not valid TOML.
pub fn compute_config_digest_from_parts(
    manifest_toml: &str,
    program_files: &BTreeMap<String, Vec<u8>>,
) -> Result<String, PublishError> {
    let mut value: toml::Value =
        toml::from_str(manifest_toml).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing competitor manifest for config digest: {err}"),
        })?;
    if let Some(table) = value.as_table_mut() {
        table.remove("version");
        table.remove("lockfile");
        if let Some(profiles) = table
            .get_mut("profiles")
            .and_then(toml::Value::as_table_mut)
        {
            for (_, profile) in profiles.iter_mut() {
                if let Some(profile_tbl) = profile.as_table_mut() {
                    profile_tbl.remove("notes");
                }
            }
        }
    }
    let canonical_manifest =
        toml::to_string(&value).map_err(|err| PublishError::InvalidRunData {
            reason: format!("serializing canonical competitor manifest: {err}"),
        })?;

    let test_file = value
        .get("name")
        .and_then(toml::Value::as_str)
        .and_then(|name| unreferenced_test_file(name, &canonical_manifest, program_files));
    let mut payload = Vec::new();
    payload.extend_from_slice(b"competitor.toml\0");
    payload.extend_from_slice(canonical_manifest.as_bytes());
    payload.push(0);
    for (rel_path, contents) in program_files {
        if is_ignored_digest_path(rel_path) || test_file == Some(rel_path.as_str()) {
            continue;
        }
        let normalized = canonicalize_program_file(rel_path, contents);
        payload.extend_from_slice(rel_path.as_bytes());
        payload.push(0);
        payload.extend_from_slice(&normalized);
        payload.push(0);
    }
    Ok(sha256_prefixed(&payload))
}

// Exclude only the known standalone tests. Keep a file if a command or another
// source references it, including Python imports without the .py suffix.
fn unreferenced_test_file(
    name: &str,
    manifest: &str,
    files: &BTreeMap<String, Vec<u8>>,
) -> Option<&'static str> {
    let test = match name {
        "colly" => "main_test.go",
        "crawlee-js" | "playwright" | "puppeteer-stagehand" => "adapter.test.mjs",
        "crawlee-py" | "scrapy" => "adapter_checks.py",
        "firecrawl-local" => "test_build_image.py",
        "foxhound" => "handled.test.mjs",
        _ => return None,
    };
    let module = test.strip_suffix(".py").unwrap_or(test);
    let referenced = manifest.contains(module)
        || files.iter().any(|(path, bytes)| {
            path != test
                && !is_ignored_digest_path(path)
                && std::str::from_utf8(bytes).is_ok_and(|text| text.contains(module))
        });
    (!referenced).then_some(test)
}

fn is_ignored_digest_path(rel_path: &str) -> bool {
    // The disk walk can prune a directory before descending. Git lists its files.
    rel_path.split(['/', '\\']).any(|name| {
        matches!(
            name,
            "competitor.toml"
                | "Cargo.lock"
                | "pnpm-lock.yaml"
                | "package-lock.json"
                | "uv.lock"
                | "go.sum"
                | "node_modules"
                | ".venv"
                | "target"
                | "__pycache__"
                | ".git"
                | ".playwright-cli"
                | ".playwright-mcp"
        )
    })
}

fn canonicalize_program_file(rel_path: &str, contents: &[u8]) -> Vec<u8> {
    let file_name = Path::new(rel_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(rel_path);
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    match file_name {
        "Cargo.toml" => {
            canonicalize_cargo_toml(text).map_or_else(|| contents.to_vec(), String::into_bytes)
        }
        "package.json" => {
            canonicalize_package_json(text).map_or_else(|| contents.to_vec(), String::into_bytes)
        }
        "pyproject.toml" => {
            canonicalize_pyproject_toml(text).map_or_else(|| contents.to_vec(), String::into_bytes)
        }
        _ => contents.to_vec(),
    }
}

fn canonicalize_cargo_toml(text: &str) -> Option<String> {
    let mut val: toml::Value = toml::from_str(text).ok()?;
    let root = val.as_table_mut()?;
    if let Some(pkg) = root.get_mut("package").and_then(toml::Value::as_table_mut) {
        pkg.remove("version");
    }
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(deps) = root.get_mut(section).and_then(toml::Value::as_table_mut) {
            for (_, dep) in deps.iter_mut() {
                match dep {
                    toml::Value::String(ver) => "*".clone_into(ver),
                    toml::Value::Table(tbl) => {
                        tbl.remove("version");
                    }
                    _ => {}
                }
            }
        }
    }
    toml::to_string(&val).ok()
}

fn canonicalize_package_json(text: &str) -> Option<String> {
    let mut val: serde_json::Value = serde_json::from_str(text).ok()?;
    let root = val.as_object_mut()?;
    root.remove("version");
    for section in ["dependencies", "devDependencies", "optionalDependencies"] {
        if let Some(deps) = root
            .get_mut(section)
            .and_then(serde_json::Value::as_object_mut)
        {
            for ver in deps.values_mut() {
                if ver.is_string() {
                    *ver = serde_json::Value::String("*".to_owned());
                }
            }
        }
    }
    serde_json::to_string(&val).ok()
}

fn canonicalize_pyproject_toml(text: &str) -> Option<String> {
    let mut val: toml::Value = toml::from_str(text).ok()?;
    let root = val.as_table_mut()?;
    if let Some(project) = root.get_mut("project").and_then(toml::Value::as_table_mut) {
        project.remove("version");
        if let Some(deps) = project
            .get_mut("dependencies")
            .and_then(toml::Value::as_array_mut)
        {
            for dep in deps.iter_mut() {
                if let toml::Value::String(spec) = dep {
                    *spec = strip_python_dep_version(spec);
                }
            }
        }
    }
    toml::to_string(&val).ok()
}

fn strip_python_dep_version(spec: &str) -> String {
    let cut = spec
        .find(['=', '<', '>', '~', '!', ';'])
        .unwrap_or(spec.len());
    spec[..cut].trim().to_owned()
}

const PYTHON_SHARED_RUNTIME_KEY: &str = "scaffolds/python/runtime.py";
const NODE_SHARED_RUNTIME_KEY: &str = "scaffolds/node/runtime.mjs";

#[derive(Default, Deserialize)]
struct DigestRuntimeHints {
    #[serde(default)]
    ecosystem: Option<String>,
    #[serde(default)]
    run_cmd: DigestRunCmd,
}

#[derive(Default, Deserialize)]
struct DigestRunCmd {
    #[serde(default)]
    default: Vec<String>,
    #[serde(default)]
    linux: Option<Vec<String>>,
    #[serde(default)]
    macos: Option<Vec<String>>,
    #[serde(default)]
    windows: Option<Vec<String>>,
}

impl DigestRunCmd {
    fn tokens(&self) -> impl Iterator<Item = &str> {
        self.default
            .iter()
            .chain(self.linux.iter().flatten())
            .chain(self.macos.iter().flatten())
            .chain(self.windows.iter().flatten())
            .map(String::as_str)
    }

    fn references_file(&self, file_name: &str) -> bool {
        self.tokens()
            .any(|token| token.rsplit(['/', '\\']).next() == Some(file_name))
    }

    fn delegated_sources(&self) -> BTreeSet<String> {
        let mut sources = BTreeSet::new();
        for token in self.tokens() {
            let path = token.replace('\\', "/");
            let Some((slug, file)) = path
                .strip_prefix("{dir}/../")
                .and_then(|path| path.split_once('/'))
            else {
                continue;
            };
            if slug.is_empty()
                || !slug
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            {
                continue;
            }
            let program: &[&str] = match file {
                "adapter.mjs" => &["adapter.mjs", "package.json", "pnpm-workspace.yaml"],
                "adapter.py" => &["adapter.py", "pyproject.toml"],
                _ => continue,
            };
            sources.extend(
                program
                    .iter()
                    .map(|name| format!("competitors/{slug}/{name}")),
            );
        }
        sources
    }
}

// Follow the adapters' top-level imports transitively (http_frontier uses robots).
// Indented imports in service_crawl's TYPE_CHECKING block are type-only.
fn shared_python_imports(bytes: &[u8]) -> impl Iterator<Item = &'static str> + '_ {
    let source = std::str::from_utf8(bytes).unwrap_or_default();
    source.lines().filter_map(|line| {
        if line.starts_with(char::is_whitespace) {
            return None;
        }
        let mut words = line.split_whitespace();
        match (words.next()?, words.next()?) {
            ("from" | "import", "http_route") => Some("scaffolds/python/http_route.py"),
            ("from" | "import", "http_frontier") => Some("scaffolds/python/http_frontier.py"),
            ("from" | "import", "robots") => Some("scaffolds/python/robots.py"),
            ("from" | "import", "container_pod") => Some("scaffolds/http/container_pod.py"),
            ("from" | "import", "service_crawl") => Some("scaffolds/http/service_crawl.py"),
            ("from" | "import", "service_browser") => Some("scaffolds/http/service_browser.py"),
            _ => None,
        }
    })
}

/// Use one dependency walk for both the working tree and the committed program.
/// Keys are relative to goodfetch-bench in either case.
fn collect_shared_program_files(
    manifest_toml: &str,
    files: &mut BTreeMap<String, Vec<u8>>,
    mut read: impl FnMut(&str) -> Result<Option<Vec<u8>>, PublishError>,
) -> Result<(), PublishError> {
    let hints: DigestRuntimeHints = toml::from_str(manifest_toml).unwrap_or_default();
    let ecosystem = hints
        .ecosystem
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase());
    let mut pending = hints.run_cmd.delegated_sources();
    if files.contains_key("adapter.py")
        || ecosystem.as_deref() == Some("python")
        || hints.run_cmd.references_file("adapter.py")
    {
        pending.insert(PYTHON_SHARED_RUNTIME_KEY.into());
    }
    if files.contains_key("adapter.mjs")
        || ecosystem.as_deref() == Some("node")
        || hints.run_cmd.references_file("adapter.mjs")
    {
        pending.insert(NODE_SHARED_RUNTIME_KEY.into());
    }
    if let Some(adapter) = files.get("adapter.py") {
        pending.extend(shared_python_imports(adapter).map(str::to_owned));
    }
    while let Some(key) = pending.pop_first() {
        if files.contains_key(&key) {
            continue;
        }
        if let Some(bytes) = read(&key)? {
            if Path::new(&key)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
            {
                pending.extend(shared_python_imports(&bytes).map(str::to_owned));
            }
            files.insert(key, bytes);
        }
    }
    Ok(())
}

fn bench_root_for_competitor_dir(competitor_dir: &Path) -> Option<PathBuf> {
    let resolved = if competitor_dir
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        == Some("competitors")
    {
        competitor_dir.to_path_buf()
    } else {
        std::fs::canonicalize(competitor_dir).ok()?
    };
    let parent = resolved.parent()?;
    if parent.file_name().and_then(|n| n.to_str()) != Some("competitors") {
        return None;
    }
    parent.parent().map(Path::to_path_buf)
}

/// Computes the canonical configuration digest for a competitor directory on disk.
///
/// Includes `competitor.toml` (excluding `version` and `lockfile`), all crawl
/// program source files (excluding lockfiles, standalone tests, installed
/// dependencies, build output and Playwright logs),
/// shared runtimes, imported HTTP helpers and delegated adapter programs
/// under `<bench_root>/competitors/<name>`. Installed packages and lockfile
/// versions are verified separately.
///
/// # Errors
///
/// Returns [`PublishError`] if `competitor.toml` cannot be read or parsed.
pub fn compute_competitor_config_digest(competitor_dir: &Path) -> Result<String, PublishError> {
    let manifest_path = competitor_dir.join("competitor.toml");
    let manifest_toml =
        std::fs::read_to_string(&manifest_path).map_err(|source| PublishError::Io {
            path: manifest_path,
            source,
        })?;
    let mut files = BTreeMap::new();
    collect_program_files(competitor_dir, competitor_dir, &mut files)?;
    if let Some(bench_root) = bench_root_for_competitor_dir(competitor_dir) {
        collect_shared_program_files(&manifest_toml, &mut files, |key| {
            let path = bench_root.join(key);
            match std::fs::read(&path) {
                Ok(content) => Ok(Some(content)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(source) => Err(PublishError::Io { path, source }),
            }
        })?;
    }
    compute_config_digest_from_parts(&manifest_toml, &files)
}

fn collect_program_files(
    base_dir: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), PublishError> {
    let entries = std::fs::read_dir(dir).map_err(|source| PublishError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| PublishError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        paths.push(entry.path());
    }
    paths.sort();

    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_ignored_digest_path(name) {
            continue;
        }
        if path.is_dir() {
            collect_program_files(base_dir, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = std::fs::read(&path).map_err(|source| PublishError::Io {
                path: path.clone(),
                source,
            })?;
            out.insert(rel, bytes);
        }
    }
    Ok(())
}

pub(super) struct VerifiedArmInfo {
    pub(super) version: String,
    pub(super) config_digest: String,
    pub(super) manifest_path: Option<String>,
    pub(super) licenses_path: Option<String>,
}

struct ResolvedCommitArm {
    competitor_dir: String,
    manifest_rel: String,
    manifest_text: String,
    licenses_rel: Option<String>,
}

#[derive(Deserialize)]
struct MinimalCompetitorManifest {
    version: String,
    #[serde(default)]
    lockfile: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MinimalLicensesFile {
    #[serde(default)]
    package: Vec<MinimalLicenseException>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MinimalLicenseException {
    ecosystem: String,
    name: String,
    version: String,
    license: String,
    reason: String,
}

fn validate_licenses_toml(rel_path: &str, raw: &str) -> Result<(), PublishError> {
    let parsed: MinimalLicensesFile =
        toml::from_str(raw).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{rel_path}`: {err}"),
        })?;
    for (idx, pkg) in parsed.package.iter().enumerate() {
        if pkg.ecosystem.trim().is_empty()
            || pkg.name.trim().is_empty()
            || pkg.version.trim().is_empty()
            || pkg.license.trim().is_empty()
            || pkg.reason.trim().is_empty()
        {
            return Err(PublishError::InvalidRunData {
                reason: format!(
                    "`{rel_path}` package entry #{idx} has an empty required field (ecosystem/name/version/license/reason)"
                ),
            });
        }
    }
    Ok(())
}

fn resolve_arm_at_commit(
    repo_root: &Path,
    commit: &str,
    arm: &str,
    git: &dyn GitInspector,
) -> Result<Option<ResolvedCommitArm>, PublishError> {
    for slug in competitor_dir_candidates(arm) {
        let manifest_rel = format!("goodfetch-bench/competitors/{slug}/{COMPETITOR_MANIFEST_FILE}");
        if let Some(manifest_text) = git.file_at_commit(repo_root, commit, &manifest_rel)? {
            let licenses_rel_candidate =
                format!("goodfetch-bench/competitors/{slug}/{COMPETITOR_LICENSES_FILE}");
            let licenses_rel = if let Some(licenses_text) =
                git.file_at_commit(repo_root, commit, &licenses_rel_candidate)?
            {
                validate_licenses_toml(&licenses_rel_candidate, &licenses_text)?;
                Some(licenses_rel_candidate)
            } else {
                None
            };
            return Ok(Some(ResolvedCommitArm {
                competitor_dir: slug,
                manifest_rel,
                manifest_text,
                licenses_rel,
            }));
        }
    }
    Ok(None)
}

pub(super) fn verify_competitor_locks_and_digests(
    repo_root: &Path,
    sources: &RunSources<'_>,
    host: &HostIdentity,
    views: &[CellThreePlusOneViews],
    standings: &[StandingComparison],
    trials: &[Layer3TrialRecord],
    git: &dyn GitInspector,
) -> Result<BTreeMap<String, VerifiedArmInfo>, PublishError> {
    let mut arms: BTreeSet<String> = BTreeSet::new();
    for cell in views {
        arms.insert(cell.arm.clone());
    }
    for standing in standings {
        arms.insert(standing.candidate_arm.clone());
        arms.insert(standing.rival_arm.clone());
    }

    let mut trial_versions_by_arm: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for trial in trials.iter().filter(|t| t.is_active()) {
        trial_versions_by_arm
            .entry(trial.key.arm.clone())
            .or_default()
            .insert(trial.key.product_version.clone());
    }

    let mut result = BTreeMap::new();
    let commit = sources.current.as_str();
    if let Some(prior) = &sources.previous {
        let version = PublishVersion::parse(prior.version)?;
        let tag = CommitSha::parse(&git.version_commit(repo_root, &version)?)?;
        if !prior.commit.matches(tag.as_str()) {
            return Err(PublishError::InvalidCommit {
                commit: prior.commit.as_str().to_owned(),
                reason: format!("previous release v{version} points to {tag}"),
            });
        }
    }
    for arm in arms {
        let host_version = host.pinned_version(&arm);
        let trial_versions = trial_versions_by_arm.get(&arm);
        if is_first_party_arm(super::types::measured_product_arm(&arm))
            && let Some(measured) = trial_versions
            && (measured.len() != 1
                || host_version.is_some_and(|version| !measured.contains(version)))
        {
            return Err(PublishError::InvalidClaimsEvidence {
                reason: format!("inconsistent measured or host version for `{arm}`"),
            });
        }

        let info =
            if let Some(base) = arm.strip_suffix("@previous") {
                let prior = sources.previous.as_ref().ok_or_else(|| {
                    PublishError::InvalidClaimsEvidence {
                        reason: format!("missing validated source for `{arm}`"),
                    }
                })?;
                verify_first_party_arm(
                    repo_root,
                    prior.commit.as_str(),
                    base,
                    prior.version.to_owned(),
                    git,
                )?
            } else if is_first_party_arm(&arm) {
                let version = host_version
                    .map(str::to_owned)
                    .or_else(|| trial_versions.and_then(|s| s.iter().next().cloned()))
                    .unwrap_or_else(|| "0.0.0".to_owned());
                verify_first_party_arm(repo_root, commit, &arm, version, git)?
            } else {
                verify_external_competitor_arm(repo_root, commit, &arm, host, trial_versions, git)?
            };
        result.insert(arm, info);
    }

    Ok(result)
}

fn verify_first_party_arm(
    repo_root: &Path,
    commit: &str,
    arm: &str,
    run_version: String,
    git: &dyn GitInspector,
) -> Result<VerifiedArmInfo, PublishError> {
    let (config_digest, manifest_path, licenses_path) =
        if let Some(resolved) = resolve_arm_at_commit(repo_root, commit, arm, git)? {
            let digest = compute_commit_config_digest(
                repo_root,
                commit,
                &resolved.competitor_dir,
                &resolved.manifest_text,
                git,
            )?;
            (digest, Some(resolved.manifest_rel), resolved.licenses_rel)
        } else {
            (sha256_prefixed(arm.as_bytes()), None, None)
        };
    Ok(VerifiedArmInfo {
        version: if run_version.is_empty() {
            "0.0.0".to_owned()
        } else {
            run_version
        },
        config_digest,
        manifest_path,
        licenses_path,
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "external competitor arm verification checks manifest, host/trial version pins, lockfile pin, licenses.toml, and config digest cohesively"
)]
fn verify_external_competitor_arm(
    repo_root: &Path,
    commit: &str,
    arm: &str,
    host: &HostIdentity,
    trial_versions: Option<&BTreeSet<String>>,
    git: &dyn GitInspector,
) -> Result<VerifiedArmInfo, PublishError> {
    let primary_candidate = competitor_dir_candidates(arm)
        .into_iter()
        .next()
        .unwrap_or_else(|| arm.to_owned());
    let fallback_manifest_rel =
        format!("goodfetch-bench/competitors/{primary_candidate}/{COMPETITOR_MANIFEST_FILE}");
    let display_run_ver = host
        .pinned_version(arm)
        .map(str::to_owned)
        .or_else(|| trial_versions.and_then(|s| s.iter().next().cloned()))
        .unwrap_or_default();

    let resolved = resolve_arm_at_commit(repo_root, commit, arm, git)?.ok_or_else(|| {
        PublishError::LockfileVersionMismatch {
            competitor: arm.to_owned(),
            run_version: display_run_ver.clone(),
            locked_version: "<missing manifest>".to_owned(),
            lockfile: fallback_manifest_rel,
        }
    })?;
    let manifest: MinimalCompetitorManifest =
        toml::from_str(&resolved.manifest_text).map_err(|err| PublishError::InvalidRunData {
            reason: format!("parsing `{}`: {err}", resolved.manifest_rel),
        })?;

    let host_version = host
        .pinned_version(arm)
        .or_else(|| host.pinned_version(&resolved.competitor_dir));

    // Read lockfile upfront when declared so separated shared-manifest arms
    // (such as `stagehand` under `puppeteer-stagehand`) can verify their exact
    // package version directly against the committed lockfile.
    let lock_info: Option<(String, String, String)> = if let Some(lockfile_name) =
        manifest.lockfile.as_deref()
        && !lockfile_name.trim().is_empty()
        && lockfile_name != "stdlib"
        && !lockfile_name.contains("{workspace}")
    {
        let raw_lock_rel = format!(
            "goodfetch-bench/competitors/{}/{lockfile_name}",
            resolved.competitor_dir
        );
        let lock_rel = normalize_git_rel_path(&raw_lock_rel)?;
        let lock_text = git
            .file_at_commit(repo_root, commit, &lock_rel)?
            .ok_or_else(|| PublishError::LockfileVersionMismatch {
                competitor: arm.to_owned(),
                run_version: manifest.version.clone(),
                locked_version: "<missing lockfile>".to_owned(),
                lockfile: lock_rel.clone(),
            })?;
        Some((lockfile_name.to_owned(), lock_rel, lock_text))
    } else {
        None
    };

    let arm_norm = arm.trim().to_ascii_lowercase();
    let is_shared_stagehand =
        arm_norm == "stagehand" && resolved.competitor_dir == "puppeteer-stagehand";

    // Validate host pinned_versions (if recorded) AND every active trial's product_version.
    let mut verified_versions: BTreeSet<String> = BTreeSet::new();
    let mut check_version = |ver: &str| -> Result<(), PublishError> {
        if ver == manifest.version {
            verified_versions.insert(ver.to_owned());
            return Ok(());
        }
        if is_shared_stagehand
            && let Some((lockfile_name, _, lock_text)) = lock_info.as_ref()
            && lockfile_pins_packages(
                &["@browserbasehq/stagehand", "stagehand"],
                lockfile_name,
                lock_text,
                ver,
            )
        {
            verified_versions.insert(ver.to_owned());
            return Ok(());
        }
        Err(PublishError::LockfileVersionMismatch {
            competitor: arm.to_owned(),
            run_version: ver.to_owned(),
            locked_version: manifest.version.clone(),
            lockfile: resolved.manifest_rel.clone(),
        })
    };

    if let Some(ver) = host_version {
        check_version(ver)?;
    }
    if let Some(versions) = trial_versions {
        for ver in versions {
            check_version(ver)?;
        }
    }
    if verified_versions.is_empty() {
        return Err(PublishError::LockfileVersionMismatch {
            competitor: arm.to_owned(),
            run_version: "<missing>".to_owned(),
            locked_version: manifest.version,
            lockfile: resolved.manifest_rel,
        });
    }

    let resolved_version = verified_versions
        .iter()
        .find(|v| *v != &manifest.version)
        .or_else(|| verified_versions.iter().next())
        .cloned()
        .unwrap_or_else(|| manifest.version.clone());

    if let Some((lockfile_name, lock_rel, lock_text)) = lock_info.as_ref() {
        let packages = competitor_lock_packages(arm, &resolved.competitor_dir);
        if !lockfile_pins_packages(&packages, lockfile_name, lock_text, &resolved_version) {
            return Err(PublishError::LockfileVersionMismatch {
                competitor: arm.to_owned(),
                run_version: resolved_version.clone(),
                locked_version: format!(
                    "<package `{arm}` at version `{resolved_version}` absent in lockfile>"
                ),
                lockfile: lock_rel.clone(),
            });
        }
    }

    let config_digest = compute_commit_config_digest(
        repo_root,
        commit,
        &resolved.competitor_dir,
        &resolved.manifest_text,
        git,
    )?;

    Ok(VerifiedArmInfo {
        version: resolved_version,
        config_digest,
        manifest_path: Some(resolved.manifest_rel),
        licenses_path: resolved.licenses_rel,
    })
}

/// Resolve the same committed configuration for measurement and publication.
/// A measured registry entry must have a manifest, including first-party arms.
pub(crate) fn competitor_config_digest_at_commit(
    repo_root: &Path,
    commit: &str,
    name: &str,
    git: &dyn GitInspector,
) -> Result<String, PublishError> {
    let resolved = resolve_arm_at_commit(repo_root, commit, name, git)?.ok_or_else(|| {
        PublishError::InvalidRunData {
            reason: format!("missing competitor manifest for `{name}` at `{commit}`"),
        }
    })?;
    compute_commit_config_digest(
        repo_root,
        commit,
        &resolved.competitor_dir,
        &resolved.manifest_text,
        git,
    )
}

fn compute_commit_config_digest(
    repo_root: &Path,
    commit: &str,
    competitor_dir: &str,
    manifest_text: &str,
    git: &dyn GitInspector,
) -> Result<String, PublishError> {
    let prefix = format!("goodfetch-bench/competitors/{competitor_dir}");
    let prefix_slash = format!("{prefix}/");
    let paths = git.list_dir_at_commit(repo_root, commit, &prefix)?;
    let mut files = BTreeMap::new();
    for full_rel in paths {
        let Some(rel) = full_rel.strip_prefix(&prefix_slash) else {
            continue;
        };
        if is_ignored_digest_path(rel) {
            continue;
        }
        if let Some(contents) = git.file_at_commit(repo_root, commit, &full_rel)? {
            files.insert(rel.to_owned(), contents.into_bytes());
        }
    }
    collect_shared_program_files(manifest_text, &mut files, |key| {
        git.file_at_commit(repo_root, commit, &format!("goodfetch-bench/{key}"))
            .map(|contents| contents.map(String::into_bytes))
    })?;
    compute_config_digest_from_parts(manifest_text, &files)
}

fn competitor_lock_packages<'a>(arm: &'a str, resolved_dir: &'a str) -> Vec<&'a str> {
    match arm {
        "playwright" | "playwright-guard-off" => vec!["playwright", "playwright-core"],
        "puppeteer" | "puppeteer-guard-off" => vec!["puppeteer", "puppeteer-core"],
        "stagehand" | "stagehand-guard-off" if resolved_dir == "puppeteer-stagehand" => {
            vec![
                "@browserbasehq/stagehand",
                "stagehand",
                "puppeteer",
                "puppeteer-core",
            ]
        }
        "stagehand" | "stagehand-guard-off" => vec!["@browserbasehq/stagehand", "stagehand"],
        _ => match resolved_dir {
            "spider" => vec!["spider"],
            "crawlee-js" => vec![
                "@crawlee/cheerio",
                "@crawlee/playwright",
                "@crawlee/core",
                "crawlee",
            ],
            "crawlee-py" => vec!["crawlee"],
            "scrapy" => vec!["scrapy"],
            "playwright" => vec!["playwright", "playwright-core"],
            "puppeteer-stagehand" => {
                vec!["@browserbasehq/stagehand", "puppeteer", "puppeteer-core"]
            }
            "colly" => vec!["github.com/gocolly/colly/v2"],
            "playwright-mcp" => vec!["@playwright/mcp", "playwright-mcp"],
            "playwright-cli" => vec!["@playwright/cli", "playwright-cli"],
            other => vec![other],
        },
    }
}

fn lockfile_pins_packages(
    packages: &[&str],
    lockfile_name: &str,
    lockfile_contents: &str,
    version: &str,
) -> bool {
    let basename = lockfile_name.rsplit('/').next().unwrap_or(lockfile_name);
    match basename {
        "Cargo.lock" | "uv.lock" => toml_lock_pins_package(packages, lockfile_contents, version),
        "pnpm-lock.yaml" => pnpm_lock_pins_package(packages, lockfile_contents, version),
        "go.sum" | "go.mod" => go_lock_pins_package(packages, lockfile_contents, version),
        _ => {
            toml_lock_pins_package(packages, lockfile_contents, version)
                || pnpm_lock_pins_package(packages, lockfile_contents, version)
                || go_lock_pins_package(packages, lockfile_contents, version)
        }
    }
}

fn go_lock_pins_package(packages: &[&str], lockfile_contents: &str, version: &str) -> bool {
    let v_prefixed = if version.starts_with('v') {
        version.to_owned()
    } else {
        format!("v{version}")
    };
    lockfile_contents.lines().any(|line| {
        let mut parts = line.split_whitespace();
        let (Some(module), Some(ver)) = (parts.next(), parts.next()) else {
            return false;
        };
        let clean_ver = ver.strip_suffix("/go.mod").unwrap_or(ver);
        packages.contains(&module) && (clean_ver == version || clean_ver == v_prefixed)
    })
}

fn toml_lock_pins_package(packages: &[&str], lockfile_contents: &str, version: &str) -> bool {
    let Ok(val) = toml::from_str::<toml::Value>(lockfile_contents) else {
        return false;
    };
    let Some(entries) = val.get("package").and_then(toml::Value::as_array) else {
        return false;
    };
    entries.iter().any(|entry| {
        let name = entry.get("name").and_then(toml::Value::as_str);
        let ver = entry.get("version").and_then(toml::Value::as_str);
        matches!((name, ver), (Some(n), Some(v)) if packages.contains(&n) && v == version)
    })
}

fn pnpm_lock_pins_package(packages: &[&str], lockfile_contents: &str, version: &str) -> bool {
    let lines: Vec<&str> = lockfile_contents.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        for pkg in packages {
            // Pattern 1: `'@crawlee/cheerio@3.18.2':` or `@crawlee/cheerio@3.18.2:` or `pkg@3.18.2(...)`
            let key_with_at = format!("{pkg}@{version}");
            if let Some(pos) = trimmed.find(&key_with_at) {
                let before_ok =
                    pos == 0 || matches!(trimmed.as_bytes()[pos - 1], b'\'' | b'"' | b'/' | b' ');
                let after_idx = pos + key_with_at.len();
                let after_ok = after_idx == trimmed.len()
                    || matches!(
                        trimmed.as_bytes()[after_idx],
                        b'\'' | b'"' | b':' | b'(' | b' ' | b'\t'
                    );
                if before_ok && after_ok {
                    return true;
                }
            }
            // Pattern 2: dependency key `pkg:` followed by `version: 3.18.2` (exact boundary).
            let key_colon = format!("{pkg}:");
            let quoted_colon = format!("'{pkg}':");
            if trimmed == key_colon || trimmed == quoted_colon {
                for next in lines.iter().skip(idx + 1).take(4) {
                    let next_trimmed = next.trim();
                    if let Some(rest) = next_trimmed.strip_prefix("version:") {
                        let candidate = rest.trim().trim_matches(|c| c == '\'' || c == '"');
                        let base = candidate.split('(').next().unwrap_or(candidate);
                        if base == version {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publish::PublishVersion;

    struct StubGit {
        files: BTreeMap<String, String>,
    }

    impl GitInspector for StubGit {
        fn version_commit(
            &self,
            _repo_root: &Path,
            _version: &PublishVersion,
        ) -> Result<String, PublishError> {
            Ok("1111111111111111111111111111111111111111".to_owned())
        }

        fn diff_files(
            &self,
            _repo_root: &Path,
            _from_commit: &str,
            _to_commit: &str,
        ) -> Result<Vec<String>, PublishError> {
            Ok(Vec::new())
        }

        fn is_on_main(&self, _repo_root: &Path, _commit: &str) -> Result<bool, PublishError> {
            Ok(true)
        }

        fn file_at_commit(
            &self,
            _repo_root: &Path,
            _commit: &str,
            rel_path: &str,
        ) -> Result<Option<String>, PublishError> {
            Ok(self.files.get(rel_path).cloned())
        }

        fn list_dir_at_commit(
            &self,
            _repo_root: &Path,
            _commit: &str,
            rel_dir: &str,
        ) -> Result<Vec<String>, PublishError> {
            let prefix = format!("{rel_dir}/");
            Ok(self
                .files
                .keys()
                .filter(|path| path.starts_with(&prefix))
                .cloned()
                .collect())
        }

        fn dirty_files(&self, _repo_root: &Path) -> Result<Vec<String>, PublishError> {
            Ok(Vec::new())
        }
    }

    fn minimal_manifest(name: &str, ecosystem: &str) -> String {
        format!(
            "name = \"{name}\"\n\
             display_name = \"{name}\"\n\
             ecosystem = \"{ecosystem}\"\n\
             tier = \"full\"\n\
             version = \"1.0.0\"\n\
             lockfile = \"stdlib\"\n\
             license = \"MIT\"\n\
             lifecycles = [\"cold\", \"warm\"]\n"
        )
    }

    #[rstest::rstest]
    #[case::adapter(
        "{dir}/../delegate/adapter.mjs",
        "competitors/delegate/adapter.mjs",
        true
    )]
    #[case::dependencies(
        "{dir}/../delegate/adapter.mjs",
        "competitors/delegate/package.json",
        true
    )]
    #[case::http_route("{dir}/adapter.py", "scaffolds/python/http_route.py", true)]
    #[case::frontier("{dir}/adapter.py", "scaffolds/python/http_frontier.py", true)]
    #[case::robots("{dir}/adapter.py", "scaffolds/python/robots.py", true)]
    #[case::unused("{dir}/adapter.py", "scaffolds/python/http_adapter_checks.py", false)]
    #[case::service_crawl("{dir}/adapter.py", "scaffolds/http/service_crawl.py", true)]
    #[case::container_pod("{dir}/adapter.py", "scaffolds/http/container_pod.py", true)]
    #[case::browser_type_only("{dir}/adapter.py", "scaffolds/http/service_browser.py", false)]
    #[case::service_browser(
        "{dir}/../delegate/adapter.py",
        "scaffolds/http/service_browser.py",
        true
    )]
    #[case::browser_without_crawl(
        "{dir}/../delegate/adapter.py",
        "scaffolds/http/service_crawl.py",
        false
    )]
    #[case::browser_without_pod(
        "{dir}/../delegate/adapter.py",
        "scaffolds/http/container_pod.py",
        false
    )]
    fn config_tracks_program_dependencies_on_disk_and_at_commit(
        #[case] entry: &str,
        #[case] changed: &str,
        #[case] affects_program: bool,
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo");
        let eco = if Path::new(entry)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
        {
            "python"
        } else {
            "node"
        };
        let manifest = format!(
            "{}\n[run_cmd]\ndefault = [\"{eco}\", \"{entry}\"]\n",
            minimal_manifest("demo", eco)
        );
        let mut files = BTreeMap::from([
            ("competitors/demo/competitor.toml", manifest.as_str()),
            ("scaffolds/node/runtime.mjs", "runtime"),
            ("scaffolds/python/runtime.py", "runtime"),
            ("scaffolds/python/http_route.py", "route"),
            (
                "scaffolds/python/http_frontier.py",
                "from robots import OriginRobots",
            ),
            ("scaffolds/python/robots.py", "robots"),
            ("scaffolds/python/http_adapter_checks.py", "test"),
            ("scaffolds/http/container_pod.py", "pod"),
            ("scaffolds/http/service_browser.py", "browser"),
            (
                "scaffolds/http/service_crawl.py",
                "if TYPE_CHECKING:\n    from service_browser import ServiceBrowser",
            ),
            (
                "competitors/delegate/adapter.py",
                "from service_browser import ServiceBrowser",
            ),
            ("competitors/delegate/adapter.mjs", "export default 1;"),
            ("competitors/delegate/package.json", r#"{"name":"demo"}"#),
        ]);
        if entry == "{dir}/adapter.py" {
            files.insert(
                "competitors/demo/adapter.py",
                "from http_route import HttpRoute\nfrom http_frontier import HttpTrial\n\
                 import container_pod\nimport service_crawl",
            );
        }
        let digest = |files: &BTreeMap<&str, &str>| {
            let mut git = StubGit {
                files: BTreeMap::new(),
            };
            for (&path, &source) in files {
                let full = tmp.path().join(path);
                std::fs::create_dir_all(full.parent().unwrap()).unwrap();
                std::fs::write(full, source).unwrap();
                git.files
                    .insert(format!("goodfetch-bench/{path}"), source.to_owned());
            }
            let disk = compute_competitor_config_digest(&comp_dir).unwrap();
            let committed =
                compute_commit_config_digest(tmp.path(), "abc", "demo", &manifest, &git).unwrap();
            assert_eq!(disk, committed);
            disk
        };
        let original = digest(&files);
        files.insert(changed, "new program");
        assert_eq!(digest(&files) != original, affects_program);
    }

    #[rstest::rstest]
    #[case::cli_log("playwright-cli", ".playwright-cli/console.log", "", false)]
    #[case::mcp_log("playwright-mcp", ".playwright-mcp/console.log", "", false)]
    #[case::go_test("colly", "main_test.go", "", false)]
    #[case::adapter_test("playwright", "adapter.test.mjs", "", false)]
    #[case::handler_test("foxhound", "handled.test.mjs", "", false)]
    #[case::checks("scrapy", "adapter_checks.py", "", false)]
    #[case::image_test("firecrawl-local", "test_build_image.py", "", false)]
    #[case::image_builder("firecrawl-local", "build_image.py", "", true)]
    #[case::unrelated_helper("demo", "adapter_checks.py", "", true)]
    #[case::run_command(
        "scrapy",
        "adapter_checks.py",
        "[run_cmd]\ndefault = ['python', '{dir}/adapter_checks.py']",
        true
    )]
    #[case::build_command(
        "firecrawl-local",
        "test_build_image.py",
        "[build_cmd]\nwindows = ['python', '{dir}\\test_build_image.py']",
        true
    )]
    fn configuration_tracks_only_program_inputs(
        #[case] name: &str,
        #[case] path: &str,
        #[case] commands: &str,
        #[case] affects_program: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("competitors").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = format!("{}\n{commands}", minimal_manifest(name, "http"));
        std::fs::write(dir.join("competitor.toml"), &manifest).unwrap();
        let prefix = format!("goodfetch-bench/competitors/{name}");
        let mut git = StubGit {
            files: BTreeMap::from([(format!("{prefix}/competitor.toml"), manifest.clone())]),
        };
        let committed = |git: &StubGit| {
            competitor_config_digest_at_commit(tmp.path(), "abc", name, git).unwrap()
        };
        let original = committed(&git);

        let file = dir.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "new file").unwrap();
        let disk = compute_competitor_config_digest(&dir).unwrap();
        assert_eq!(disk != original, affects_program);
        git.files
            .insert(format!("{prefix}/{path}"), "new file".into());
        assert_eq!(disk, committed(&git));
    }

    #[test]
    fn importing_a_test_module_makes_it_part_of_the_program() {
        let manifest = minimal_manifest("crawlee-py", "python");
        let mut files = BTreeMap::from([
            ("adapter.py".to_owned(), b"import adapter_checks".to_vec()),
            ("adapter_checks.py".to_owned(), b"limit = 2".to_vec()),
        ]);
        let original = compute_config_digest_from_parts(&manifest, &files).unwrap();
        files.insert("adapter_checks.py".to_owned(), b"limit = 3".to_vec());
        assert_ne!(
            compute_config_digest_from_parts(&manifest, &files).unwrap(),
            original
        );
    }

    #[test]
    fn committed_configuration_requires_a_manifest() {
        let git = StubGit {
            files: BTreeMap::new(),
        };
        assert!(matches!(
            competitor_config_digest_at_commit(Path::new("."), "abc", "demo", &git),
            Err(PublishError::InvalidRunData { .. })
        ));
    }

    #[test]
    fn competitor_digest_changes_when_python_shared_runtime_changes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo-py");
        let scaffold_dir = tmp.path().join("scaffolds/python");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&scaffold_dir).expect("mkdir scaffold");

        let manifest = minimal_manifest("demo-py", "python");
        let adapter_src = b"import runtime\n";
        let runtime_v1 = b"def run(): return 1\n";
        let runtime_v2 = b"def run(): return 2\n";

        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(comp_dir.join("adapter.py"), adapter_src).expect("write adapter");
        std::fs::write(scaffold_dir.join("runtime.py"), runtime_v1).expect("write runtime v1");

        let d1 = compute_competitor_config_digest(&comp_dir).expect("digest v1");
        let expected_v1 = compute_config_digest_from_parts(
            &manifest,
            &BTreeMap::from([
                ("adapter.py".to_owned(), adapter_src.to_vec()),
                (
                    "scaffolds/python/runtime.py".to_owned(),
                    runtime_v1.to_vec(),
                ),
            ]),
        )
        .expect("expected v1");
        assert_eq!(d1, expected_v1);

        std::fs::write(scaffold_dir.join("runtime.py"), runtime_v2).expect("write runtime v2");
        let d2 = compute_competitor_config_digest(&comp_dir).expect("digest v2");
        assert_ne!(
            d1, d2,
            "modifying scaffolds/python/runtime.py must change Python competitor config digest"
        );
    }

    #[test]
    fn competitor_digest_changes_when_node_shared_runtime_changes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo-node");
        let scaffold_dir = tmp.path().join("scaffolds/node");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&scaffold_dir).expect("mkdir scaffold");

        let manifest = minimal_manifest("demo-node", "node");
        let adapter_src = b"import { runAdapterCli } from '../../scaffolds/node/runtime.mjs';\n";
        let runtime_v1 = b"export const VERSION = 1;\n";
        let runtime_v2 = b"export const VERSION = 2;\n";

        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(comp_dir.join("adapter.mjs"), adapter_src).expect("write adapter");
        std::fs::write(scaffold_dir.join("runtime.mjs"), runtime_v1).expect("write runtime v1");

        let d1 = compute_competitor_config_digest(&comp_dir).expect("digest v1");
        let expected_v1 = compute_config_digest_from_parts(
            &manifest,
            &BTreeMap::from([
                ("adapter.mjs".to_owned(), adapter_src.to_vec()),
                ("scaffolds/node/runtime.mjs".to_owned(), runtime_v1.to_vec()),
            ]),
        )
        .expect("expected v1");
        assert_eq!(d1, expected_v1);

        std::fs::write(scaffold_dir.join("runtime.mjs"), runtime_v2).expect("write runtime v2");
        let d2 = compute_competitor_config_digest(&comp_dir).expect("digest v2");
        assert_ne!(
            d1, d2,
            "modifying scaffolds/node/runtime.mjs must change Node competitor config digest"
        );
    }

    #[test]
    fn competitor_digest_ignores_unrelated_runtime_and_missing_scaffolds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo-rs");
        let py_dir = tmp.path().join("scaffolds/python");
        let node_dir = tmp.path().join("scaffolds/node");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&py_dir).expect("mkdir py");
        std::fs::create_dir_all(&node_dir).expect("mkdir node");

        let manifest = minimal_manifest("demo-rs", "rust");
        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(comp_dir.join("main.rs"), b"fn main() {}\n").expect("write main.rs");
        std::fs::write(py_dir.join("runtime.py"), b"v = 1\n").expect("write py runtime");
        std::fs::write(node_dir.join("runtime.mjs"), b"export const v = 1;\n")
            .expect("write node runtime");

        let d1 = compute_competitor_config_digest(&comp_dir).expect("rust digest 1");
        std::fs::write(py_dir.join("runtime.py"), b"v = 2\n").expect("update py runtime");
        std::fs::write(node_dir.join("runtime.mjs"), b"export const v = 2;\n")
            .expect("update node runtime");
        let d2 = compute_competitor_config_digest(&comp_dir).expect("rust digest 2");
        assert_eq!(
            d1, d2,
            "non-Python/Node competitor digest must not depend on scaffolds runtimes"
        );

        // Standalone temp dir without sibling `scaffolds/` must succeed cleanly.
        let isolated = tempfile::tempdir().expect("isolated tempdir");
        std::fs::write(
            isolated.path().join("competitor.toml"),
            minimal_manifest("iso-py", "python"),
        )
        .expect("write isolated manifest");
        std::fs::write(isolated.path().join("adapter.py"), b"pass\n")
            .expect("write isolated adapter");
        let iso_digest =
            compute_competitor_config_digest(isolated.path()).expect("isolated digest");
        assert!(iso_digest.starts_with("sha256:"));
    }

    #[test]
    fn commit_config_digest_matches_disk_digest_with_shared_runtime() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo-py");
        let py_dir = tmp.path().join("scaffolds/python");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&py_dir).expect("mkdir py");

        let manifest = minimal_manifest("demo-py", "python");
        let adapter_src = "import runtime\n";
        let runtime_v1 = "def run(): return 1\n";
        let runtime_v2 = "def run(): return 2\n";

        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(comp_dir.join("adapter.py"), adapter_src).expect("write adapter");
        std::fs::write(py_dir.join("runtime.py"), runtime_v1).expect("write runtime");

        let disk_digest = compute_competitor_config_digest(&comp_dir).expect("disk digest");
        let git_v1 = StubGit {
            files: BTreeMap::from([
                (
                    "goodfetch-bench/competitors/demo-py/competitor.toml".to_owned(),
                    manifest.clone(),
                ),
                (
                    "goodfetch-bench/competitors/demo-py/adapter.py".to_owned(),
                    adapter_src.to_owned(),
                ),
                (
                    "goodfetch-bench/scaffolds/python/runtime.py".to_owned(),
                    runtime_v1.to_owned(),
                ),
            ]),
        };
        let commit_v1 =
            compute_commit_config_digest(tmp.path(), "deadbeef", "demo-py", &manifest, &git_v1)
                .expect("commit digest v1");
        assert_eq!(disk_digest, commit_v1);

        let mut files_v2 = git_v1.files;
        files_v2.insert(
            "goodfetch-bench/scaffolds/python/runtime.py".to_owned(),
            runtime_v2.to_owned(),
        );
        let git_v2 = StubGit { files: files_v2 };
        let commit_v2 =
            compute_commit_config_digest(tmp.path(), "deadbeef", "demo-py", &manifest, &git_v2)
                .expect("commit digest v2");
        assert_ne!(commit_v1, commit_v2);
    }

    #[test]
    fn delegated_node_competitor_digest_tracks_shared_runtime_on_disk_and_commit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/puppeteer");
        let node_dir = tmp.path().join("scaffolds/node");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&node_dir).expect("mkdir node");

        let manifest = format!(
            "{}\n[run_cmd]\ndefault = [\"node\", \"{{dir}}/../puppeteer-stagehand/adapter.mjs\", \"--arm\", \"puppeteer\"]\n",
            minimal_manifest("puppeteer", "node")
        );
        let licenses = "package = []\n";
        let runtime_v1 = "export const RUNTIME_VERSION = 1;\n";
        let runtime_v2 = "export const RUNTIME_VERSION = 2;\n";

        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(comp_dir.join("licenses.toml"), licenses).expect("write licenses");
        std::fs::write(node_dir.join("runtime.mjs"), runtime_v1).expect("write runtime v1");

        let disk_v1 = compute_competitor_config_digest(&comp_dir).expect("disk digest v1");
        let expected_v1 = compute_config_digest_from_parts(
            &manifest,
            &BTreeMap::from([
                ("licenses.toml".to_owned(), licenses.as_bytes().to_vec()),
                (
                    "scaffolds/node/runtime.mjs".to_owned(),
                    runtime_v1.as_bytes().to_vec(),
                ),
            ]),
        )
        .expect("expected v1");
        assert_eq!(disk_v1, expected_v1);

        let git_v1 = StubGit {
            files: BTreeMap::from([
                (
                    "goodfetch-bench/competitors/puppeteer/competitor.toml".to_owned(),
                    manifest.clone(),
                ),
                (
                    "goodfetch-bench/competitors/puppeteer/licenses.toml".to_owned(),
                    licenses.to_owned(),
                ),
                (
                    "goodfetch-bench/scaffolds/node/runtime.mjs".to_owned(),
                    runtime_v1.to_owned(),
                ),
            ]),
        };
        let commit_v1 =
            compute_commit_config_digest(tmp.path(), "deadbeef", "puppeteer", &manifest, &git_v1)
                .expect("commit digest v1");
        assert_eq!(disk_v1, commit_v1);

        std::fs::write(node_dir.join("runtime.mjs"), runtime_v2).expect("write runtime v2");
        let disk_v2 = compute_competitor_config_digest(&comp_dir).expect("disk digest v2");
        assert_ne!(
            disk_v1, disk_v2,
            "modifying scaffolds/node/runtime.mjs must change delegated Node competitor digest"
        );

        let mut files_v2 = git_v1.files;
        files_v2.insert(
            "goodfetch-bench/scaffolds/node/runtime.mjs".to_owned(),
            runtime_v2.to_owned(),
        );
        let git_v2 = StubGit { files: files_v2 };
        let commit_v2 =
            compute_commit_config_digest(tmp.path(), "deadbeef", "puppeteer", &manifest, &git_v2)
                .expect("commit digest v2");
        assert_eq!(disk_v2, commit_v2);
        assert_ne!(commit_v1, commit_v2);
    }

    #[test]
    fn delegated_python_run_cmd_competitor_digest_tracks_shared_runtime() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let comp_dir = tmp.path().join("competitors/demo-http-delegate");
        let py_dir = tmp.path().join("scaffolds/python");
        let node_dir = tmp.path().join("scaffolds/node");
        std::fs::create_dir_all(&comp_dir).expect("mkdir comp");
        std::fs::create_dir_all(&py_dir).expect("mkdir py");
        std::fs::create_dir_all(&node_dir).expect("mkdir node");

        let manifest = format!(
            "{}\n[run_cmd]\ndefault = [\"python3\", \"{{dir}}/../webclaw/adapter.py\"]\n",
            minimal_manifest("demo-http-delegate", "http")
        );
        let runtime_v1 = "RUNTIME_VERSION = 1\n";
        let runtime_v2 = "RUNTIME_VERSION = 2\n";

        std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
        std::fs::write(py_dir.join("runtime.py"), runtime_v1).expect("write py runtime v1");
        std::fs::write(node_dir.join("runtime.mjs"), "export const v = 1;\n")
            .expect("write node runtime");

        let disk_v1 = compute_competitor_config_digest(&comp_dir).expect("disk digest v1");
        let expected_v1 = compute_config_digest_from_parts(
            &manifest,
            &BTreeMap::from([(
                "scaffolds/python/runtime.py".to_owned(),
                runtime_v1.as_bytes().to_vec(),
            )]),
        )
        .expect("expected v1");
        assert_eq!(disk_v1, expected_v1);

        // Mutating unrelated Node runtime must not change a Python-delegated HTTP arm.
        std::fs::write(node_dir.join("runtime.mjs"), "export const v = 2;\n")
            .expect("update node runtime");
        let disk_after_node_edit =
            compute_competitor_config_digest(&comp_dir).expect("disk digest after node edit");
        assert_eq!(disk_v1, disk_after_node_edit);

        let git_v1 = StubGit {
            files: BTreeMap::from([
                (
                    "goodfetch-bench/competitors/demo-http-delegate/competitor.toml".to_owned(),
                    manifest.clone(),
                ),
                (
                    "goodfetch-bench/scaffolds/python/runtime.py".to_owned(),
                    runtime_v1.to_owned(),
                ),
            ]),
        };
        let commit_v1 = compute_commit_config_digest(
            tmp.path(),
            "deadbeef",
            "demo-http-delegate",
            &manifest,
            &git_v1,
        )
        .expect("commit digest v1");
        assert_eq!(disk_v1, commit_v1);

        std::fs::write(py_dir.join("runtime.py"), runtime_v2).expect("write py runtime v2");
        let disk_v2 = compute_competitor_config_digest(&comp_dir).expect("disk digest v2");
        assert_ne!(disk_v1, disk_v2);

        let mut files_v2 = git_v1.files;
        files_v2.insert(
            "goodfetch-bench/scaffolds/python/runtime.py".to_owned(),
            runtime_v2.to_owned(),
        );
        let git_v2 = StubGit { files: files_v2 };
        let commit_v2 = compute_commit_config_digest(
            tmp.path(),
            "deadbeef",
            "demo-http-delegate",
            &manifest,
            &git_v2,
        )
        .expect("commit digest v2");
        assert_eq!(disk_v2, commit_v2);
        assert_ne!(commit_v1, commit_v2);
    }

    #[rstest::rstest]
    #[case::puppeteer("puppeteer")]
    #[case::stagehand("stagehand")]
    #[case::playwright_cli("playwright-cli")]
    fn live_delegated_node_competitors_hash_node_shared_runtime(#[case] slug: &str) {
        let bench_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let runtime_bytes =
            std::fs::read(bench_root.join("scaffolds/node/runtime.mjs")).expect("read runtime.mjs");

        let live_dir = bench_root.join("competitors").join(slug);
        let manifest_toml =
            std::fs::read_to_string(live_dir.join("competitor.toml")).expect("read manifest");

        let mut local_files = BTreeMap::new();
        collect_program_files(&live_dir, &live_dir, &mut local_files)
            .expect("collect live local files");
        assert!(
            !local_files.contains_key("adapter.mjs"),
            "{slug} is expected to be a dedicated-manifest delegating competitor without local adapter.mjs"
        );

        let without_runtime =
            compute_config_digest_from_parts(&manifest_toml, &local_files).expect("no runtime");
        let mut with_runtime_files = local_files;
        with_runtime_files.insert(NODE_SHARED_RUNTIME_KEY.to_owned(), runtime_bytes);
        let parent = match slug {
            "playwright-cli" => "playwright-mcp",
            _ => "puppeteer-stagehand",
        };
        for file in ["adapter.mjs", "package.json", "pnpm-workspace.yaml"] {
            let source = format!("competitors/{parent}/{file}");
            with_runtime_files.insert(
                source.clone(),
                std::fs::read(bench_root.join(source)).unwrap(),
            );
        }
        let expected_with_runtime =
            compute_config_digest_from_parts(&manifest_toml, &with_runtime_files)
                .expect("with runtime");

        let actual = compute_competitor_config_digest(&live_dir).expect("live digest");
        assert_eq!(
            actual, expected_with_runtime,
            "live {slug} digest must include scaffolds/node/runtime.mjs"
        );
        assert_ne!(
            actual, without_runtime,
            "live {slug} digest must differ from digest without scaffolds/node/runtime.mjs"
        );
    }
}
