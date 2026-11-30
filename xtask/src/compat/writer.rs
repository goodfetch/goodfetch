//! Each format's writer: either the consolidated `compat-writer` example
//! binary dispatching all product formats (spec #4185, issue 4198), or a
//! per-format `compat-<format>` example (as the `xtask` test fixtures keep).
//! Each runs the format's fixed scenarios through its current writers, with
//! ADR 0059's fixed `Entropy` seed and test `Clock` start, into the folder
//! given to it (ADR 0066).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::registry::Format;
use super::tree::{self, Tree};
use crate::metadata;

/// The file `xtask compat` adds to each set, which no writer may write.
pub(super) const DESCRIPTION: &str = "format.json";

/// The consolidated writer example that dispatches all product formats from
/// one binary (`compat-writer --list` and `compat-writer <format> <folder>`).
pub(super) const CONSOLIDATED: &str = "compat-writer";

/// The built consolidated writer executable, pinned by its SHA-256 digest and
/// the formats it reported via `--list`.
struct Consolidated {
    executable: PathBuf,
    sha256: String,
    formats: BTreeSet<String>,
}

/// The writers the workspace has: an optional consolidated `compat-writer`
/// binary plus any standalone `compat-<format>` examples.
pub(super) struct Writers {
    consolidated: Option<Consolidated>,
    /// Standalone `compat-<format>` examples (excluding `compat-writer`).
    examples: BTreeSet<String>,
}

impl Writers {
    pub(super) fn find(cargo: &OsStr, root: &Path) -> Result<Self> {
        let mut examples = BTreeSet::new();
        let mut has_consolidated = false;
        for package in metadata::packages(cargo, root)? {
            for target in package.targets {
                if target.kind.iter().any(|kind| kind == "example") {
                    if target.name == CONSOLIDATED {
                        has_consolidated = true;
                    } else if target.name.starts_with("compat-") {
                        examples.insert(target.name);
                    }
                }
            }
        }
        let consolidated = if has_consolidated {
            Some(build_consolidated(cargo, root)?)
        } else {
            None
        };
        Ok(Self {
            consolidated,
            examples,
        })
    }

    pub(super) fn has(&self, format: &Format) -> bool {
        self.consolidated
            .as_ref()
            .is_some_and(|writer| writer.formats.contains(format.name.as_str()))
            || self.examples.contains(&example(format))
    }

    /// The `head/` set each of `formats`' writers produces now, with the
    /// format's description added, in `formats`' order.
    ///
    /// Formats handled by the consolidated `compat-writer` binary reuse its
    /// already-built hashed executable without re-linking; any standalone
    /// `compat-<format>` examples build in one `cargo build` over the
    /// workspace. Every format runs in its own OS process in parallel.
    pub(super) fn write(
        &self,
        cargo: &OsStr,
        root: &Path,
        formats: &[&Format],
    ) -> Result<Vec<Tree>> {
        enum Dispatch<'a> {
            Consolidated(&'a Consolidated),
            Example(String),
        }

        let mut plan = Vec::with_capacity(formats.len());
        let mut standalone = Vec::new();
        for format in formats {
            if let Some(writer) = self
                .consolidated
                .as_ref()
                .filter(|writer| writer.formats.contains(format.name.as_str()))
            {
                plan.push(Dispatch::Consolidated(writer));
            } else {
                let example = example(format);
                if !self.examples.contains(&example) {
                    bail!(
                        "`{}` has no writer: register it in `{CONSOLIDATED}` or add a `{example}` example",
                        format.name
                    );
                }
                standalone.push(example.clone());
                plan.push(Dispatch::Example(example));
            }
        }
        if formats.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(writer) = &self.consolidated
            && plan
                .iter()
                .any(|entry| matches!(entry, Dispatch::Consolidated(_)))
        {
            let current = sha256_file(&writer.executable)?;
            if current != writer.sha256 {
                bail!(
                    "{CONSOLIDATED} binary digest changed between passes (expected {}, got {current})",
                    writer.sha256
                );
            }
        }
        let executables = if standalone.is_empty() {
            BTreeMap::new()
        } else {
            build(cargo, root, &standalone)?
        };
        std::thread::scope(|scope| {
            let runs: Vec<_> = formats
                .iter()
                .zip(&plan)
                .map(|(format, dispatch)| {
                    let executables = &executables;
                    scope.spawn(move || match dispatch {
                        Dispatch::Consolidated(writer) => {
                            run_consolidated(root, format, &writer.executable)
                        }
                        Dispatch::Example(example) => {
                            run_example(root, format, example, &executables[example])
                        }
                    })
                })
                .collect();
            runs.into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .expect("invariant: a writer's thread does not panic")
                })
                .collect()
        })
    }
}

/// Builds the consolidated `compat-writer` binary once, hashes its executable,
/// and queries `--list` for the formats it handles.
fn build_consolidated(cargo: &OsStr, root: &Path) -> Result<Consolidated> {
    let mut executables = build(cargo, root, &[CONSOLIDATED.to_owned()])?;
    let executable = executables
        .remove(CONSOLIDATED)
        .with_context(|| format!("cargo build reported no executable for {CONSOLIDATED}"))?;
    let sha256 = sha256_file(&executable)?;
    let output = Command::new(&executable)
        .arg("--list")
        .current_dir(root)
        .output()
        .with_context(|| format!("listing formats from {CONSOLIDATED}"))?;
    if !output.status.success() {
        bail!(
            "{CONSOLIDATED} --list failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let formats: BTreeSet<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if formats.is_empty() {
        bail!("{CONSOLIDATED} --list reported no formats");
    }
    Ok(Consolidated {
        executable,
        sha256,
        formats,
    })
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("hashing {}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Cargo's JSON message for a built target, of which `build` reads the
/// examples' executables.
#[derive(Deserialize)]
struct Artifact {
    reason: String,
    target: Option<ArtifactTarget>,
    executable: Option<PathBuf>,
}

#[derive(Deserialize)]
struct ArtifactTarget {
    name: String,
    kind: Vec<String>,
}

/// Builds `examples` in one `cargo build` over the workspace, and gives
/// each example's executable.
fn build(cargo: &OsStr, root: &Path, examples: &[String]) -> Result<BTreeMap<String, PathBuf>> {
    let output = crate::child_cargo::command(cargo)
        .args([
            "build",
            "--quiet",
            "--message-format",
            "json-render-diagnostics",
            "--workspace",
        ])
        .args(
            examples
                .iter()
                .flat_map(|example| ["--example", example.as_str()]),
        )
        .current_dir(root)
        .output()
        .context("building the writers")?;
    if !output.status.success() {
        bail!(
            "building the writers ({}) failed: {}",
            examples.join(", "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut executables = BTreeMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Ok(artifact) = serde_json::from_str::<Artifact>(line) else {
            continue;
        };
        let (Some(target), Some(executable)) = (artifact.target, artifact.executable) else {
            continue;
        };
        if artifact.reason == "compiler-artifact"
            && target.kind.iter().any(|kind| kind == "example")
        {
            executables.insert(target.name, executable);
        }
    }
    for example in examples {
        if !executables.contains_key(example) {
            bail!("cargo build reported no executable for {example}");
        }
    }
    Ok(executables)
}

fn run_consolidated(root: &Path, format: &Format, executable: &Path) -> Result<Tree> {
    let label = format!("{CONSOLIDATED} {}", format.name);
    let mut command = Command::new(executable);
    command.arg(format.name.as_str());
    finish_run(root, format, &label, command)
}

fn run_example(root: &Path, format: &Format, example: &str, executable: &Path) -> Result<Tree> {
    finish_run(root, format, example, Command::new(executable))
}

/// Runs `command` with a fresh temporary folder as its final argument and
/// returns the written tree with `format.json` added.
fn finish_run(root: &Path, format: &Format, label: &str, mut command: Command) -> Result<Tree> {
    let folder = tempfile::tempdir().context("creating a folder for the writer")?;
    let output = command
        .arg(folder.path())
        .current_dir(root)
        .output()
        .with_context(|| format!("running {label}"))?;
    if !output.status.success() {
        bail!(
            "{label} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut set = tree::read(folder.path())?;
    if set.contains_key(DESCRIPTION) {
        bail!("{label} wrote {DESCRIPTION}, a name `xtask compat` keeps for itself");
    }
    let mut description = serde_json::to_string_pretty(&format.description())?;
    description.push('\n');
    set.insert(DESCRIPTION.to_owned(), description.into_bytes());
    Ok(set)
}

pub(super) fn example(format: &Format) -> String {
    format!("compat-{}", format.name)
}
