//! Host-local fingerprinted cache for `drift.reference` measurements (amended
//! ADR 0071, Spec #4141 / #4161).
//!
//! Stores drift-reference measurements in a strictly host-local JSON file
//! outside Git (by default `<target_directory>/perf-reference-cache.json`)
//! keyed by `(cpu_model, kernel, rustc_version, ci_image_digest)` plus the
//! pinned reference commit and target set. Any mismatch in any fingerprint
//! field, commit, or target set automatically invalidates the cached entry so
//! `xtask perf` rebuilds and re-measures on the current host.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Current schema version of the host-local drift-reference cache JSON file.
pub(crate) const SCHEMA_VERSION: u32 = 1;

/// Default filename inside Cargo's `target_directory` (git-ignored, host-local).
pub(crate) const DEFAULT_CACHE_FILE: &str = "perf-reference-cache.json";

/// Strictly host-local fingerprint keying drift-reference cache entries.
/// Changing any single field invalidates the cache automatically.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostFingerprint {
    pub(crate) cpu_model: String,
    pub(crate) kernel: String,
    pub(crate) rustc_version: String,
    pub(crate) ci_image_digest: String,
}

impl HostFingerprint {
    /// Detects the current host's `(cpu_model, kernel, rustc_version, ci_image_digest)`.
    pub(crate) fn detect(root: &Path) -> Self {
        Self {
            cpu_model: detect_cpu_model(),
            kernel: detect_kernel(),
            rustc_version: detect_rustc_version(),
            ci_image_digest: detect_ci_image_digest(root),
        }
    }
}

/// One cached host-local drift-reference measurement.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CacheEntry {
    pub(crate) schema_version: u32,
    pub(crate) commit: String,
    pub(crate) targets: Vec<String>,
    pub(crate) fingerprint: HostFingerprint,
    /// Raw gungraun JSONL lines for the cached reference build.
    pub(crate) gungraun_jsonl: String,
    /// Optional raw size-limit JSON report for the cached reference build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) size_json: Option<String>,
    /// Optional raw protocol wire-byte JSON report for the cached reference build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) protocol_json: Option<String>,
}

/// Why a cache lookup missed or invalidated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Lookup {
    Hit(Box<CacheEntry>),
    Miss(&'static str),
}

/// Default strictly host-local path inside Cargo's `target_directory`.
pub(crate) fn default_path(target_directory: &Path) -> PathBuf {
    target_directory.join(DEFAULT_CACHE_FILE)
}

/// Loads `path` and returns [`Lookup::Hit`] only when schema version,
/// `commit`, every required target in `targets`, and all four
/// [`HostFingerprint`] fields match exactly. Any mismatch or unreadable file
/// returns [`Lookup::Miss`] so the caller re-measures cleanly.
pub(crate) fn lookup(
    path: &Path,
    commit: &str,
    targets: &[String],
    fingerprint: &HostFingerprint,
) -> Lookup {
    let Ok(bytes) = std::fs::read(path) else {
        return Lookup::Miss("no host-local cache file");
    };
    let Ok(entry) = serde_json::from_slice::<CacheEntry>(&bytes) else {
        return Lookup::Miss("cache file unreadable or invalid JSON");
    };
    if entry.schema_version != SCHEMA_VERSION {
        return Lookup::Miss("cache schema version mismatch");
    }
    if entry.commit != commit {
        return Lookup::Miss("pinned reference commit changed");
    }
    if entry.fingerprint != *fingerprint {
        return Lookup::Miss("host fingerprint mismatch");
    }
    let cached_targets: BTreeSet<&str> = entry.targets.iter().map(String::as_str).collect();
    if !targets
        .iter()
        .all(|target| cached_targets.contains(target.as_str()))
    {
        return Lookup::Miss("requested targets not all present in cache");
    }
    Lookup::Hit(Box::new(entry))
}

/// Writes `entry` atomically to `path` (via temp file + rename in the same
/// directory) so concurrent or interrupted runs never observe partial JSON.
pub(crate) fn save(path: &Path, entry: &CacheEntry) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(entry).context("serializing reference cache entry")?;
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("moving {} to {}", tmp.display(), path.display()))?;
    Ok(())
}

fn detect_cpu_model() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo")
        && let Some(model) = cpuinfo.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == "model name").then(|| value.trim().to_owned())
        })
        && !model.is_empty()
    {
        return model;
    }
    #[cfg(target_os = "macos")]
    if let Some(brand) = command_stdout("sysctl", &["-n", "machdep.cpu.brand_string"]) {
        return brand;
    }
    std::env::consts::ARCH.to_owned()
}

fn detect_kernel() -> String {
    #[cfg(unix)]
    if let Some(kernel) = command_stdout("uname", &["-sr"]) {
        return kernel;
    }
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn detect_rustc_version() -> String {
    command_stdout("rustc", &["--version"]).unwrap_or_else(|| "unknown".to_owned())
}

/// Computes the same 16-hex-char SHA-256 tag of `ci/image/Containerfile` that
/// `ci/vm/common.sh` uses for `CI_IMAGE`, natively across all OSes.
pub(crate) fn detect_ci_image_digest(root: &Path) -> String {
    let containerfile = root.join("ci/image/Containerfile");
    let Ok(bytes) = std::fs::read(&containerfile) else {
        return "none".to_owned();
    };
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(hex, "{byte:02x}");
    }
    format!("goodfetch-ci:{hex}")
}

fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fingerprint() -> HostFingerprint {
        HostFingerprint {
            cpu_model: "AMD EPYC 7763".to_owned(),
            kernel: "Linux 6.8.0".to_owned(),
            rustc_version: "rustc 1.99.0".to_owned(),
            ci_image_digest: "goodfetch-ci:0123456789abcdef".to_owned(),
        }
    }

    #[test]
    fn cache_hits_on_exact_match_and_invalidates_on_any_fingerprint_field() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("perf-reference-cache.json");
        let fp = sample_fingerprint();
        let entry = CacheEntry {
            schema_version: SCHEMA_VERSION,
            commit: "abc123".to_owned(),
            targets: vec!["goodfetch-engine/instructions".to_owned()],
            fingerprint: fp.clone(),
            gungraun_jsonl: "{\"id\":\"bench\"}\n".to_owned(),
            size_json: None,
            protocol_json: None,
        };
        save(&cache_path, &entry).unwrap();

        assert_eq!(
            lookup(
                &cache_path,
                "abc123",
                &["goodfetch-engine/instructions".to_owned()],
                &fp,
            ),
            Lookup::Hit(Box::new(entry))
        );

        let variants = [
            HostFingerprint {
                cpu_model: "Intel Xeon".to_owned(),
                ..fp.clone()
            },
            HostFingerprint {
                kernel: "Linux 6.12.0".to_owned(),
                ..fp.clone()
            },
            HostFingerprint {
                rustc_version: "rustc 2.0.0".to_owned(),
                ..fp.clone()
            },
            HostFingerprint {
                ci_image_digest: "goodfetch-ci:fedcba9876543210".to_owned(),
                ..fp.clone()
            },
        ];
        for changed in variants {
            assert_eq!(
                lookup(
                    &cache_path,
                    "abc123",
                    &["goodfetch-engine/instructions".to_owned()],
                    &changed,
                ),
                Lookup::Miss("host fingerprint mismatch"),
                "must invalidate on changed fingerprint {changed:?}"
            );
        }

        assert_eq!(
            lookup(
                &cache_path,
                "def456",
                &["goodfetch-engine/instructions".to_owned()],
                &fp,
            ),
            Lookup::Miss("pinned reference commit changed")
        );
        assert_eq!(
            lookup(
                &cache_path,
                "abc123",
                &[
                    "goodfetch-engine/instructions".to_owned(),
                    "goodfetch-engine/heap".to_owned(),
                ],
                &fp,
            ),
            Lookup::Miss("requested targets not all present in cache")
        );
    }
}
