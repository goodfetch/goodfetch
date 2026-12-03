//! Reference screenshots (ADR 0073): `orphans` refuses a reference no visual
//! test read; `check` (Quick) refuses a comparison tolerance set outside the
//! shared visual config and a Reference screenshot over 512 KiB.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};

use crate::check::Finding;
use crate::environment::Environment;
use crate::tree;

mod tolerance;

/// Where the visual projects record each Reference screenshot they read, one
/// repository path a line, in files of their own (the shared helper for
/// Playwright, `vitest.config.ts` for Vitest).
const READ_RECORDS: &str = "target/visual/read";

/// The shared visual config of Vitest and Playwright, the one file that may
/// set a comparison's tolerance (ADR 0073).
const SHARED_CONFIG: &str = "test-support/typescript/src/visual-config.ts";

/// ADR 0073's limit for one Reference screenshot: 512 KiB.
const REFERENCE_LIMIT_BYTES: u64 = 512 * 1024;

/// Every Reference screenshot of the workspace that no visual test read in
/// the run recorded under `target/visual/read/` (ADR 0073's orphan check).
pub(crate) fn orphans(root: &Path) -> Result<Vec<Finding>> {
    let records = root.join(READ_RECORDS);
    let mut read = BTreeSet::new();
    for entry in std::fs::read_dir(&records).with_context(|| {
        format!(
            "reading {}; run every visual project first",
            records.display()
        )
    })? {
        let path = entry?.path();
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        read.extend(
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned),
        );
    }
    let mut references = Vec::new();
    walk(root, root, &mut references)?;
    Ok(references
        .into_iter()
        .filter(|reference| !read.contains(reference))
        .map(|reference| {
            Finding::new(
                "orphaned-reference-screenshot",
                reference,
                "no visual test read this Reference screenshot; remove it, or take the screenshot through the shared helper",
            )
        })
        .collect())
}

/// The xtask tests' fixtures, this check's own cases among them, which set
/// tolerances on purpose.
const OWN_CASES: &str = "xtask/tests/it/fixtures";

/// Every comparison tolerance set outside the shared visual config, in the
/// files the suites run (fixtures and frozen `rnd/` aside), and every
/// Reference screenshot over 512 KiB.
pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    // A fixture module a visual test imports can set a tolerance too, so
    // fixtures folders are read, this check's own cases aside.
    for file in tree::files_with_fixtures(root, "", &[OWN_CASES])? {
        let code = Path::new(&file)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| tolerance::EXTENSIONS.contains(&extension));
        if !code || file == SHARED_CONFIG {
            continue;
        }
        let path = root.join(&file);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let visual_test = Path::new(&file)
            .file_name()
            .is_some_and(|name| name.to_string_lossy().contains(".visual."));
        for (line, setting) in tolerance::settings(&text, visual_test) {
            findings.push(Finding::new(
                "tolerance-outside-shared-config",
                format!("{file}:{line}"),
                format!("`{setting}` is set outside {SHARED_CONFIG}; a comparison takes zero mismatched pixels at the default threshold, and the shared config alone sets that"),
            ));
        }
    }
    let mut references = Vec::new();
    walk(root, root, &mut references)?;
    for reference in references {
        let path = root.join(&reference);
        let bytes = std::fs::metadata(&path)
            .with_context(|| format!("reading {}", path.display()))?
            .len();
        if bytes > REFERENCE_LIMIT_BYTES {
            findings.push(Finding::new(
                "oversized-reference-screenshot",
                reference,
                format!("{bytes} bytes is over the 512 KiB limit; clip the screenshot to the region the test is about"),
            ));
        }
    }
    Ok(findings)
}

/// Collects every Reference screenshot under `folder`, as repository paths.
fn walk(root: &Path, folder: &Path, references: &mut Vec<String>) -> Result<()> {
    let mut entries = std::fs::read_dir(folder)
        .with_context(|| format!("reading {}", folder.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<PathBuf>, _>>()?;
    entries.sort();
    for path in entries {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let metadata = std::fs::symlink_metadata(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let relative = path.strip_prefix(root)?;
        if metadata.is_dir() {
            if tree::hidden(name) || tree::never_entered(&slash_path(relative)) {
                continue;
            }
            walk(root, &path, references)?;
        } else if is_reference_screenshot(relative) {
            references.push(slash_path(relative));
        }
    }
    Ok(())
}

/// Whether the repository path is a Reference screenshot: a PNG file inside
/// Vitest's `__screenshots__/` folder or a Playwright `<test file>-snapshots/`
/// folder (ADR 0073).
pub(crate) fn is_reference_screenshot(relative: &Path) -> bool {
    let in_reference_folder = relative.parent().is_some_and(|parent| {
        parent.components().any(|component| match component {
            Component::Normal(name) => name
                .to_str()
                .is_some_and(|name| name == "__screenshots__" || name.ends_with("-snapshots")),
            _ => false,
        })
    });
    let plain = relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)));
    plain
        && in_reference_folder
        && relative
            .extension()
            .is_some_and(|extension| extension == "png")
}

fn slash_path(relative: &Path) -> String {
    relative.to_string_lossy().replace('\\', "/")
}

/// `xtask screenshots`'s commands.
#[derive(Clone, Copy, clap::Subcommand)]
pub(crate) enum Command {
    /// Fails on a Reference screenshot that no visual test read, after a
    /// run of every visual project.
    Orphans,
    /// Fails on a comparison tolerance set outside the shared visual config
    /// and on a Reference screenshot over 512 KiB (Quick suite).
    Check,
}

pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    let root = environment.root.as_path();
    Ok(crate::check::report(&match command {
        Command::Orphans => orphans(root)?,
        Command::Check => check(root)?,
    }))
}
