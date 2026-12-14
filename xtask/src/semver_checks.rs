//! The API breakage check of the Rust crates (ADRs 0030, 0069, 0094 and
//! 0095, issue 148): cargo-semver-checks on `goodfetch-collie-client`,
//! `goodfetch-collie` and `goodfetch-foxhound`, each with every feature, so
//! the testing kits (`test-util`'s `goodfetch_collie::testing` and the
//! client's `testing` module) are checked with the rest, against the commit
//! `compat/api.toml` names as the previous release, which `xtask api-check`
//! compares the contracts with.
//!
//! Each side's rustdoc JSON is built here, with the dependencies its own
//! `Cargo.lock` pins, the previous release's from that commit's tree, which
//! `git archive` writes under the target folder. cargo-semver-checks would
//! otherwise build each crate in a workspace of its own, which resolves the
//! newest dependencies instead, and finds the package by name anywhere under
//! the repository, where test fixtures and proofs hold copies of the crates.
//! Each side builds in a target folder of its own: cargo names a path
//! package's build and its dep-info by paths from the workspace's root, so
//! in one folder each side would take the other's build of a path
//! dependency, such as `goodfetch-protocol`, as fresh.
//!
//! cargo-semver-checks compares the two as for a minor release: a lint that
//! requires a major version is a break, one a minor allows, such as a
//! deprecation, passes, and an addition fails no lint. Each crate is
//! compared on its own, and each broken item of a failed lint gets its own
//! entry whose subject is `rust <crate> <lint> <item>` (stripping volatile
//! file/line spans while keeping item path and signature change detail), so a
//! `compat/api.toml` announcement covers only that specific item and break.
//!
//! An Experimental item, marked by the doc paragraph ADR 0099 gives rustdoc,
//! is outside semver (ADR 0030): each side's rustdoc JSON marks it hidden
//! before the comparison, so a change to an item that was Experimental
//! passes, and a stable item made Experimental fails as its `*_now_doc_hidden`
//! lint.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-process ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};

use crate::api_baseline::{self, Changes, RUST};
use crate::codegen::EXPERIMENTAL;

/// The crates under semver: each Product's, and the Collie client's, which
/// both Products' SDKs share (ADR 0095).
const CRATES: [&str; 3] = [
    "goodfetch-collie-client",
    "goodfetch-collie",
    "goodfetch-foxhound",
];

/// The installation the check names when cargo-semver-checks is missing:
/// the CI image's version.
const INSTALL: &str = "cargo install --locked cargo-semver-checks@0.51.0";

pub(crate) fn run(root: &Path, cargo: &OsStr) -> Result<ExitCode> {
    let baseline = api_baseline::baseline(root)?;
    if baseline.is_report_only() {
        return Ok(api_baseline::pre_release_skip_note("Rust semver-checks"));
    }
    let target = crate::metadata::target_directory(cargo, root)?.join("semver-checks");
    let previous = previous_tree(root, &baseline.commit, &target)?;
    let mut entries: BTreeMap<String, Changes> = BTreeMap::new();
    for name in CRATES {
        let current = rustdoc(cargo, root, name, &target, "current")?;
        let before = rustdoc(cargo, &previous, name, &target, "previous")?;
        let output = crate::child_cargo::command(cargo)
            .current_dir(root)
            .args([
                "semver-checks",
                "check-release",
                "--color",
                "never",
                "--release-type",
                "minor",
            ])
            .arg("--current-rustdoc")
            .arg(&current)
            .arg("--baseline-rustdoc")
            .arg(&before)
            .output()
            .with_context(|| format!("running cargo-semver-checks on {name}"))?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("no such command: `semver-checks`") {
            bail!("cargo-semver-checks is not installed: `{INSTALL}`");
        }
        let failures = failures(&String::from_utf8_lossy(&output.stdout));
        if !output.status.success() && failures.is_empty() {
            bail!("cargo-semver-checks failed on {name} with no lint failed:\n{stderr}");
        }
        for (lint, items) in failures {
            if items.is_empty() {
                entries
                    .entry(format!("{RUST}{name} {lint}"))
                    .or_default()
                    .breaks(&lint, "failed");
            } else {
                for item in items {
                    let key = item_key(&item);
                    let subject = if key.is_empty() {
                        format!("{RUST}{name} {lint}")
                    } else {
                        format!("{RUST}{name} {lint} {key}")
                    };
                    entries.entry(subject).or_default().breaks(&lint, item);
                }
            }
        }
    }
    Ok(baseline
        .verdict(|entry| entry.starts_with(RUST), &entries)
        .report())
}

/// The tree of `commit` under `target`, written by `git archive` the first
/// time and read as it is after: a commit's tree never changes. It is
/// written beside its place and renamed into it, so a check stopped halfway
/// or run twice at once leaves no partial tree there.
fn previous_tree(root: &Path, commit: &str, target: &Path) -> Result<PathBuf> {
    let tree = target.join(format!("previous-{commit}"));
    if tree.is_dir() {
        return Ok(tree);
    }
    let partial = target.join(format!("previous-{commit}.{}", std::process::id()));
    if partial.exists() {
        std::fs::remove_dir_all(&partial)
            .with_context(|| format!("removing {}", partial.display()))?;
    }
    api_baseline::archive(root, commit, &[], &partial)?;
    match std::fs::rename(&partial, &tree) {
        Ok(()) => Ok(tree),
        // Another check wrote the same tree first.
        Err(_) if tree.is_dir() => {
            std::fs::remove_dir_all(&partial)
                .with_context(|| format!("removing {}", partial.display()))?;
            Ok(tree)
        }
        Err(error) => Err(error).with_context(|| format!("renaming into {}", tree.display())),
    }
}

/// The rustdoc JSON of the library of `name` in the workspace at
/// `workspace`, with every feature and the dependencies its `Cargo.lock`
/// pins, built in `<target>/<side>`, as `<target>/<crate>-<side>.json`.
/// Stable rustdoc writes JSON behind `-Z unstable-options`, which
/// `RUSTC_BOOTSTRAP` opens, as cargo-semver-checks itself does.
fn rustdoc(
    cargo: &OsStr,
    workspace: &Path,
    name: &str,
    target: &Path,
    side: &str,
) -> Result<PathBuf> {
    let output = crate::child_cargo::command(cargo)
        .current_dir(workspace)
        .env("RUSTC_BOOTSTRAP", "1")
        .args([
            "rustdoc",
            "--locked",
            "--lib",
            "--all-features",
            "--package",
            name,
        ])
        .arg("--manifest-path")
        .arg(workspace.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(target.join(side))
        .args(["--", "-Z", "unstable-options", "--output-format", "json"])
        .output()
        .with_context(|| format!("running cargo rustdoc on {name} ({side})"))?;
    if !output.status.success() {
        bail!(
            "cargo rustdoc on {name} ({side}) failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let crate_name = name.replace('-', "_");
    let written = target
        .join(side)
        .join("doc")
        .join(format!("{crate_name}.json"));
    let kept = target.join(format!("{crate_name}-{side}.json"));
    std::fs::rename(&written, &kept)
        .with_context(|| format!("moving {} to {}", written.display(), kept.display()))?;
    hide_experimental(&kept)?;
    Ok(kept)
}

/// Marks `#[doc(hidden)]` each Experimental item of the rustdoc JSON at
/// `path`: one whose doc has the paragraph ADR 0099 gives rustdoc
/// ([`EXPERIMENTAL`]). cargo-semver-checks leaves a hidden item, and what
/// only it reaches, out of the public API, so an item that was Experimental
/// changes and goes freely, and a stable one made Experimental fails as
/// hidden (ADR 0030), as `xtask api-check` judges a catalog entry.
fn hide_experimental(path: &Path) -> Result<()> {
    let text = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut rustdoc: Value =
        serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))?;
    let Some(index) = rustdoc.get_mut("index").and_then(Value::as_object_mut) else {
        bail!("{} has no item index", path.display());
    };
    for (id, item) in index.iter_mut() {
        let experimental = item
            .get("docs")
            .and_then(Value::as_str)
            .is_some_and(|docs| docs.lines().any(|line| line.trim() == EXPERIMENTAL));
        if !experimental {
            continue;
        }
        let Some(attributes) = item.get_mut("attrs").and_then(Value::as_array_mut) else {
            bail!("{}: item {id} has no attributes", path.display());
        };
        attributes.push(json!({ "other": "#[doc(hidden)]" }));
    }
    let text = serde_json::to_vec(&rustdoc).context("writing the rustdoc JSON")?;
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// Each failed lint of a cargo-semver-checks report and the items it failed
/// in: a `--- failure <lint>: <summary> ---` heading, then, after its
/// description, `Failed in:` and one indented line per item, up to a blank
/// line. A warning's heading starts `--- warning`, and fails nothing.
fn failures(report: &str) -> BTreeMap<String, Vec<String>> {
    let mut failures: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut lint: Option<String> = None;
    let mut listing = false;
    for line in report.lines() {
        if let Some(heading) = line.strip_prefix("--- ") {
            listing = false;
            lint = heading
                .strip_prefix("failure ")
                .and_then(|failure| failure.split_once(':'))
                .map(|(name, _)| name.to_owned());
            if let Some(name) = &lint {
                failures.entry(name.clone()).or_default();
            }
        } else if line == "Failed in:" {
            listing = true;
        } else if line.trim().is_empty() {
            listing = false;
        } else if listing && let Some(name) = &lint {
            failures
                .entry(name.clone())
                .or_default()
                .push(line.trim().to_owned());
        }
    }
    failures
}

/// Normalizes one `Failed in:` line from `cargo-semver-checks` into a stable
/// item + signature key by stripping volatile source-location suffixes
/// (`, previously in file <path>:<line>`, ` previously in file <path>:<line>`,
/// `, in file <path>:<line>`, ` in file <path>:<line>`,
/// `, previously in <path>:<line>`, ` previously in <path>:<line>`,
/// `, in <path>:<line>`, ` in <path>:<line>`).
fn item_key(raw: &str) -> String {
    let trimmed = raw.trim();
    for marker in [
        ", previously in file ",
        " previously in file ",
        ", in file ",
        " in file ",
        ", previously in ",
        " previously in ",
    ] {
        if let Some((prefix, _)) = trimmed.rsplit_once(marker) {
            return prefix.trim().to_owned();
        }
    }
    for marker in [", in ", " in "] {
        if let Some((prefix, tail)) = trimmed.rsplit_once(marker)
            && looks_like_source_location(tail)
        {
            return prefix.trim().to_owned();
        }
    }
    trimmed.to_owned()
}

fn looks_like_source_location(tail: &str) -> bool {
    let trimmed = tail.trim();
    if trimmed.starts_with("file ") {
        return true;
    }
    trimmed.rsplit_once(':').is_some_and(|(path, line)| {
        !path.is_empty() && !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::{failures, item_key};

    #[test]
    fn item_key_strips_volatile_source_locations_and_keeps_item_and_signature_detail() {
        assert_eq!(
            item_key(
                "function goodfetch_collie::testing::engine, previously in file /tmp/a/src/lib.rs:50"
            ),
            "function goodfetch_collie::testing::engine"
        );
        assert_eq!(
            item_key("function goodfetch_collie::open, in file /tmp/b/src/lib.rs:27"),
            "function goodfetch_collie::open"
        );
        assert_eq!(
            item_key("function open in file crates/goodfetch-collie/src/lib.rs:6"),
            "function open"
        );
        assert_eq!(
            item_key(
                "method goodfetch_collie_client::Run::page_of now takes 3 arguments instead of 2, in /work/crates/goodfetch-collie-client/src/lib.rs:42"
            ),
            "method goodfetch_collie_client::Run::page_of now takes 3 arguments instead of 2"
        );
        assert_eq!(
            item_key("struct goodfetch_collie::Foo, previously in src/lib.rs:12"),
            "struct goodfetch_collie::Foo"
        );
        // Same item with a different signature change yields a distinct key.
        assert_ne!(
            item_key("function foo::bar now takes 3 arguments instead of 2, in src/lib.rs:10"),
            item_key("function foo::bar now takes 4 arguments instead of 2, in src/lib.rs:10")
        );
        // Non-location `, in ...` clause is preserved.
        assert_eq!(
            item_key("variant Foo::Bar, in crate::foo"),
            "variant Foo::Bar, in crate::foo"
        );
    }

    #[test]
    fn failures_parses_multiple_items_under_one_lint() {
        let report = "\
--- failure function_missing: pub fn missing ---
Description:
A public function was removed.

Failed in:
  function goodfetch_collie_client::close, previously in file /tmp/a/src/lib.rs:5
  function goodfetch_collie_client::connect, previously in file /tmp/a/src/lib.rs:2

--- warning something_minor: minor ---
Failed in:
  function goodfetch_collie_client::other, in file /tmp/a/src/lib.rs:9
";
        let parsed = failures(report);
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed["function_missing"]
                .iter()
                .map(|raw| item_key(raw))
                .collect::<Vec<_>>(),
            vec![
                "function goodfetch_collie_client::close",
                "function goodfetch_collie_client::connect",
            ]
        );
    }
}
