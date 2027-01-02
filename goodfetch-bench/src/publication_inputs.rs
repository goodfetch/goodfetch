//! Read the same benchmark program from disk at measurement time and from
//! the recorded Git commit when verifying a run for publication.

mod git;
mod types;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub use git::{GitInspector, SystemGitInspector, normalize_git_rel_path};
pub use types::{PublishError, PublishVersion};

use crate::competitor::{
    COMPETITOR_LICENSES_FILE, COMPETITOR_MANIFEST_FILE, competitor_dir_candidates,
};

/// Computes a lowercase `sha256:<64-hex>` digest of arbitrary bytes.
#[must_use]
pub fn sha256_prefixed(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity("sha256:".len() + 64);
    hex.push_str("sha256:");
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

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
#[expect(
    clippy::disallowed_methods,
    reason = "the synchronous benchmark CLI reads the competitor program outside measured intervals"
)]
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

#[expect(
    clippy::disallowed_methods,
    reason = "the synchronous benchmark CLI walks the competitor directory outside measured intervals"
)]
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

pub(crate) struct ResolvedCommitArm {
    pub(crate) competitor_dir: String,
    pub(crate) manifest_rel: String,
    pub(crate) manifest_text: String,
    pub(crate) licenses_rel: Option<String>,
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

pub(crate) fn resolve_arm_at_commit(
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

pub(crate) fn compute_commit_config_digest(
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
