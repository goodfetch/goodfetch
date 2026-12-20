//! `xtask test-tools` (ADRs 0062 and 0094): `build` builds the commit's
//! executables that tests run, each one the workspace has, with the tests'
//! own Cargo profile and in one invocation of their own, so both Products'
//! executables share one resolution of features; then writes the test tool
//! manifest of their absolute paths, which `goodfetch-test-support`'s
//! `tools()` and `goodfetch-test-env` read. It is not the test build's
//! invocation: there, the dev-dependencies' features (test support's Tokio `test-util` among
//! them) would reach the executables, which tests then would not run as they
//! ship, so the crates whose features differ compile twice per suite (ADR
//! 0094's note).
//! `just test` runs it before any
//! runner starts, in every suite but Quick, whose in-process tests use no
//! tool (the implementation audit of 2026-11-25, measure 1). With `--shipped-target`, it builds for the Rust target
//! the Products ship for on this host, the static musl one on Linux (ADR
//! 0024), so `just targets` and `just rss` measure what users run. A
//! `*-linux-musl` build runs through [`MUSL_CARGO`], the static musl
//! toolchain's Cargo (ADR 0024's note of 2026-11-06), as the Release suite's
//! musl cells build. [`ToolManifest`] is the manifest's one reader in
//! `xtask`, and `path` reads it for a script.
//!
//! Beside the manifest, `build` writes its input record ([`inputs`]), by
//! which a test is refused tools older than their sources.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and process bans target async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::SystemTime;

use anyhow::{Context as _, Result, bail};
use goodfetch_protocol::catalog::Product;
use serde::{Deserialize, Serialize};

use self::inputs::InputRecord;
use crate::environment::Environment;
use crate::metadata;
use crate::output;
use crate::products;

mod inputs;

/// An executable a test may run, named as its entry in the test tool
/// manifest.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub(crate) enum Tool {
    Collie,
    Foxhound,
    ProvingGround,
    TestEnv,
    ScriptedEngine,
    ScriptedPlugin,
    ConfinementProbe,
    Conformance,
    StubGateway,
}

impl Tool {
    const ALL: [Self; 9] = [
        Self::Collie,
        Self::Foxhound,
        Self::ProvingGround,
        Self::TestEnv,
        Self::ScriptedEngine,
        Self::ScriptedPlugin,
        Self::ConfinementProbe,
        Self::Conformance,
        Self::StubGateway,
    ];

    /// Its binary's name.
    fn binary(self) -> &'static str {
        match self {
            Self::Collie => products::COLLIE.package,
            Self::Foxhound => products::FOXHOUND.package,
            Self::ProvingGround => "goodfetch-proving-ground",
            Self::TestEnv => "goodfetch-test-env",
            Self::ScriptedEngine => "goodfetch-scripted-engine",
            Self::ScriptedPlugin => "goodfetch-scripted-plugin",
            Self::ConfinementProbe => "goodfetch-confinement-probe",
            Self::Conformance => "goodfetch-conformance",
            Self::StubGateway => "goodfetch-stub-gateway",
        }
    }

    /// `product`'s executable.
    pub(crate) fn of_product(product: Product) -> Self {
        match product {
            Product::Collie => Self::Collie,
            Product::Foxhound => Self::Foxhound,
        }
    }

    /// The tool whose binary is `name`.
    fn of_binary(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.binary() == name)
    }

    /// Its entry's name in the manifest.
    fn entry(self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .expect("invariant: a tool serializes as its entry's name")
    }
}

/// The test tool manifest: each tool's absolute path. An entry no [`Tool`]
/// names fails to parse, so a renamed entry is an error at once, never a
/// tool the manifest seems to lack.
#[derive(Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct ToolManifest(BTreeMap<Tool, PathBuf>);

impl ToolManifest {
    /// The manifest at `path`.
    pub(crate) fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// `tool`'s executable, when the manifest names one.
    pub(crate) fn get(&self, tool: Tool) -> Option<&Path> {
        self.0.get(&tool).map(PathBuf::as_path)
    }

    /// `tool`'s executable, which a command that runs it needs.
    pub(crate) fn path(&self, tool: Tool) -> Result<&Path> {
        self.get(tool).with_context(|| {
            format!(
                "the test tool manifest names no executable of {}",
                tool.entry()
            )
        })
    }
}

/// The tools among the executables a Cargo build reports in `output`, its
/// JSON messages.
fn built_tools(output: &[u8]) -> Result<ToolManifest> {
    let mut built = ToolManifest::default();
    for message in crate::child_cargo::messages(output)? {
        let (Some(target), Some(executable)) = (message.target, message.executable) else {
            continue;
        };
        if message.reason != "compiler-artifact" || !target.kind.iter().any(|kind| kind == "bin") {
            continue;
        }
        if let Some(tool) = Tool::of_binary(&target.name) {
            built.0.insert(tool, executable);
        }
    }
    Ok(built)
}

/// The Cargo of the static musl build, from the workspace's folder: Zig
/// through cargo-zigbuild at the versions `ci/musl/toolchain.sh` pins.
pub(crate) const MUSL_CARGO: &str = "ci/musl/cargo";

/// `xtask test-tools`'s commands.
#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Builds the commit's executables that tests run and writes the test
    /// tool manifest of their paths.
    Build(Arguments),
    /// Prints one tool's path in a test tool manifest, and fails when it
    /// names none: how a script reads the manifest.
    Path {
        /// The tool.
        tool: Tool,
        /// The test tool manifest.
        #[arg(long)]
        manifest: PathBuf,
    },
}

/// `xtask test-tools build`'s arguments.
#[derive(clap::Args)]
pub(crate) struct Arguments {
    /// The Cargo profile the tests build with.
    #[arg(long)]
    cargo_profile: String,
    /// The Rust target the tests build for, when they build for one.
    #[arg(long, conflicts_with = "shipped_target")]
    target: Option<String>,
    /// Builds for the Rust target the Products ship for on this host:
    /// `<arch>-unknown-linux-musl` on Linux (ADR 0024), the host's own
    /// elsewhere.
    #[arg(long)]
    shipped_target: bool,
    /// Builds only this tool, repeatable; every tool the workspace has by
    /// default.
    #[arg(long = "tool")]
    tools: Vec<Tool>,
    /// Names this executable as both Products' in the manifest, in place of
    /// the ones built: a skew run's engine (`GOODFETCH_TEST_ENGINE`).
    #[arg(long)]
    engine: Option<PathBuf>,
    /// Where to write the manifest.
    #[arg(long)]
    out: PathBuf,
}

/// The Rust target the Products ship for on `os` and `arch`, as
/// `std::env::consts` name them, when it is not the host's own build: on
/// Linux the static musl binary (ADR 0024); macOS and Windows ship the
/// host's own target.
pub(crate) fn shipped_target_of(os: &str, arch: &str) -> Option<String> {
    (os == "linux").then(|| format!("{arch}-unknown-linux-musl"))
}

/// The Rust target the Products ship for on this host, as
/// [`shipped_target_of`] gives it.
pub(crate) fn shipped_target() -> Option<String> {
    shipped_target_of(std::env::consts::OS, std::env::consts::ARCH)
}

/// The Cargo that builds for `target`: the static musl toolchain's for a
/// `*-linux-musl` one, else `cargo`.
fn build_cargo(target: Option<&str>, cargo: &OsStr, root: &Path) -> OsString {
    if target.is_some_and(|target| target.ends_with("-linux-musl")) {
        let script = root.join(MUSL_CARGO);
        std::path::absolute(&script)
            .unwrap_or(script)
            .into_os_string()
    } else {
        cargo.to_owned()
    }
}

pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    match command {
        Command::Build(arguments) => build(&arguments, environment),
        Command::Path { tool, manifest } => {
            let manifest = ToolManifest::read(&environment.path(&manifest))?;
            output::line(&manifest.path(tool)?.display().to_string());
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Builds `tools` with `cargo_profile` and writes the test tool manifest (and
/// its input record) to `out`.
pub(crate) fn build_manifest(
    cargo_profile: &str,
    tools: &[Tool],
    out: &Path,
    environment: &Environment,
) -> Result<()> {
    let arguments = Arguments {
        cargo_profile: cargo_profile.to_owned(),
        target: None,
        shipped_target: false,
        tools: tools.to_vec(),
        engine: None,
        out: out.to_path_buf(),
    };
    build(&arguments, environment).map(|_| ())
}

fn build(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    let target = if arguments.shipped_target {
        shipped_target()
    } else {
        arguments.target.clone()
    };
    let (cargo, root) = (environment.cargo.as_os_str(), environment.root.as_path());
    let mut binaries = Vec::new();
    let mut features = BTreeSet::new();
    let mut package_manifests = Vec::new();
    let (packages, target_directory) = metadata::packages_and_target_directory(cargo, root)?;
    for package in packages {
        package_manifests.push(package.manifest_path);
        for target in package.targets {
            if !target.kind.iter().any(|kind| kind == "bin") {
                continue;
            }
            let Some(tool) = Tool::of_binary(&target.name) else {
                continue;
            };
            if !arguments.tools.is_empty() && !arguments.tools.contains(&tool) {
                continue;
            }
            // A Product's binary target requires its `executable` feature
            // (ADR 0094). Named alone, a feature applies to each selected
            // package that has it; `<package>/<feature>` would name the
            // package's dev-dependency on itself, which a build leaves off.
            features.extend(target.required_features);
            binaries.push(tool);
        }
    }
    if let Some(missing) = arguments.tools.iter().find(|tool| !binaries.contains(tool)) {
        bail!(
            "the workspace has no executable {} for the test tool manifest's {}",
            missing.binary(),
            missing.entry()
        );
    }
    let mut manifest = ToolManifest::default();
    // Cargo names its prerequisites by absolute paths from this folder.
    let folder = std::path::absolute(root).context("finding the workspace's absolute path")?;
    let started = SystemTime::now();
    if !binaries.is_empty() {
        let build = build_cargo(target.as_deref(), cargo, root);
        let mut command = crate::child_cargo::command(&build);
        command
            .args(["build", "--message-format", "json-render-diagnostics"])
            .args(["--profile", &arguments.cargo_profile])
            .args(target.iter().flat_map(|target| ["--target", target]))
            .args(binaries.iter().flat_map(|tool| ["--bin", tool.binary()]))
            .args(
                (!features.is_empty())
                    .then(|| {
                        let names: Vec<String> = features.into_iter().collect();
                        ["--features".to_owned(), names.join(",")]
                    })
                    .into_iter()
                    .flatten(),
            )
            .current_dir(root)
            .stderr(Stdio::inherit());
        let output = command.output().context("running cargo build")?;
        if !output.status.success() {
            bail!("cargo build of the test tools failed");
        }
        manifest = built_tools(&output.stdout)?;
    }
    for tool in &binaries {
        if !manifest.0.contains_key(tool) {
            bail!("cargo build reported no executable for {}", tool.binary());
        }
    }
    // Of the tools built here: a skew run's engine was built elsewhere.
    let executables: Vec<&Path> = manifest.0.values().map(PathBuf::as_path).collect();
    let workspace = inputs::Workspace {
        folder: &folder,
        target_directory: &target_directory,
        package_manifests: &package_manifests,
    };
    let record = InputRecord::of(&workspace, &executables, started)?;
    if let Some(engine) = &arguments.engine {
        let engine = std::path::absolute(environment.path(engine))
            .with_context(|| format!("finding {}'s absolute path", engine.display()))?;
        for product in [Tool::Collie, Tool::Foxhound] {
            manifest.0.insert(product, engine.clone());
        }
    }
    write(&environment.path(&arguments.out), &manifest, &record)?;
    Ok(ExitCode::SUCCESS)
}

/// Writes `manifest` at `out` and `record`, its input record, beside it.
fn write(out: &Path, manifest: &ToolManifest, record: &InputRecord) -> Result<()> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    // The record first: a manifest never stands beside an older build's.
    record.write_beside(out)?;
    let mut text = serde_json::to_string_pretty(manifest)?;
    text.push('\n');
    std::fs::write(out, text).with_context(|| format!("writing {}", out.display()))
}

#[cfg(test)]
mod tests;
