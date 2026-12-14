//! The third-party notice inventory (ADRs 0018 and 0047; spec #130's `xtask
//! notices`): every dependency of each ecosystem and every declared input
//! with the license it is used under and where its source is, checked
//! against ADR 0018's allowlist. A license the allowlist refuses for its use,
//! or a declared input that states no source, is a finding naming the
//! dependency and its ecosystem; so is anything named or sourced from a
//! watchlist (story 61), from which nothing but vendor names is taken.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

mod cargo;
mod entry;
mod inputs;
mod license;
mod npm;
mod python;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use self::entry::{Ecosystem, Entry, Usage};
use self::license::{Allowlist, Verdict};
use crate::check::Finding;
use crate::environment::Environment;
use crate::watchlist::Watchlist;

/// What the inventory is built from, beyond the workspace's own files.
pub(crate) struct Sources<'a> {
    pub(crate) cargo: &'a OsStr,
    /// Files of inputs beside the workspace's `third-party.toml` files.
    pub(crate) inputs: &'a [PathBuf],
}

/// One line of the inventory as it is written.
#[derive(Serialize)]
struct Notice<'a> {
    ecosystem: Ecosystem,
    name: &'a str,
    version: &'a str,
    /// The license it is used under: the stated one, or for a compiled
    /// Filter list the license of the adaptation.
    license: String,
    source: Option<&'a str>,
    #[serde(rename = "use")]
    usage: Usage,
}

#[derive(Serialize)]
struct Inventory<'a> {
    notices: Vec<Notice<'a>>,
}

/// Builds the inventory of the workspace at `root`, writes it to `out` when
/// given, and returns what the allowlist refuses.
pub(crate) fn check(
    root: &Path,
    sources: &Sources<'_>,
    out: Option<&Path>,
) -> Result<Vec<Finding>> {
    let allowlist = Allowlist::read(root)?;
    let mut entries = cargo::entries(sources.cargo, root)?;
    entries.extend(npm::entries(root)?);
    entries.extend(python::entries(root)?);
    entries.extend(inputs::entries(root, sources.inputs)?);
    judge(&allowlist, &[], entries, out)
}

/// Checks the npm and Python packages of each folder of `sides` against the
/// workspace's allowlist, from each side's own lockfiles and what its
/// install left beside them, and returns what the allowlist refuses: the
/// comparison's sides (`just compare`, ADR 0138), whose packages stay out of
/// the workspace's lockfiles and never ship.
fn check_sides(root: &Path, sides: &[PathBuf]) -> Result<Vec<Finding>> {
    let allowlist = Allowlist::read(root)?;
    let mut findings = Vec::new();
    for side in sides {
        let mut entries = npm::entries(side)?;
        entries.extend(python::entries(side)?);
        let exceptions = Exceptions::read(side)?;
        findings.extend(judge(&allowlist, &exceptions.package, entries, None)?);
    }
    Ok(findings)
}

/// A side's license exceptions, `licenses.toml` beside its lockfiles.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Exceptions {
    #[serde(default)]
    package: Vec<Exception>,
}

/// The license one package at one version carries, read from its own
/// license file, accepted for its side alone: one its metadata states in no
/// SPDX expression, or one off the allowlist.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exception {
    ecosystem: Ecosystem,
    name: String,
    version: String,
    license: String,
    /// Where the license was read, and why it is accepted.
    #[expect(
        dead_code,
        reason = "read by the people who review the file, never by the check"
    )]
    reason: String,
}

impl Exceptions {
    const FILE: &str = "licenses.toml";

    /// `side`'s exceptions; none when it has no file of them.
    fn read(side: &Path) -> Result<Self> {
        let path = side.join(Self::FILE);
        if !path.is_file() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }
}

/// Judges each of `entries` by `allowlist`, or by the one of `exceptions`
/// that names it, writes the inventory to `out` when given, and returns
/// what the allowlist refuses and each exception no entry used.
fn judge(
    allowlist: &Allowlist,
    exceptions: &[Exception],
    mut entries: Vec<Entry>,
    out: Option<&Path>,
) -> Result<Vec<Finding>> {
    entries.sort_by(|left, right| identity(left).cmp(&identity(right)));
    // A package in two of a lockfile's documents is listed once.
    entries.dedup_by(|left, right| identity(left) == identity(right));
    let mut findings = Vec::new();
    let mut notices = Vec::new();
    let mut used = vec![false; exceptions.len()];
    for entry in &entries {
        let excepted = exceptions.iter().position(|exception| {
            identity(entry) == (exception.ecosystem, &exception.name, &exception.version)
        });
        let verdict = match excepted {
            Some(index) => {
                used[index] = true;
                Verdict::Allowed(exceptions[index].license.clone())
            }
            None => allowlist.judge(entry),
        };
        let license = match verdict {
            Verdict::Allowed(license) => license,
            Verdict::Refused(refusal) => {
                findings.push(Finding::new(
                    refusal.kind(),
                    subject(entry),
                    refusal.message(entry.license.as_deref()),
                ));
                entry.license.clone().unwrap_or_default()
            }
        };
        if entry
            .source
            .as_deref()
            .is_none_or(|source| source.trim().is_empty())
        {
            findings.push(Finding::new(
                "source-unknown",
                subject(entry),
                "it states no place its source is; state one",
            ));
        }
        if let Some(watchlist) = std::iter::once(entry.name.as_str())
            .chain(entry.source.as_deref())
            .find_map(Watchlist::named_in)
        {
            findings.push(Finding::new(
                "watchlist-source",
                subject(entry),
                format!(
                    "it is {} ({}), a watchlist Goodfetch reads vendor names from and \
                     takes nothing else (story 61); write the rule from the vendor's \
                     documentation and Goodfetch's own captures",
                    watchlist.name(),
                    watchlist.license()
                ),
            ));
        }
        notices.push(Notice {
            ecosystem: entry.ecosystem,
            name: &entry.name,
            version: &entry.version,
            license,
            source: entry.source.as_deref(),
            usage: entry.usage,
        });
    }
    if let Some(out) = out {
        let mut text = serde_json::to_string_pretty(&Inventory { notices })?;
        text.push('\n');
        if let Some(folder) = out.parent() {
            std::fs::create_dir_all(folder)
                .with_context(|| format!("creating {}", folder.display()))?;
        }
        std::fs::write(out, text).with_context(|| format!("writing {}", out.display()))?;
    }
    for (exception, _) in exceptions.iter().zip(used).filter(|(_, used)| !used) {
        findings.push(Finding::new(
            "license-exception-unused",
            format!(
                "{} {}@{}",
                exception.ecosystem, exception.name, exception.version
            ),
            format!(
                "no locked package is this one; remove its entry from {}",
                Exceptions::FILE
            ),
        ));
    }
    Ok(findings)
}

fn identity(entry: &Entry) -> (Ecosystem, &str, &str) {
    (entry.ecosystem, &entry.name, &entry.version)
}

/// `<ecosystem> <name>@<version>`.
fn subject(entry: &Entry) -> String {
    format!("{} {}@{}", entry.ecosystem, entry.name, entry.version)
}

/// Discovers external competitor directories under `competitors_dir` that
/// declare a `competitor.toml` and have an installed npm (`node_modules/.pnpm`)
/// or Python (`.venv`) lockfile environment beside them.
fn discover_competitor_sides(competitors_dir: &Path) -> Result<Vec<PathBuf>> {
    if !competitors_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut sides = Vec::new();
    for entry in std::fs::read_dir(competitors_dir)
        .with_context(|| format!("reading {}", competitors_dir.display()))?
    {
        let entry = entry.with_context(|| format!("reading {}", competitors_dir.display()))?;
        let dir = entry.path();
        if !dir.is_dir() || !dir.join("competitor.toml").is_file() {
            continue;
        }
        let has_installed_npm =
            dir.join("pnpm-lock.yaml").is_file() && dir.join("node_modules/.pnpm").is_dir();
        let has_installed_py = dir.join("uv.lock").is_file() && dir.join(".venv").is_dir();
        if has_installed_npm || has_installed_py {
            sides.push(dir);
        }
    }
    sides.sort();
    Ok(sides)
}

/// `xtask notices`'s arguments.
#[derive(clap::Args)]
pub(crate) struct Arguments {
    /// A further file of inputs in `third-party.toml`'s format, such as
    /// the list a Goodfetch Chromium build writes.
    #[arg(long)]
    inputs: Vec<PathBuf>,
    /// Writes the inventory, as JSON, to this file.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Checks only this folder's npm and Python packages, from its own
    /// lockfiles and install, instead of the workspace's: an external
    /// competitor adapter directory outside the workspace.
    #[arg(long, conflicts_with_all = ["inputs", "out"])]
    side: Vec<PathBuf>,
    /// Declaratively discovers external competitor sides from a registry
    /// directory (e.g. `goodfetch-bench/competitors`) containing
    /// `competitor.toml` manifests with npm/Python lockfiles, and checks them
    /// in addition to the workspace.
    #[arg(long, conflicts_with_all = ["inputs", "out"])]
    competitors_dir: Option<PathBuf>,
}

fn collect_findings(arguments: &Arguments, environment: &Environment) -> Result<Vec<Finding>> {
    let mut sides: Vec<PathBuf> = arguments
        .side
        .iter()
        .map(|path| environment.path(path))
        .collect();
    if let Some(dir) = &arguments.competitors_dir {
        sides.extend(discover_competitor_sides(&environment.path(dir))?);
    }
    if arguments.competitors_dir.is_none() && !sides.is_empty() {
        return check_sides(&environment.root, &sides);
    }
    let inputs: Vec<PathBuf> = arguments
        .inputs
        .iter()
        .map(|path| environment.path(path))
        .collect();
    let sources = Sources {
        cargo: &environment.cargo,
        inputs: &inputs,
    };
    let out = arguments.out.as_deref().map(|path| environment.path(path));
    let mut findings = check(&environment.root, &sources, out.as_deref())?;
    if !sides.is_empty() {
        findings.extend(check_sides(&environment.root, &sides)?);
    }
    Ok(findings)
}

pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    Ok(crate::check::report(&collect_findings(
        arguments,
        environment,
    )?))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;

    use anyhow::Result;

    use super::{Arguments, collect_findings, run};
    use crate::environment::Environment;

    const INSTALLED: [(&str, &str); 8] = [
        (
            "notices-installed/permissive-package.json",
            "node_modules/.pnpm/permissive-package@1.0.0_peer-package@4.0.0/node_modules/permissive-package/package.json",
        ),
        (
            "notices-installed/scoped-transitive-package.json",
            "node_modules/.pnpm/@scoped+transitive-package@2.0.0/node_modules/@scoped/transitive-package/package.json",
        ),
        (
            "notices-installed/peer-package.json",
            "node_modules/.pnpm/peer-package@4.0.0/node_modules/peer-package/package.json",
        ),
        (
            "notices-installed/dev-only-tool.json",
            "node_modules/.pnpm/dev-only-tool@1.0.0/node_modules/dev-only-tool/package.json",
        ),
        (
            "notices-installed/permissive_dist-1.0.0.METADATA",
            ".venv/lib/python3.14/site-packages/permissive_dist-1.0.0.dist-info/METADATA",
        ),
        (
            "notices-installed/speed_dist-2.3.0.METADATA",
            ".venv/lib/python3.14/site-packages/speed_dist-2.3.0.dist-info/METADATA",
        ),
        (
            "notices-installed/dev_only_dist-5.0.0.METADATA",
            ".venv/lib/python3.14/site-packages/dev_only_dist-5.0.0.dist-info/METADATA",
        ),
        (
            "notices-installed/typing_extensions-4.16.0.METADATA",
            ".venv/lib/python3.14/site-packages/typing_extensions-4.16.0.dist-info/METADATA",
        ),
    ];

    fn fixtures_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
    }

    fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
        std::fs::create_dir_all(destination)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            let from = entry.path();
            let to = destination.join(entry.file_name());
            if from.is_dir() {
                copy_tree(&from, &to)?;
            } else {
                std::fs::copy(&from, &to)?;
            }
        }
        Ok(())
    }

    fn install_packages(target: &Path) -> Result<()> {
        let fixtures = fixtures_dir();
        for (fixture, relative) in INSTALLED {
            let destination = target.join(relative);
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(fixtures.join(fixture), destination)?;
        }
        Ok(())
    }

    fn add_competitor_side(root: &Path, name: &str) -> Result<PathBuf> {
        let fixtures = fixtures_dir();
        let side = root.join("competitors").join(name);
        std::fs::create_dir_all(&side)?;
        std::fs::write(side.join("competitor.toml"), b"name = \"side\"\n")?;
        for lockfile in ["pnpm-lock.yaml", "uv.lock"] {
            std::fs::copy(fixtures.join("notices").join(lockfile), side.join(lockfile))?;
        }
        install_packages(&side)?;
        Ok(side)
    }

    fn environment_for(root: &Path) -> Environment {
        let mut environment = Environment::of(&[]);
        environment.root = root.to_path_buf();
        environment
    }

    #[test]
    fn competitors_dir_checks_both_workspace_and_competitor_sides() {
        let workspace = tempfile::tempdir().unwrap();
        copy_tree(&fixtures_dir().join("notices"), workspace.path()).unwrap();
        install_packages(workspace.path()).unwrap();
        let side = add_competitor_side(workspace.path(), "clean-side").unwrap();
        let env = environment_for(workspace.path());
        let args = Arguments {
            inputs: Vec::new(),
            out: None,
            side: Vec::new(),
            competitors_dir: Some(PathBuf::from("competitors")),
        };

        // Baseline: both workspace and competitor side clean -> PASS.
        assert_eq!(run(&args, &env).unwrap(), ExitCode::SUCCESS);

        // Workspace has a disallowed license while competitor side is clean -> MUST FAIL.
        let ws_manifest = workspace.path().join("chromium/third-party.toml");
        let original_ws = std::fs::read_to_string(&ws_manifest).unwrap();
        std::fs::write(
            &ws_manifest,
            original_ws.replace(r#"license = "Unicode-3.0""#, r#"license = "SSPL-1.0""#),
        )
        .unwrap();
        assert_eq!(
            run(&args, &env).unwrap(),
            ExitCode::FAILURE,
            "--competitors-dir must not skip workspace license checks"
        );

        // Restore workspace; competitor side has a disallowed license -> MUST FAIL.
        std::fs::write(&ws_manifest, &original_ws).unwrap();
        let side_meta = side
            .join(".venv/lib/python3.14/site-packages/permissive_dist-1.0.0.dist-info/METADATA");
        let original_side = std::fs::read_to_string(&side_meta).unwrap();
        std::fs::write(
            &side_meta,
            original_side.replace(
                "License-Expression: BSD-3-Clause",
                "License-Expression: SSPL-1.0",
            ),
        )
        .unwrap();
        assert_eq!(
            run(&args, &env).unwrap(),
            ExitCode::FAILURE,
            "--competitors-dir must still check competitor sides"
        );

        // Both workspace and competitor side fail simultaneously -> findings are merged.
        std::fs::write(
            &ws_manifest,
            original_ws.replace(r#"license = "Unicode-3.0""#, r#"license = "SSPL-1.0""#),
        )
        .unwrap();
        let merged = collect_findings(&args, &env).unwrap();
        let subjects: Vec<&str> = merged
            .iter()
            .map(|finding| finding.subject.as_str())
            .collect();
        assert!(
            subjects.contains(&"chromium ICU@77.1"),
            "expected workspace finding in merged findings: {subjects:?}"
        );
        assert!(
            subjects.contains(&"python permissive-dist@1.0.0"),
            "expected competitor side finding in merged findings: {subjects:?}"
        );
    }

    #[test]
    fn explicit_side_only_checks_the_side_without_workspace_install() {
        let workspace = tempfile::tempdir().unwrap();
        copy_tree(&fixtures_dir().join("notices"), workspace.path()).unwrap();
        // Workspace packages are intentionally NOT installed.
        let side = add_competitor_side(workspace.path(), "only-side").unwrap();
        let env = environment_for(workspace.path());
        let args = Arguments {
            inputs: Vec::new(),
            out: None,
            side: vec![side],
            competitors_dir: None,
        };
        assert_eq!(run(&args, &env).unwrap(), ExitCode::SUCCESS);
    }
}
