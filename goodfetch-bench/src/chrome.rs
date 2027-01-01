//! Canonical `CHROME_BIN` resolution, version probing, env/spec injection, and
//! first-party version parity enforcement (ADR 0098; spec #4660, #4728, #4730).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness probing Chrome --version and reading browser cache paths (STYLE.md)"
)]

mod pe_version;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use goodfetch_engine::browser_cache::{
    BuildPlatform, CHROME_FOR_TESTING, CacheLocation, INSTALLED_BROWSER_LINK, Platform,
    entry_present,
};
use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind};
use goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE;
use serde_json::Value;

/// Environment variable naming the canonical Chromium/Chrome executable shared
/// across all browser-backed arms in a competitive run.
pub const CHROME_BIN_ENV: &str = "CHROME_BIN";

/// Environment variable carrying the expected `<CHROME_BIN> --version` string
/// asserted by every browser-backed adapter (external and first-party).
pub const EXPECTED_CHROME_VERSION_ENV: &str = "GOODFETCH_EXPECTED_CHROME_VERSION";

/// Legacy/fallback environment variable recognized by external adapters.
const LEGACY_EXPECTED_CHROME_VERSION_ENV: &str = "EXPECTED_CHROME_VERSION";

/// `AdapterTrialSpec::extra` key carrying the expected Chrome `--version` string.
pub const EXPECTED_CHROME_VERSION_SPEC_KEY: &str = "expected_chrome_version";

/// Resolved canonical Chrome executable, its probed `--version` line, and its
/// ADR 0098 Browser cache root when resolved from a cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalChrome {
    /// Path to the canonical Chromium/Chrome for Testing executable.
    pub executable: PathBuf,
    /// Trimmed first non-empty line printed by `<executable> --version`.
    pub version_string: String,
    /// Canonical ADR 0098 Browser cache root (`GOODFETCH_BROWSERS_PATH`), when known.
    pub browsers_path: Option<PathBuf>,
}

/// Returns whether `scenario` is unconditionally browser-backed and therefore
/// requires canonical `CHROME_BIN` resolution and version parity enforcement.
#[must_use]
pub fn scenario_requires_canonical_chrome(scenario: &str) -> bool {
    matches!(
        scenario,
        "rendered" | "browser" | "collie" | "auto" | "w8-antibot" | "w8"
    )
}

/// Resolves the canonical Chromium binary once upfront for a `compare` or
/// `validate` run using ambient environment overrides when explicit arguments
/// are omitted.
///
/// Precedence:
/// 1. Explicit `chrome_bin_env`: fails closed if missing or non-executable.
/// 2. Explicit `browsers_path` (when `chrome_bin_env` is `None`): resolves the
///    pinned ADR 0098 Chrome for Testing executable (or opt-in `<root>/chromium`
///    on Linux arm64 / musl) from `browsers_path` without falling back to
///    ambient `CHROME_BIN`.
/// 3. Ambient `CHROME_BIN` (only when both `chrome_bin_env` and `browsers_path`
///    are `None`): fails closed if missing or non-executable.
/// 4. Pinned ADR 0098 Chrome for Testing executable (or opt-in `<root>/chromium`
///    on Linux arm64 / musl) under ambient `GOODFETCH_BROWSERS_PATH`,
///    `$GOODFETCH_HOME/browsers`, or user cache roots.
///
/// Probes `<executable> --version` once and asserts parity against any ambient
/// `GOODFETCH_EXPECTED_CHROME_VERSION` (or `EXPECTED_CHROME_VERSION`).
///
/// # Errors
///
/// Returns a diagnostic message if no canonical Chromium binary is available,
/// if explicit `CHROME_BIN` is missing or non-executable, if `--version` fails,
/// or if the probed version mismatches ambient `GOODFETCH_EXPECTED_CHROME_VERSION`.
pub fn resolve_canonical_chrome(
    browsers_path: Option<&Path>,
    chrome_bin_env: Option<&Path>,
) -> Result<CanonicalChrome, String> {
    let env_browsers_path = ambient_browsers_path();
    let effective_browsers = browsers_path.or(env_browsers_path.as_deref());

    let env_chrome_bin = if chrome_bin_env.is_none() && browsers_path.is_none() {
        std::env::var_os(CHROME_BIN_ENV)
            .filter(|v| !v.to_string_lossy().trim().is_empty())
            .map(PathBuf::from)
    } else {
        None
    };
    let effective_chrome_bin = chrome_bin_env.or(env_chrome_bin.as_deref());

    let expected_version = ambient_expected_chrome_version();
    let goodfetch_home = std::env::var_os("GOODFETCH_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let fallbacks = default_cache_fallback_roots();

    resolve_canonical_chrome_with(
        effective_browsers,
        effective_chrome_bin,
        expected_version.as_deref(),
        goodfetch_home.as_deref(),
        &fallbacks,
    )
}

/// Pure, hermetic variant of [`resolve_canonical_chrome`] with explicit inputs
/// for deterministic unit testing.
///
/// # Errors
///
/// Fails closed if `chrome_bin_env` does not exist or is not executable, if no
/// pinned ADR 0098 Chrome for Testing executable can be located, if `--version`
/// fails, or if `expected_version_env` mismatches the probed version.
pub fn resolve_canonical_chrome_with(
    browsers_path: Option<&Path>,
    chrome_bin_env: Option<&Path>,
    expected_version_env: Option<&str>,
    goodfetch_home: Option<&Path>,
    fallback_roots: &[PathBuf],
) -> Result<CanonicalChrome, String> {
    resolve_canonical_chrome_for(
        Platform::current().build_platform(),
        browsers_path,
        chrome_bin_env,
        expected_version_env,
        goodfetch_home,
        fallback_roots,
    )
}

fn resolve_canonical_chrome_for(
    build_platform: Option<BuildPlatform>,
    browsers_path: Option<&Path>,
    chrome_bin_env: Option<&Path>,
    expected_version_env: Option<&str>,
    goodfetch_home: Option<&Path>,
    fallback_roots: &[PathBuf],
) -> Result<CanonicalChrome, String> {
    let (executable, resolved_browsers_path) = if let Some(explicit) = chrome_bin_env
        .filter(|p| !p.as_os_str().is_empty() && !p.to_string_lossy().trim().is_empty())
    {
        validate_chrome_executable(explicit)?;
        let cache_root = browsers_path.map(Path::to_path_buf).or_else(|| {
            resolve_pinned_chrome_cache_and_executable_for(
                build_platform,
                None,
                goodfetch_home,
                fallback_roots,
            )
            .ok()
            .map(|(root, _)| root)
        });
        (explicit.to_path_buf(), cache_root)
    } else {
        let (cache_root, exe_path) = resolve_pinned_chrome_cache_and_executable_for(
            build_platform,
            browsers_path,
            goodfetch_home,
            fallback_roots,
        )?;
        validate_chrome_executable(&exe_path)?;
        (exe_path, Some(cache_root))
    };

    let version_string = probe_chrome_version(&executable)?;
    if let Some(expected) = expected_version_env {
        assert_chrome_version_matches(&executable, &version_string, expected)?;
    }

    Ok(CanonicalChrome {
        executable,
        version_string,
        browsers_path: resolved_browsers_path,
    })
}

/// Injects `CHROME_BIN`, `GOODFETCH_EXPECTED_CHROME_VERSION`, and (when known)
/// `GOODFETCH_BROWSERS_PATH` into a profile environment map used for both warm
/// and cold adapter spawns.
pub fn inject_canonical_chrome_env(env: &mut BTreeMap<String, String>, chrome: &CanonicalChrome) {
    env.insert(
        CHROME_BIN_ENV.to_owned(),
        chrome.executable.to_string_lossy().into_owned(),
    );
    env.insert(
        EXPECTED_CHROME_VERSION_ENV.to_owned(),
        chrome.version_string.clone(),
    );
    if let Some(root) = &chrome.browsers_path {
        env.insert(
            BROWSERS_PATH_VARIABLE.to_owned(),
            root.to_string_lossy().into_owned(),
        );
    }
}

/// Stamps `expected_chrome_version` onto `AdapterTrialSpec::extra`.
pub fn inject_expected_chrome_version_spec(
    extra: &mut BTreeMap<String, Value>,
    chrome: &CanonicalChrome,
) {
    extra.insert(
        EXPECTED_CHROME_VERSION_SPEC_KEY.to_owned(),
        Value::String(chrome.version_string.clone()),
    );
}

/// One observation per worker. A hit saves the subprocess launch only. We
/// resolve the executable and check the job's pin on every call.
#[derive(Default)]
pub(crate) struct ChromeVersionCache {
    observed: Option<(ChromeExecutable, String)>,
}

#[derive(PartialEq, Eq)]
struct ChromeExecutable {
    path: PathBuf,
    device: u64,
    inode: u64,
    size: u64,
    changed: (i64, i64),
    modified: (i64, i64),
}

impl ChromeExecutable {
    #[cfg(unix)]
    fn identify(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;

        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            path: path.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        })
    }

    // Windows reads the PE in-process. Without a Unix file identity, probe
    // directly rather than trusting a pathname or timestamp alone.
    #[cfg(not(unix))]
    fn identify(_path: &Path) -> Option<Self> {
        None
    }
}

impl ChromeVersionCache {
    pub(crate) fn verify(
        &mut self,
        browsers_root: &Path,
        expected_from_spec: Option<&str>,
    ) -> Result<String, String> {
        self.verify_for(
            Platform::current().build_platform(),
            browsers_root,
            expected_from_spec,
            ambient_expected_chrome_version().as_deref(),
        )
    }

    fn probe(&mut self, executable: &Path) -> Result<String, String> {
        let Some(identity) = ChromeExecutable::identify(executable) else {
            self.observed = None;
            return probe_chrome_version(executable);
        };
        if let Some((cached, version)) = &self.observed
            && cached == &identity
        {
            return Ok(version.clone());
        }
        let version = probe_chrome_version(executable)?;
        if ChromeExecutable::identify(executable).as_ref() != Some(&identity) {
            return Err(format!(
                "Chrome executable changed during version probe: {}",
                executable.display()
            ));
        }
        self.observed = Some((identity, version.clone()));
        Ok(version)
    }

    fn verify_for(
        &mut self,
        build_platform: Option<BuildPlatform>,
        browsers_root: &Path,
        expected_from_spec: Option<&str>,
        expected_from_env: Option<&str>,
    ) -> Result<String, String> {
        let (_, executable) = resolve_pinned_chrome_cache_and_executable_for(
            build_platform,
            Some(browsers_root),
            None,
            &[],
        )?;
        validate_chrome_executable(&executable)?;
        let actual_version = self.probe(&executable)?;
        let expected = expected_from_spec
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| expected_from_env.map(str::trim).filter(|s| !s.is_empty()));
        if let Some(expected_ver) = expected {
            assert_chrome_version_matches(&executable, &actual_version, expected_ver)?;
        }
        Ok(actual_version)
    }
}

/// Locates both the canonical ADR 0098 Browser cache root and the pinned Chrome
/// for Testing executable inside it.
///
/// Matches `<root>/browser/chrome-for-testing/<PINNED_BUILD>/files/<exe>`
/// with a readable `entry.json` (normalizing `<parent>/browser` back to
/// `<parent>`), or opt-in `<root>/chromium` (`INSTALLED_BROWSER_LINK`) on
/// platforms without a pinned Chrome for Testing build (Linux arm64 / musl).
///
/// # Errors
///
/// Returns a human-readable diagnostic if no pinned Chrome for Testing
/// executable is found in any candidate root.
pub fn resolve_pinned_chrome_cache_and_executable(
    browsers_path: Option<&Path>,
    goodfetch_home: Option<&Path>,
    fallback_roots: &[PathBuf],
) -> Result<(PathBuf, PathBuf), String> {
    resolve_pinned_chrome_cache_and_executable_for(
        Platform::current().build_platform(),
        browsers_path,
        goodfetch_home,
        fallback_roots,
    )
}

fn resolve_pinned_chrome_cache_and_executable_for(
    build_platform: Option<BuildPlatform>,
    browsers_path: Option<&Path>,
    goodfetch_home: Option<&Path>,
    fallback_roots: &[PathBuf],
) -> Result<(PathBuf, PathBuf), String> {
    let mut candidates = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    };
    if let Some(explicit) = browsers_path {
        push_unique(explicit.to_path_buf());
    }
    if let Some(home) = goodfetch_home {
        push_unique(CacheLocation::new(home, None).root().to_path_buf());
        push_unique(home.to_path_buf());
    }
    for root in fallback_roots {
        push_unique(CacheLocation::new(root, None).root().to_path_buf());
        push_unique(root.clone());
    }

    let Some((platform, rel_exe)) =
        build_platform.and_then(|bp| bp.chrome_for_testing_executable().map(|rel| (bp, rel)))
    else {
        for root in &candidates {
            let exe = root.join(INSTALLED_BROWSER_LINK);
            if validate_chrome_executable(&exe).is_ok() {
                return Ok((root.clone(), exe));
            }
        }
        return Err(format!(
            "no pinned Chrome for Testing build for this platform and opt-in `{INSTALLED_BROWSER_LINK}` not found in {candidates:?}; set `{CHROME_BIN_ENV}` or link `{INSTALLED_BROWSER_LINK}` inside `{BROWSERS_PATH_VARIABLE}`"
        ));
    };
    let Some(artifact_id) = pinned_chrome_for_testing_artifact(platform) else {
        return Err("no pinned Chrome for Testing artifact metadata for this platform".to_owned());
    };

    for root in &candidates {
        if let Some(canonical) = canonical_cache_root(root, &artifact_id, rel_exe) {
            let exe = join_rel_exe(
                CacheLocation::new(&canonical, Some(canonical.clone()))
                    .artifact_files(&artifact_id),
                rel_exe,
            );
            return Ok((canonical, exe));
        }
    }
    Err(format!(
        "pinned Chrome for Testing `{}` not found in {candidates:?}; set `{CHROME_BIN_ENV}` or run `foxhound browser install`",
        artifact_id.build
    ))
}

/// Returns the cache root that holds a benchmark's browser: ambient
/// `GOODFETCH_BROWSERS_PATH` as it stands, else the first of `goodfetch_home`
/// and the [`default_cache_fallback_roots`] with the pinned ADR 0098 Chrome for
/// Testing, or `None` when none has it.
#[must_use]
pub fn discover_browsers_path(goodfetch_home: Option<&Path>) -> Option<PathBuf> {
    discover_browsers_path_for(Platform::current().build_platform(), goodfetch_home)
}

fn discover_browsers_path_for(
    build_platform: Option<BuildPlatform>,
    goodfetch_home: Option<&Path>,
) -> Option<PathBuf> {
    ambient_browsers_path().or_else(|| {
        let fallbacks = default_cache_fallback_roots();
        resolve_pinned_chrome_cache_and_executable_for(
            build_platform,
            None,
            goodfetch_home,
            &fallbacks,
        )
        .ok()
        .map(|(root, _)| root)
    })
}

/// Ambient `GOODFETCH_BROWSERS_PATH`, or `None` when unset or empty.
fn ambient_browsers_path() -> Option<PathBuf> {
    std::env::var_os(BROWSERS_PATH_VARIABLE)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Returns standard user cache/data fallback roots for ADR 0098 browser discovery.
#[must_use]
pub fn default_cache_fallback_roots() -> Vec<PathBuf> {
    let mut fallbacks = Vec::new();
    for var in ["XDG_CACHE_HOME", "XDG_DATA_HOME", "LOCALAPPDATA", "APPDATA"] {
        if let Some(dir) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            fallbacks.push(PathBuf::from(dir).join("goodfetch"));
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home = PathBuf::from(home);
        fallbacks.push(home.join(".cache").join("goodfetch"));
        fallbacks.push(home.join(".local").join("share").join("goodfetch"));
        #[cfg(target_os = "macos")]
        {
            fallbacks.push(home.join("Library").join("Caches").join("goodfetch"));
            fallbacks.push(
                home.join("Library")
                    .join("Application Support")
                    .join("goodfetch"),
            );
        }
    }
    fallbacks
}

/// Probes `executable` for its Chrome version string.
///
/// On Windows PE binaries (detected by PE header + `RT_VERSION` resource),
/// reads `VS_VERSIONINFO` (`VS_FIXEDFILEINFO`) directly without spawning the
/// binary so Chromium never creates `<exe_dir>\debug.log` inside a read-only
/// ADR 0098 Browser cache. On non-PE binaries, falls back to executing
/// `<executable> --version` and returning its trimmed first non-empty line
/// (redirecting `CHROME_LOG_FILE` into a temp directory on Windows).
///
/// # Errors
///
/// Fails closed if spawning fails, exit status is non-zero, or output is empty.
pub fn probe_chrome_version(executable: &Path) -> Result<String, String> {
    if let Some(version) = pe_version::read_pe_file_version(executable) {
        return Ok(version);
    }
    let mut cmd = Command::new(executable);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    let _win_log_dir = redirect_windows_chrome_log(&mut cmd);
    let output = cmd.output().map_err(|err| {
        format!(
            "failed to execute `{} --version`: {err}",
            executable.display()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`{} --version` exited with {}: {}",
            executable.display(),
            output.status,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let first_line = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| format!("`{} --version` produced empty output", executable.display()))?;
    Ok(first_line.to_owned())
}

#[cfg(windows)]
fn redirect_windows_chrome_log(cmd: &mut Command) -> Option<tempfile::TempDir> {
    let dir = tempfile::Builder::new()
        .prefix("goodfetch-chrome-ver-")
        .tempdir()
        .ok()?;
    cmd.env("CHROME_LOG_FILE", dir.path().join("chrome.log"));
    Some(dir)
}

/// Asserts that `actual_version` matches `expected_raw` (exact full `--version`
/// string parity, or exact `A.B.C.D` numeric parity when either `expected_raw`
/// or `actual_version` is numeric-only, as produced by Windows PE probing;
/// distinct product prefixes when both sides carry a prefix still fail closed).
///
/// # Errors
///
/// Fails closed with a `CHROME_BIN version mismatch` message on divergence.
pub fn assert_chrome_version_matches(
    executable: &Path,
    actual_version: &str,
    expected_raw: &str,
) -> Result<(), String> {
    let expected = expected_raw.trim();
    if expected.is_empty() {
        return Ok(());
    }
    let actual = actual_version.trim();
    let expected_numeric = extract_chrome_numeric_version(expected);
    let actual_numeric = extract_chrome_numeric_version(actual);
    let matches_full = actual == expected;
    let matches_numeric = expected_numeric
        .as_deref()
        .zip(actual_numeric.as_deref())
        .is_some_and(|(exp_num, act_num)| {
            (expected == exp_num || actual == act_num) && act_num == exp_num
        });
    if !matches_full && !matches_numeric {
        return Err(format!(
            "CHROME_BIN version mismatch for `{}`: expected `{expected}`, got `{actual_version}`",
            executable.display()
        ));
    }
    Ok(())
}

fn validate_chrome_executable(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err(format!(
            "canonical `{CHROME_BIN_ENV}` does not exist or is not a file: `{}`",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let mode = std::fs::metadata(path)
            .map_err(|err| {
                format!(
                    "failed to stat canonical `{CHROME_BIN_ENV}` `{}`: {err}",
                    path.display()
                )
            })?
            .permissions()
            .mode();
        if mode & 0o111 == 0 {
            return Err(format!(
                "canonical `{CHROME_BIN_ENV}` is not executable: `{}`",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Returns the ambient expected Chrome `--version` pin from
/// `GOODFETCH_EXPECTED_CHROME_VERSION` (or legacy `EXPECTED_CHROME_VERSION`),
/// or `None` when unpinned.
#[must_use]
pub fn ambient_expected_chrome_version() -> Option<String> {
    std::env::var(EXPECTED_CHROME_VERSION_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var(LEGACY_EXPECTED_CHROME_VERSION_ENV)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
}

pub(crate) fn extract_chrome_numeric_version(version: &str) -> Option<String> {
    for token in version.split_whitespace() {
        let trimmed = token.trim_matches(|ch: char| !ch.is_ascii_digit() && ch != '.');
        let mut parts = trimmed.split('.');
        let mut count = 0usize;
        let mut all_digits = true;
        for part in &mut parts {
            count += 1;
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                all_digits = false;
                break;
            }
        }
        if all_digits && count == 4 {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn pinned_chrome_for_testing_artifact(build_platform: BuildPlatform) -> Option<ArtifactId> {
    goodfetch_collie::pinned_artifacts()
        .into_iter()
        .find(|pin| {
            pin.id.kind == ArtifactKind::Browser
                && pin.id.name == CHROME_FOR_TESTING
                && pin.platform == Some(build_platform)
        })
        .map(|pin| pin.id)
}

fn join_rel_exe(base: PathBuf, rel_exe: &str) -> PathBuf {
    rel_exe.split('/').fold(base, |p, seg| p.join(seg))
}

fn has_pinned_chrome_entry(root: &Path, artifact_id: &ArtifactId, rel_exe: &str) -> bool {
    entry_present(root, artifact_id)
        && join_rel_exe(
            CacheLocation::new(root, Some(root.to_path_buf())).artifact_files(artifact_id),
            rel_exe,
        )
        .is_file()
}

fn canonical_cache_root(
    candidate: &Path,
    artifact_id: &ArtifactId,
    rel_exe: &str,
) -> Option<PathBuf> {
    if has_pinned_chrome_entry(candidate, artifact_id, rel_exe) {
        return Some(candidate.to_path_buf());
    }
    if candidate.file_name() == Some(OsStr::new(artifact_id.kind.as_str()))
        && let Some(parent) = candidate.parent()
        && !parent.as_os_str().is_empty()
        && has_pinned_chrome_entry(parent, artifact_id, rel_exe)
    {
        return Some(parent.to_path_buf());
    }
    None
}

#[cfg(test)]
mod tests {
    use goodfetch_engine::browser_cache::content_digest;
    #[cfg(unix)]
    use goodfetch_test_support::{TestEnv, run_host_test};
    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;

    #[cfg(unix)]
    fn write_stub_chrome(path: &Path, version_line: &str, executable: bool) {
        use std::os::unix::fs::PermissionsExt as _;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create stub chrome parent");
        }
        std::fs::write(path, format!("#!/bin/sh\necho '{version_line}'\n"))
            .expect("write stub chrome");
        let mode = if executable { 0o755 } else { 0o644 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .expect("chmod stub chrome");
    }

    #[cfg(unix)]
    const TEST_CFT_PLATFORM: BuildPlatform = BuildPlatform::LinuxX64;

    #[cfg(unix)]
    fn stage_fake_adr0098_cache_for(
        platform: BuildPlatform,
        root: &Path,
        version_line: &str,
    ) -> PathBuf {
        let rel_exe = platform
            .chrome_for_testing_executable()
            .expect("chrome rel exe");
        let artifact_id = pinned_chrome_for_testing_artifact(platform).expect("pinned artifact");
        let loc = CacheLocation::new(root, Some(root.to_path_buf()));
        let entry_dir = loc
            .artifact_files(&artifact_id)
            .parent()
            .expect("entry dir")
            .to_path_buf();
        std::fs::create_dir_all(&entry_dir).expect("mkdir entry dir");
        let entry = serde_json::json!({
            "format_version": "0.1",
            "artifact": {
                "kind": "browser",
                "name": "chrome-for-testing",
                "build": artifact_id.build,
            },
            "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "installed_at": "2026-01-05T09:00:00Z",
            "used_at": "2026-01-05T09:00:00Z",
        });
        std::fs::write(entry_dir.join("entry.json"), entry.to_string()).expect("write entry.json");
        let exe = loc.artifact_files(&artifact_id).join(rel_exe);
        write_stub_chrome(&exe, version_line, true);
        exe
    }

    #[cfg(unix)]
    fn stage_fake_adr0098_cache(root: &Path, version_line: &str) -> PathBuf {
        stage_fake_adr0098_cache_for(TEST_CFT_PLATFORM, root, version_line)
    }

    #[cfg(unix)]
    fn stage_host_chrome(root: &Path, version: &str) -> PathBuf {
        match Platform::current().build_platform() {
            Some(platform) if platform.chrome_for_testing_executable().is_some() => {
                stage_fake_adr0098_cache_for(platform, root, version)
            }
            _ => {
                let link = root.join(INSTALLED_BROWSER_LINK);
                write_stub_chrome(&link, version, true);
                link
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn replacing_chrome_during_a_matching_probe_keeps_the_cache_empty() {
        let dir = TempDir::new().unwrap();
        let pin = "Google Chrome for Testing 136.0.7103.92";
        let exe = stage_host_chrome(dir.path(), pin);
        write_stub_chrome(&exe.with_extension("next"), pin, true);
        std::fs::write(
            &exe,
            format!("#!/bin/sh\nmv \"$0.next\" \"$0\" || exit 1\necho '{pin}'\n"),
        )
        .unwrap();
        let mut cache = ChromeVersionCache::default();
        let error = cache.verify(dir.path(), Some(pin)).unwrap_err();
        assert!(error.contains("changed during version probe"), "{error}");
        assert_eq!(cache.verify(dir.path(), Some(pin)).unwrap(), pin);
    }

    #[cfg(unix)]
    #[test]
    fn warm_chrome_cache_rechecks_pins_and_reprobes_a_replaced_binary() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        let old = "Google Chrome for Testing 136.0.7103.92";
        let new = "Google Chrome for Testing 137.0.7103.92";
        let exe = stage_host_chrome(root, old);
        let probes = exe.with_extension("probed");
        let record_probe = |path: &Path, version: &str, marker: char| {
            std::fs::write(
                path,
                format!(
                    "#!/bin/sh\n[ \"$1\" = --version ] || exit 1\nprintf '{marker}' >> \"$0.probed\"\necho '{version}'\n"
                ),
            )
            .expect("record each version probe");
        };
        record_probe(&exe, old, 'x');
        let mut cache = ChromeVersionCache::default();
        let mut verify = |pin| cache.verify(root, Some(pin));
        assert_eq!(verify(old).expect("first probe"), old);
        assert_eq!(verify(old).expect("warm hit"), old);
        verify(new).expect_err("pin changed");
        assert_eq!(std::fs::read(&probes).expect("first probe"), b"x");
        let replacement = root.join("replacement");
        write_stub_chrome(&replacement, new, true);
        record_probe(&replacement, new, 'y');
        std::fs::rename(replacement, &exe).expect("replace in place");
        verify(old).expect_err("binary changed");
        assert_eq!(verify(new).expect("new probe"), new);
        assert_eq!(std::fs::read(probes).expect("both probes"), b"xy");
    }

    #[test]
    fn version_matching_supports_exact_and_numeric_and_fails_closed_on_mismatch() {
        let exe = Path::new("/opt/chrome");
        let actual = "Google Chrome for Testing 136.0.7103.92";
        assert!(assert_chrome_version_matches(exe, actual, actual).is_ok());
        assert!(assert_chrome_version_matches(exe, actual, "136.0.7103.92").is_ok());
        assert!(assert_chrome_version_matches(exe, actual, "").is_ok());

        let err = assert_chrome_version_matches(exe, actual, "137.0.0.1")
            .expect_err("different numeric version must fail closed");
        assert!(err.contains("CHROME_BIN version mismatch"), "got: {err}");

        let err2 = assert_chrome_version_matches(exe, actual, "Chromium 136.0.7103.92")
            .expect_err("different product prefix must fail closed");
        assert!(err2.contains("CHROME_BIN version mismatch"), "got: {err2}");

        // Bare numeric PE actual matches a product-prefixed expected pin on exact A.B.C.D,
        // and rejects mismatched versions.
        assert!(
            assert_chrome_version_matches(
                exe,
                "136.0.7103.92",
                "Google Chrome for Testing 136.0.7103.92",
            )
            .is_ok()
        );
        let err3 = assert_chrome_version_matches(
            exe,
            "136.0.7103.92",
            "Google Chrome for Testing 137.0.0.1",
        )
        .expect_err("bare PE version mismatch must fail closed");
        assert!(err3.contains("CHROME_BIN version mismatch"), "got: {err3}");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_canonical_chrome_honors_explicit_chrome_bin_and_fails_closed() {
        let dir = TempDir::new().expect("tempdir");
        let stub = dir.path().join("chrome-stub");
        write_stub_chrome(&stub, "Google Chrome for Testing 136.0.7103.92", true);

        let resolved = resolve_canonical_chrome_with(
            None,
            Some(&stub),
            Some("Google Chrome for Testing 136.0.7103.92"),
            None,
            &[],
        )
        .expect("explicit CHROME_BIN must resolve");
        assert_eq!(resolved.executable, stub);
        assert_eq!(
            resolved.version_string,
            "Google Chrome for Testing 136.0.7103.92"
        );

        // Missing CHROME_BIN fails closed.
        let missing = dir.path().join("no-such-chrome");
        let missing_err = resolve_canonical_chrome_with(None, Some(&missing), None, None, &[])
            .expect_err("missing CHROME_BIN must fail closed");
        assert!(missing_err.contains(CHROME_BIN_ENV), "got: {missing_err}");

        // Non-executable CHROME_BIN fails closed.
        let non_exec = dir.path().join("non-exec-chrome");
        write_stub_chrome(&non_exec, "Google Chrome for Testing 136.0.7103.92", false);
        let non_exec_err = resolve_canonical_chrome_with(None, Some(&non_exec), None, None, &[])
            .expect_err("non-executable CHROME_BIN must fail closed");
        assert!(
            non_exec_err.contains("not executable"),
            "got: {non_exec_err}"
        );

        // Ambient version mismatch fails closed.
        let mismatch_err =
            resolve_canonical_chrome_with(None, Some(&stub), Some("135.0.0.1"), None, &[])
                .expect_err("mismatched expected version must fail closed");
        assert!(
            mismatch_err.contains("CHROME_BIN version mismatch"),
            "got: {mismatch_err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_from_adr0098_cache_injects_env_and_verifies_first_party_parity() {
        let dir = TempDir::new().expect("tempdir");
        let cache_root = dir.path().join("browsers");
        let expected_exe =
            stage_fake_adr0098_cache(&cache_root, "Google Chrome for Testing 136.0.7103.92");

        let resolved = resolve_canonical_chrome_for(
            Some(TEST_CFT_PLATFORM),
            Some(&cache_root),
            None,
            None,
            None,
            &[],
        )
        .expect("must resolve ADR 0098 pinned chrome");
        assert_eq!(resolved.executable, expected_exe);
        assert_eq!(
            resolved.browsers_path.as_deref(),
            Some(cache_root.as_path())
        );
        assert_eq!(
            resolved.version_string,
            "Google Chrome for Testing 136.0.7103.92"
        );

        let mut env = BTreeMap::new();
        inject_canonical_chrome_env(&mut env, &resolved);
        assert_eq!(
            env.get(CHROME_BIN_ENV).map(String::as_str),
            Some(expected_exe.to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get(EXPECTED_CHROME_VERSION_ENV).map(String::as_str),
            Some("Google Chrome for Testing 136.0.7103.92")
        );
        assert_eq!(
            env.get(BROWSERS_PATH_VARIABLE).map(String::as_str),
            Some(cache_root.to_string_lossy().as_ref())
        );

        let mut extra = BTreeMap::new();
        inject_expected_chrome_version_spec(&mut extra, &resolved);
        assert_eq!(
            extra
                .get(EXPECTED_CHROME_VERSION_SPEC_KEY)
                .and_then(Value::as_str),
            Some("Google Chrome for Testing 136.0.7103.92")
        );

        // First-party parity passes on matching spec/env and fails closed on mismatch.
        assert_eq!(
            ChromeVersionCache::default()
                .verify_for(
                    Some(TEST_CFT_PLATFORM),
                    &cache_root,
                    Some("Google Chrome for Testing 136.0.7103.92"),
                    None,
                )
                .expect("matching version must pass"),
            "Google Chrome for Testing 136.0.7103.92"
        );
        let err = ChromeVersionCache::default()
            .verify_for(
                Some(TEST_CFT_PLATFORM),
                &cache_root,
                Some("Google Chrome for Testing 999.0.0.0"),
                None,
            )
            .expect_err("mismatched spec expected version must fail closed");
        assert!(err.contains("CHROME_BIN version mismatch"), "got: {err}");

        let env_err = ChromeVersionCache::default()
            .verify_for(
                Some(TEST_CFT_PLATFORM),
                &cache_root,
                None,
                Some("999.0.0.0"),
            )
            .expect_err("mismatched env expected version must fail closed");
        assert!(
            env_err.contains("CHROME_BIN version mismatch"),
            "got: {env_err}"
        );
    }

    /// Hands [`discovery_host`] the root its parent staged a browser in.
    #[cfg(unix)]
    const STAGED_ROOT: &str = "GOODFETCH_TEST_STAGED_ROOT";

    /// Stages the pinned browser in the `user_cache` of a fresh home, and
    /// expects a process that has only that home to find it.
    #[cfg(unix)]
    fn assert_discovered_under_home(user_cache: &str) {
        let env = TestEnv::new();
        let home = TempDir::new().expect("tempdir");
        let root = home.path().join(user_cache).join("goodfetch/browsers");
        stage_fake_adr0098_cache(&root, "Google Chrome for Testing 136.0.7103.92");

        let found = run_host_test(
            &env,
            "chrome::tests::discovery_host",
            &[
                ("HOME", home.path().as_os_str()),
                (STAGED_ROOT, root.as_os_str()),
                // Discovery reads an empty variable as unset.
                (BROWSERS_PATH_VARIABLE, OsStr::new("")),
                ("XDG_CACHE_HOME", OsStr::new("")),
                ("XDG_DATA_HOME", OsStr::new("")),
                ("LOCALAPPDATA", OsStr::new("")),
                ("APPDATA", OsStr::new("")),
            ],
        )
        .expect("run discovery with the staged home");

        assert_eq!(
            (found.status.success(), found.stdout.as_str()),
            (true, ""),
            "{}",
            found.stderr
        );
    }

    #[cfg(unix)]
    #[rstest]
    #[case::cache(".cache")]
    #[case::data(".local/share")]
    fn discovery_finds_the_pinned_browser_in_a_home_cache(#[case] user_cache: &str) {
        assert_discovered_under_home(user_cache);
    }

    #[cfg(target_os = "macos")]
    #[rstest]
    #[case::caches("Library/Caches")]
    #[case::application_support("Library/Application Support")]
    fn discovery_finds_the_pinned_browser_in_a_macos_library(#[case] user_cache: &str) {
        assert_discovered_under_home(user_cache);
    }

    /// Runs the ambient discovery in a process of its own, whose variables
    /// its parent chose.
    #[cfg(unix)]
    #[test]
    #[ignore = "run as a child by the chrome::tests discovery cases"]
    fn discovery_host() {
        let staged = PathBuf::from(std::env::var_os(STAGED_ROOT).expect("run by its parent"));

        assert_eq!(
            discover_browsers_path_for(Some(TEST_CFT_PLATFORM), None),
            Some(staged)
        );
    }

    #[cfg(unix)]
    const EXPECTED_EXE_VAR: &str = "GOODFETCH_TEST_EXPECTED_CHROME_EXE";

    #[cfg(unix)]
    #[test]
    fn resolve_canonical_chrome_ignores_ambient_chrome_bin_when_explicit_browsers_path_given() {
        let env = TestEnv::new();
        let dir = TempDir::new().expect("tempdir");
        let cache_root = dir.path().join("browsers");
        let expected_exe = stage_host_chrome(&cache_root, "Google Chrome for Testing 159.0.8154.6");
        let ambient_chrome = dir.path().join("ambient-system-chrome");
        write_stub_chrome(&ambient_chrome, "Google Chrome 158.0.0.1", true);

        let found = run_host_test(
            &env,
            "chrome::tests::resolve_canonical_chrome_explicit_cache_host",
            &[
                (STAGED_ROOT, cache_root.as_os_str()),
                (EXPECTED_EXE_VAR, expected_exe.as_os_str()),
                (CHROME_BIN_ENV, ambient_chrome.as_os_str()),
                (EXPECTED_CHROME_VERSION_ENV, OsStr::new("")),
                (LEGACY_EXPECTED_CHROME_VERSION_ENV, OsStr::new("")),
            ],
        )
        .expect("run resolve_canonical_chrome child with ambient CHROME_BIN");

        assert_eq!(
            (found.status.success(), found.stdout.as_str()),
            (true, ""),
            "{}",
            found.stderr
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "run as a child by resolve_canonical_chrome_ignores_ambient_chrome_bin_when_explicit_browsers_path_given"]
    fn resolve_canonical_chrome_explicit_cache_host() {
        let staged = PathBuf::from(std::env::var_os(STAGED_ROOT).expect("run by its parent"));
        let expected_exe =
            PathBuf::from(std::env::var_os(EXPECTED_EXE_VAR).expect("run by its parent"));

        let resolved = resolve_canonical_chrome(Some(&staged), None)
            .expect("explicit browsers_path must resolve instead of ambient CHROME_BIN");
        assert_eq!(resolved.executable, expected_exe);
        assert_eq!(resolved.browsers_path.as_deref(), Some(staged.as_path()));
        assert_eq!(
            resolved.version_string,
            "Google Chrome for Testing 159.0.8154.6"
        );
    }

    #[cfg(unix)]
    #[rstest]
    #[case::linux_arm64(Some(BuildPlatform::LinuxArm64))]
    #[case::musl_none(None)]
    fn resolve_pinned_chrome_probes_installed_browser_link_when_cft_absent(
        #[case] platform: Option<BuildPlatform>,
    ) {
        let dir = TempDir::new().expect("tempdir");
        let empty_root = dir.path().join("empty-cache");
        std::fs::create_dir_all(&empty_root).expect("mkdir empty cache");
        let missing_err =
            resolve_pinned_chrome_cache_and_executable_for(platform, Some(&empty_root), None, &[])
                .expect_err("empty cache without opt-in chromium link must fail closed");
        assert!(
            missing_err.contains(INSTALLED_BROWSER_LINK),
            "got: {missing_err}"
        );

        let non_exec_root = dir.path().join("non-exec-cache");
        write_stub_chrome(
            &non_exec_root.join(INSTALLED_BROWSER_LINK),
            "Chromium 140.0.7339.127",
            false,
        );
        assert!(
            resolve_pinned_chrome_cache_and_executable_for(
                platform,
                Some(&non_exec_root),
                None,
                &[],
            )
            .is_err(),
            "non-executable opt-in chromium link must be rejected"
        );

        let cache_root = dir.path().join("arm64-cache");
        let link = cache_root.join(INSTALLED_BROWSER_LINK);
        write_stub_chrome(&link, "Chromium 140.0.7339.127", true);

        let (resolved_root, resolved_exe) =
            resolve_pinned_chrome_cache_and_executable_for(platform, Some(&cache_root), None, &[])
                .expect("opt-in chromium link must resolve");
        assert_eq!(resolved_root, cache_root);
        assert_eq!(resolved_exe, link);

        let canonical =
            resolve_canonical_chrome_for(platform, Some(&cache_root), None, None, None, &[])
                .expect("resolve_canonical_chrome_for must probe opt-in chromium link");
        assert_eq!(canonical.executable, link);
        assert_eq!(
            canonical.browsers_path.as_deref(),
            Some(cache_root.as_path())
        );
        assert_eq!(canonical.version_string, "Chromium 140.0.7339.127");

        let verified = ChromeVersionCache::default()
            .verify_for(platform, &cache_root, Some("Chromium 140.0.7339.127"), None)
            .expect("first-party version check must pass via opt-in chromium link");
        assert_eq!(verified, "Chromium 140.0.7339.127");
    }

    fn build_synthetic_pe(
        pe32_plus: bool,
        file_version: (u16, u16, u16, u16),
        product_version: (u16, u16, u16, u16),
    ) -> Vec<u8> {
        let pe_off: usize = 0x80;
        let coff_off = pe_off + 4;
        let opt_off = coff_off + 20;
        let opt_size: usize = if pe32_plus { 240 } else { 224 };
        let sec_table_off = opt_off + opt_size;
        let rsrc_sec_file_off: usize = 0x400;
        let rsrc_sec_rva: u32 = 0x2000;
        let rsrc_dir_pad: usize = 0x20;
        let rsrc_dir_file_off = rsrc_sec_file_off + rsrc_dir_pad;
        let rsrc_dir_rva = rsrc_sec_rva + u32::try_from(rsrc_dir_pad).expect("pad fits u32");
        let version_rel: u32 = 0xA0;
        let version_len: usize = 92;
        let rsrc_dir_size = usize::try_from(version_rel).expect("rel fits usize") + version_len;
        let rsrc_sec_size = rsrc_dir_pad + rsrc_dir_size;
        let total_len = rsrc_sec_file_off + rsrc_sec_size;
        let mut buf = vec![0u8; total_len];

        // DOS header.
        buf[0..2].copy_from_slice(b"MZ");
        buf[0x3C..0x40].copy_from_slice(&u32::try_from(pe_off).expect("pe_off").to_le_bytes());

        // PE signature + COFF header (2 sections: .text and .rsrc).
        buf[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
        let machine: u16 = if pe32_plus { 0x8664 } else { 0x014C };
        buf[coff_off..coff_off + 2].copy_from_slice(&machine.to_le_bytes());
        buf[coff_off + 2..coff_off + 4].copy_from_slice(&2u16.to_le_bytes());
        buf[coff_off + 16..coff_off + 18]
            .copy_from_slice(&u16::try_from(opt_size).expect("opt_size").to_le_bytes());

        // Optional header (PE32 or PE32+) with DataDirectory[2] = Resource Directory.
        let magic: u16 = if pe32_plus { 0x020B } else { 0x010B };
        let num_rva_off = opt_off + if pe32_plus { 108 } else { 92 };
        let rsrc_dd_off = opt_off + if pe32_plus { 128 } else { 112 };
        buf[opt_off..opt_off + 2].copy_from_slice(&magic.to_le_bytes());
        buf[num_rva_off..num_rva_off + 4].copy_from_slice(&16u32.to_le_bytes());
        buf[rsrc_dd_off..rsrc_dd_off + 4].copy_from_slice(&rsrc_dir_rva.to_le_bytes());
        buf[rsrc_dd_off + 4..rsrc_dd_off + 8].copy_from_slice(
            &u32::try_from(rsrc_dir_size)
                .expect("rsrc_dir_size")
                .to_le_bytes(),
        );

        // Section 0: .text (non-resource section first to verify section table scan).
        buf[sec_table_off..sec_table_off + 5].copy_from_slice(b".text");
        buf[sec_table_off + 8..sec_table_off + 12].copy_from_slice(&0x100u32.to_le_bytes());
        buf[sec_table_off + 12..sec_table_off + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        buf[sec_table_off + 16..sec_table_off + 20].copy_from_slice(&0x100u32.to_le_bytes());
        buf[sec_table_off + 20..sec_table_off + 24].copy_from_slice(&0x300u32.to_le_bytes());

        // Section 1: .rsrc.
        let s1 = sec_table_off + 40;
        buf[s1..s1 + 5].copy_from_slice(b".rsrc");
        let rsrc_sec_size_u32 = u32::try_from(rsrc_sec_size).expect("rsrc_sec_size");
        buf[s1 + 8..s1 + 12].copy_from_slice(&rsrc_sec_size_u32.to_le_bytes());
        buf[s1 + 12..s1 + 16].copy_from_slice(&rsrc_sec_rva.to_le_bytes());
        buf[s1 + 16..s1 + 20].copy_from_slice(&rsrc_sec_size_u32.to_le_bytes());
        buf[s1 + 20..s1 + 24].copy_from_slice(
            &u32::try_from(rsrc_sec_file_off)
                .expect("rsrc_off")
                .to_le_bytes(),
        );

        // Level 1 resource directory: 1 named entry + 2 ID entries (RT_ICON=3, RT_VERSION=16).
        let l1 = rsrc_dir_file_off;
        buf[l1 + 12..l1 + 14].copy_from_slice(&1u16.to_le_bytes());
        buf[l1 + 14..l1 + 16].copy_from_slice(&2u16.to_le_bytes());
        // Entry 0 (named dummy).
        buf[l1 + 16..l1 + 20].copy_from_slice(&(0x8000_0000u32 | 0x40).to_le_bytes());
        buf[l1 + 20..l1 + 24].copy_from_slice(&(0x8000_0000u32 | 0x40).to_le_bytes());
        // Entry 1 (RT_ICON = 3, skipped).
        buf[l1 + 24..l1 + 28].copy_from_slice(&3u32.to_le_bytes());
        buf[l1 + 28..l1 + 32].copy_from_slice(&(0x8000_0000u32 | 0x40).to_le_bytes());
        // Entry 2 (RT_VERSION = 16 -> Level 2 at +0x40).
        buf[l1 + 32..l1 + 36].copy_from_slice(&16u32.to_le_bytes());
        buf[l1 + 36..l1 + 40].copy_from_slice(&(0x8000_0000u32 | 0x40).to_le_bytes());

        // Level 2 resource directory at +0x40: ID 1 -> Level 3 at +0x60.
        let l2 = rsrc_dir_file_off + 0x40;
        buf[l2 + 14..l2 + 16].copy_from_slice(&1u16.to_le_bytes());
        buf[l2 + 16..l2 + 20].copy_from_slice(&1u32.to_le_bytes());
        buf[l2 + 20..l2 + 24].copy_from_slice(&(0x8000_0000u32 | 0x60).to_le_bytes());

        // Level 3 resource directory at +0x60: lang 0x0409 -> data entry at +0x80.
        let l3 = rsrc_dir_file_off + 0x60;
        buf[l3 + 14..l3 + 16].copy_from_slice(&1u16.to_le_bytes());
        buf[l3 + 16..l3 + 20].copy_from_slice(&0x0409u32.to_le_bytes());
        buf[l3 + 20..l3 + 24].copy_from_slice(&0x80u32.to_le_bytes());

        // IMAGE_RESOURCE_DATA_ENTRY at +0x80 (OffsetToData is an RVA!).
        let de = rsrc_dir_file_off + 0x80;
        buf[de..de + 4].copy_from_slice(&(rsrc_dir_rva + version_rel).to_le_bytes());
        buf[de + 4..de + 8].copy_from_slice(
            &u32::try_from(version_len)
                .expect("version_len")
                .to_le_bytes(),
        );

        // VS_VERSIONINFO + VS_FIXEDFILEINFO at +0xA0.
        let vi = rsrc_dir_file_off + usize::try_from(version_rel).expect("version_rel");
        buf[vi..vi + 2].copy_from_slice(
            &u16::try_from(version_len)
                .expect("version_len u16")
                .to_le_bytes(),
        );
        buf[vi + 2..vi + 4].copy_from_slice(&52u16.to_le_bytes());
        let key: Vec<u8> = "VS_VERSION_INFO\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        buf[vi + 6..vi + 38].copy_from_slice(&key);
        let ffi = vi + 40;
        buf[ffi..ffi + 4].copy_from_slice(&0xFEEF_04BDu32.to_le_bytes());
        buf[ffi + 4..ffi + 8].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        let file_high = (u32::from(file_version.0) << 16) | u32::from(file_version.1);
        let file_low = (u32::from(file_version.2) << 16) | u32::from(file_version.3);
        let product_high = (u32::from(product_version.0) << 16) | u32::from(product_version.1);
        let product_low = (u32::from(product_version.2) << 16) | u32::from(product_version.3);
        buf[ffi + 8..ffi + 12].copy_from_slice(&file_high.to_le_bytes());
        buf[ffi + 12..ffi + 16].copy_from_slice(&file_low.to_le_bytes());
        buf[ffi + 16..ffi + 20].copy_from_slice(&product_high.to_le_bytes());
        buf[ffi + 20..ffi + 24].copy_from_slice(&product_low.to_le_bytes());

        buf
    }

    #[rstest]
    #[case::pe32_plus_win64(true, (136, 0, 7103, 92), (136, 0, 7103, 92), "136.0.7103.92")]
    #[case::pe32_win32(false, (159, 0, 8154, 6), (159, 0, 8154, 6), "159.0.8154.6")]
    #[case::product_version_fallback(true, (0, 0, 0, 0), (145, 0, 7632, 117), "145.0.7632.117")]
    fn probe_chrome_version_reads_pe_without_spawning_and_preserves_cache_digest(
        #[case] pe32_plus: bool,
        #[case] file_ver: (u16, u16, u16, u16),
        #[case] prod_ver: (u16, u16, u16, u16),
        #[case] expected: &str,
    ) {
        let dir = TempDir::new().expect("tempdir");
        let files_dir = dir.path().join("files");
        let exe = files_dir.join("chrome-win64").join("chrome.exe");
        std::fs::create_dir_all(exe.parent().expect("parent")).expect("mkdir");
        std::fs::write(&exe, build_synthetic_pe(pe32_plus, file_ver, prod_ver))
            .expect("write synthetic pe");

        let before = content_digest(&files_dir).expect("digest before probe");
        let probed = probe_chrome_version(&exe)
            .expect("PE VS_VERSIONINFO probe must succeed without executing chrome.exe");
        assert_eq!(probed, expected);
        assert!(assert_chrome_version_matches(&exe, &probed, expected).is_ok());

        let after = content_digest(&files_dir).expect("digest after probe");
        assert_eq!(
            before, after,
            "probe_chrome_version must leave BrowserCache files/ tree digest untouched"
        );
    }

    #[test]
    fn resolve_and_verify_windows_cache_with_pe_chrome_preserves_content_digest() {
        let dir = TempDir::new().expect("tempdir");
        let cache_root = dir.path().join("browsers");
        let platform = BuildPlatform::WindowsX64;
        let rel_exe = platform
            .chrome_for_testing_executable()
            .expect("win64 rel exe");
        let artifact_id = pinned_chrome_for_testing_artifact(platform).expect("win64 pin");
        let loc = CacheLocation::new(&cache_root, Some(cache_root.clone()));
        let files_dir = loc.artifact_files(&artifact_id);
        let entry_dir = files_dir.parent().expect("entry dir");
        std::fs::create_dir_all(entry_dir).expect("mkdir entry");

        let exe = join_rel_exe(files_dir.clone(), rel_exe);
        std::fs::create_dir_all(exe.parent().expect("exe parent")).expect("mkdir exe parent");
        std::fs::write(
            &exe,
            build_synthetic_pe(true, (159, 0, 8154, 6), (159, 0, 8154, 6)),
        )
        .expect("write synthetic win64 chrome.exe");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // Executable bit satisfies Unix `validate_chrome_executable`, while a Windows PE
            // binary still cannot execute on Unix — proving zero process spawn occurred.
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))
                .expect("chmod pe");
        }
        let before = content_digest(&files_dir).expect("digest before");
        let entry = serde_json::json!({
            "format_version": "0.1",
            "artifact": {
                "kind": "browser",
                "name": "chrome-for-testing",
                "build": artifact_id.build,
            },
            "digest": before.to_string(),
            "installed_at": "2026-01-05T09:00:00Z",
            "used_at": "2026-01-05T09:00:00Z",
        });
        std::fs::write(entry_dir.join("entry.json"), entry.to_string()).expect("write entry.json");

        let canonical = resolve_canonical_chrome_for(
            Some(platform),
            Some(&cache_root),
            None,
            Some("159.0.8154.6"),
            None,
            &[],
        )
        .expect("Windows PE cache must resolve without spawning");
        assert_eq!(canonical.version_string, "159.0.8154.6");

        let verified = ChromeVersionCache::default()
            .verify_for(
                Some(platform),
                &cache_root,
                Some(&canonical.version_string),
                None,
            )
            .expect("first-party version check must pass against PE version");
        assert_eq!(verified, "159.0.8154.6");

        let after = content_digest(&files_dir).expect("digest after");
        assert_eq!(before, after, "BrowserCache files/ digest must not change");
    }
}
