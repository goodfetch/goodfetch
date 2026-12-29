//! The fixture-size check (ADR 0062): no file under a `fixtures/` folder, or
//! under `ci/proofs/`, which holds the static checks' fixtures, exceeds 256
//! KiB, and every `*.source.toml` provenance file (outside
//! `tree::never_entered` and `ci/proofs/`) parses as valid TOML
//! (`docs/testing/fixtures-and-data-files.md`). A Reference screenshot is not a
//! fixture, wherever it sits, and keeps its own limit (ADR 0073); frozen `rnd/`
//! is never read.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::check::Finding;
use crate::screenshots::is_reference_screenshot;
use crate::tree;

/// TESTING.md, Fixtures and data files: 256 KiB.
const LIMIT_BYTES: u64 = 256 * 1024;
/// Provenance sidecar suffix validated as TOML across the workspace (ADR 0062).
const SOURCE_TOML_SUFFIX: &str = ".source.toml";

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    walk(root, root, false, &mut findings)?;
    Ok(findings)
}

fn walk(root: &Path, folder: &Path, in_fixtures: bool, findings: &mut Vec<Finding>) -> Result<()> {
    let mut entries = std::fs::read_dir(folder)
        .with_context(|| format!("reading {}", folder.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<PathBuf>, _>>()?;
    entries.sort();
    for path in entries {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default();
        let metadata = std::fs::symlink_metadata(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let relative = path.strip_prefix(root).unwrap_or(&path);
        if metadata.is_dir() {
            let rel_str = tree::slashed(relative);
            if tree::never_entered(&rel_str) {
                continue;
            }
            let fixture_root = name == tree::FIXTURES || rel_str == tree::PROOFS;
            walk(root, &path, in_fixtures || fixture_root, findings)?;
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        if name.ends_with(SOURCE_TOML_SUFFIX) && !relative.starts_with(tree::PROOFS) {
            let rel_str = tree::slashed(relative);
            check_source_toml(&path, &rel_str, findings)?;
        }
        if in_fixtures && metadata.len() > LIMIT_BYTES && !is_reference_screenshot(relative) {
            findings.push(Finding::new(
                "oversized-fixture",
                tree::slashed(relative),
                format!(
                    "{} bytes is over the 256 KiB fixture limit; generate it from a seed with a `.source.toml` beside it",
                    metadata.len()
                ),
            ));
        }
    }
    Ok(())
}

fn check_source_toml(path: &Path, relative: &str, findings: &mut Vec<Finding>) -> Result<()> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {relative}"))?;
    let Ok(text) = std::str::from_utf8(&bytes) else {
        findings.push(Finding::new(
            "invalid-source-toml",
            relative,
            "invalid TOML in `.source.toml`: file is not valid UTF-8",
        ));
        return Ok(());
    };
    if let Err(err) = toml::from_str::<toml::Table>(text) {
        findings.push(Finding::new(
            "invalid-source-toml",
            relative,
            format!(
                "invalid TOML in `.source.toml`: {}",
                single_line_toml_error(text, &err)
            ),
        ));
    }
    Ok(())
}

/// Formats a TOML parse error on one bounded line so every finding preserves
/// `check.rs`'s single-line `error[<kind>] <subject>: <message>` contract.
fn single_line_toml_error(text: &str, err: &toml::de::Error) -> String {
    let message = err
        .message()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    match err.span() {
        Some(span) => {
            let prefix = text.as_bytes().get(..span.start).unwrap_or(text.as_bytes());
            let line = prefix.split(|&byte| byte == b'\n').count();
            format!("line {line}: {message}")
        }
        None => message,
    }
}
