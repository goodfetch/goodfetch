//! Declarative cross-platform `competitor.toml` contract and registry discovery
//! for Layer 3 competitive benchmarking (spec #4144, ticket #4172).
//!
//! Every competitor (including first-party Foxhound and Collie adapters, external
//! `--tier core` competitors, and the 5 ecosystem scaffolds) lives in a
//! self-contained directory containing a `competitor.toml` manifest with
//! OS-aware structured argv commands (zero POSIX/bash shell wrappers), explicit
//! 2-axis profile mappings (`Base | Peak` x `Default | Matched`), and an explicit
//! per-scenario capability matrix with verified `NotSupported` reasons.
//!
//! Size: one concern — declarative `competitor.toml` manifest schema, build vs
//! guarantee separation validation, registry discovery, and unit tests.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench reads competitor manifests and probes local toolchains synchronously (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical filename of every competitor manifest.
pub const COMPETITOR_MANIFEST_FILE: &str = "competitor.toml";

/// Canonical filename for a competitor side's license exceptions file (`xtask/src/notices.rs`).
pub const COMPETITOR_LICENSES_FILE: &str = "licenses.toml";

/// Shell binaries rejected in structured `build_cmd` and `run_cmd` argv lists
/// so adapters stay native across Linux, macOS, and Windows with zero POSIX
/// shell assumptions.
const FORBIDDEN_SHELL_WRAPPERS: [&str; 10] = [
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "fish",
    "cmd",
    "cmd.exe",
    "powershell",
    "pwsh",
];

/// Supported competitor ecosystems matching the 5 copy-ready scaffolds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Ecosystem {
    /// Compiled Rust binary or Cargo crate.
    Rust,
    /// Node.js / TypeScript runtime adapter.
    Node,
    /// Python / `uv` runtime adapter.
    Python,
    /// Compiled Go binary adapter.
    Go,
    /// Local HTTP server + client bridge adapter.
    Http,
}

impl Ecosystem {
    /// Stable kebab-case ecosystem label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Node => "node",
            Self::Python => "python",
            Self::Go => "go",
            Self::Http => "http",
        }
    }
}

/// Competitive campaign tier membership.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompetitorTier {
    /// Core roster run by default in `--tier core` (< 20 min on quiet CCX53).
    Core,
    /// Optional extended competitor run under `--tier full`.
    #[default]
    Full,
    /// Copy-ready ecosystem scaffold template verified by `validate`.
    Scaffold,
}

/// Symmetric adapter execution lifecycle (eliminating legacy bug D).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LifecycleKind {
    /// Fresh `HostBackend` scope per trial: `run_cmd --spec <json> --out <json>`.
    Cold,
    /// One persistent `HostBackend` scope per block: `run_cmd --warm` speaking
    /// stdin/stdout NDJSON (`ready` -> `run` -> `done` -> `quit`).
    Warm,
}

impl LifecycleKind {
    /// Stable kebab-case lifecycle label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Warm => "warm",
        }
    }
}

/// Compile/build axis of the orthogonal 2-axis competitive matrix.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum CompileAxis {
    /// Zero PGO, zero symbol ordering, each tool's default shipped allocator.
    Base,
    /// Strictly held-out PGO and each competitor's best documented allocator/tuning.
    Peak,
}

impl CompileAxis {
    /// Stable kebab-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Peak => "peak",
        }
    }
}

/// Guarantee/feature-parity axis of the orthogonal 2-axis competitive matrix.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum GuaranteeAxis {
    /// Product defaults under scenario constraints, reported descriptively.
    Default,
    /// Aligned task settings, compared only with compatible peers.
    Matched,
}

impl GuaranteeAxis {
    /// Fetch-tier constraint shared by the Foxhound driver and trial disclosure.
    pub(crate) fn foxhound_fetch_tier(self, scenario: &str) -> &'static str {
        match (scenario, self) {
            ("auto", _) | ("handled", Self::Default) => "auto",
            ("rendered" | "w8-antibot" | "w8", _) => "browser",
            _ => "http",
        }
    }

    /// Foxhound keeps site preferences on by default. Matched crawls only
    /// check robots.txt for the polite workload (ADR 0025).
    pub(crate) fn foxhound_respects_robots_txt(self, scenario: &str) -> bool {
        match self {
            Self::Default => true,
            Self::Matched => scenario == "polite",
        }
    }

    /// Stable kebab-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Matched => "matched",
        }
    }
}

/// Standing classification of a competitor profile row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RowClass {
    /// Eligible for primary Standings rankings (e.g. Spider `jemalloc`/`mimalloc` under `Peak`).
    #[default]
    Main,
    /// Reported beside main rows without entering primary Standings.
    Supplementary,
}

/// PGO policy declared for a 2-axis profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PgoPolicy {
    /// No profile-guided optimization.
    #[default]
    None,
    /// Strictly held-out PGO training workload disjoint from Layer 3 scenarios.
    HeldOut,
}

/// Target operating system selector for resolving structured argv commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetOs {
    Linux,
    Macos,
    Windows,
}

impl TargetOs {
    /// Active compilation target OS.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }

    /// Executable suffix for this OS (`".exe"` on Windows, `""` otherwise).
    #[must_use]
    pub const fn exe_suffix(self) -> &'static str {
        match self {
            Self::Windows => ".exe",
            Self::Linux | Self::Macos => "",
        }
    }

    /// Stable kebab-case OS name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Macos => "macos",
            Self::Windows => "windows",
        }
    }
}

/// Structured OS-aware argv command with zero POSIX shell assumptions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OsCommand {
    /// Default structured argv list (`[program, arg1, ...]`).
    #[serde(default)]
    pub default: Vec<String>,
    /// Optional Linux-specific argv override.
    #[serde(default)]
    pub linux: Option<Vec<String>>,
    /// Optional macOS-specific argv override.
    #[serde(default)]
    pub macos: Option<Vec<String>>,
    /// Optional Windows-specific argv override.
    #[serde(default)]
    pub windows: Option<Vec<String>>,
    /// Optional working directory relative to the competitor directory (`{dir}` or `{workspace}` allowed).
    #[serde(default)]
    pub cwd: Option<String>,
    /// Extra environment variables injected when executing the command.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl OsCommand {
    /// Resolves the raw argv slice for `os`, falling back to `default`.
    #[must_use]
    pub fn argv_for(&self, os: TargetOs) -> &[String] {
        let override_cmd = match os {
            TargetOs::Linux => self.linux.as_deref(),
            TargetOs::Macos => self.macos.as_deref(),
            TargetOs::Windows => self.windows.as_deref(),
        };
        override_cmd.unwrap_or(&self.default)
    }

    /// Resolves placeholders (`{dir}`, `{workspace}`, `{exe_suffix}`, `{target_dir}`,
    /// `{bench_bin}`, and `{allocator}`) across argv tokens for `os` without invoking any shell.
    #[must_use]
    pub fn resolve_argv_with_allocator(
        &self,
        os: TargetOs,
        competitor_dir: &Path,
        workspace_root: &Path,
        allocator: &str,
    ) -> Vec<String> {
        self.argv_for(os)
            .iter()
            .map(|token| {
                substitute_tokens(token, os, competitor_dir, workspace_root)
                    .replace("{allocator}", allocator)
            })
            .collect()
    }

    /// Resolves placeholders (`{dir}`, `{workspace}`, `{exe_suffix}`, `{target_dir}`)
    /// across argv tokens for `os` without invoking any shell.
    #[must_use]
    pub fn resolve_argv(
        &self,
        os: TargetOs,
        competitor_dir: &Path,
        workspace_root: &Path,
    ) -> Vec<String> {
        self.resolve_argv_with_allocator(os, competitor_dir, workspace_root, "system")
    }

    /// Resolves the working directory for this command (defaulting to `competitor_dir`).
    #[must_use]
    pub fn resolve_cwd(
        &self,
        os: TargetOs,
        competitor_dir: &Path,
        workspace_root: &Path,
    ) -> PathBuf {
        match &self.cwd {
            Some(raw) => {
                let expanded = substitute_tokens(raw, os, competitor_dir, workspace_root);
                let path = PathBuf::from(expanded);
                if path.is_absolute() {
                    path
                } else {
                    competitor_dir.join(path)
                }
            }
            None => competitor_dir.to_path_buf(),
        }
    }

    /// Resolves environment variable values with safe token substitution.
    #[must_use]
    pub fn resolve_env(
        &self,
        os: TargetOs,
        competitor_dir: &Path,
        workspace_root: &Path,
    ) -> BTreeMap<String, String> {
        self.env
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    substitute_tokens(v, os, competitor_dir, workspace_root),
                )
            })
            .collect()
    }
}

/// Configuration for one `(CompileAxis, GuaranteeAxis)` cell in `competitor.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileMapping {
    /// Declared allocator (for example `system`, `mimalloc`, `jemalloc`, `v8`, `cpython`, `go-runtime`).
    pub allocator: String,
    /// Standing classification (`main` or `supplementary`).
    #[serde(default)]
    pub row_class: RowClass,
    /// PGO policy (`none` for `Base`; `none` or `held-out` for `Peak`).
    #[serde(default)]
    pub pgo: PgoPolicy,
    /// Whether linker symbol ordering is enabled (must be `false` for `Base`).
    #[serde(default)]
    pub symbol_ordering: bool,
    /// Extra structured arguments appended to `build_cmd` for this profile.
    #[serde(default)]
    pub build_args: Vec<String>,
    /// Extra structured arguments appended to `run_cmd` for this profile.
    #[serde(default)]
    pub run_args: Vec<String>,
    /// Environment variables applied for this profile.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional human disclosure explaining allocator or tuning choices.
    #[serde(default)]
    pub notes: Option<String>,
}

/// Orthogonal 2-axis profile mappings (`Base | Peak` x `Default | Matched`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TwoAxisProfiles {
    /// Opt-in `Base x Default` profile.
    #[serde(default)]
    pub base_default: Option<ProfileMapping>,
    /// Required `Base x Matched` profile (zero PGO/ordering, default shipped allocator).
    pub base_matched: ProfileMapping,
    /// Optional `Peak x Default` profile (required for first-party Products).
    #[serde(default)]
    pub peak_default: Option<ProfileMapping>,
    /// Required `Peak x Matched` profile (best documented allocator/tuning promoted to `Main`).
    pub peak_matched: ProfileMapping,
}

impl TwoAxisProfiles {
    /// Looks up the profile mapping for `(compile, guarantee)`.
    #[must_use]
    pub fn get(&self, compile: CompileAxis, guarantee: GuaranteeAxis) -> Option<&ProfileMapping> {
        match (compile, guarantee) {
            (CompileAxis::Base, GuaranteeAxis::Default) => self.base_default.as_ref(),
            (CompileAxis::Base, GuaranteeAxis::Matched) => Some(&self.base_matched),
            (CompileAxis::Peak, GuaranteeAxis::Default) => self.peak_default.as_ref(),
            (CompileAxis::Peak, GuaranteeAxis::Matched) => Some(&self.peak_matched),
        }
    }
}

/// Declared behavioral guarantee verified by `just bench validate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeclaredGuarantee {
    /// Must fetch `/robots.txt` and never fetch `/sites/*/private`.
    RespectsRobotsTxt,
    /// Must complete static HTTP scenarios without launching a browser.
    NoBrowserOnHttp,
    /// Must execute page JavaScript to discover dynamically injected links.
    ExecutesJavaScript,
    /// Must extract non-empty page title and main content matching oracle answers.
    ExtractsMainContent,
}

impl DeclaredGuarantee {
    /// Stable kebab-case wire label matching `competitor.toml`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::RespectsRobotsTxt => "respects-robots-txt",
            Self::NoBrowserOnHttp => "no-browser-on-http",
            Self::ExecutesJavaScript => "executes-java-script",
            Self::ExtractsMainContent => "extracts-main-content",
        }
    }
}

/// Per-scenario capability declaration in `competitor.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioCapability {
    /// Whether this competitor supports the scenario.
    pub supported: bool,
    /// Mandatory verified reason whenever `supported = false`.
    #[serde(default)]
    pub not_supported_reason: Option<String>,
    /// Behavioral guarantees enforced during `validate` when `supported = true`.
    #[serde(default)]
    pub guarantees: Vec<DeclaredGuarantee>,
    /// Optional maximum supported concurrency for this scenario.
    #[serde(default)]
    pub max_concurrency: Option<u32>,
}

/// Build/allocator variant declared orthogonally to guarantee selection (`#4790`).
///
/// Allows a competitor such as Spider to expose `system`, `jemalloc`, and
/// `mimalloc` builds under identical guarantees rather than overloading
/// `Default` vs `Matched` to switch allocators.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildAllocatorVariant {
    /// Declared allocator (`system`, `jemalloc`, `mimalloc`, etc.).
    pub allocator: String,
    /// Compile axis this build variant belongs to (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Standing classification (`main` or `supplementary`).
    #[serde(default)]
    pub row_class: RowClass,
    /// Extra structured arguments appended to `build_cmd` for this variant.
    #[serde(default)]
    pub build_args: Vec<String>,
    /// Optional human disclosure explaining this build/allocator variant.
    #[serde(default)]
    pub notes: Option<String>,
}

/// Role of one container service inside a containerized competitor pod (`#4672`, `#4744`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContainerServiceRole {
    /// Primary HTTP/CDP service container under benchmark.
    Primary,
    /// Auxiliary or sidecar service container (for example Redis, PostgreSQL, RabbitMQ, browser worker).
    Sidecar,
}

impl ContainerServiceRole {
    /// Stable kebab-case role label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Sidecar => "sidecar",
        }
    }
}

const fn default_service_required() -> bool {
    true
}

/// One pinned container service declared inside a containerized competitor pod (`#4672`, `#4744`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerServiceSpec {
    /// Service name within the pod (for example `"firecrawl-local"`, `"redis"`, `"nuq-postgres"`).
    pub name: String,
    /// Role (`primary` or `sidecar`).
    pub role: ContainerServiceRole,
    /// Pinned OCI image reference (or local tag built from a declared `containerfile`).
    pub image: String,
    /// Pinned `sha256:<64 hex>` digest of the upstream image or pinned build base/artifact.
    pub image_digest: String,
    /// Executable invoked inside this container service.
    pub executable: String,
    /// Whether this service is mandatory for valid pod execution.
    #[serde(default = "default_service_required")]
    pub required: bool,
    /// Effective runtime options/flags/env applied to this service.
    #[serde(default)]
    pub effective_options: BTreeMap<String, String>,
}

/// Out-of-process container scaffold metadata for `AGPL-3.0` and containerized
/// HTTP/CDP competitors (`#4672`, `#4744`, ADR 0018, ADR 0025).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerScaffoldManifest {
    /// Deployment shape distinguishing standalone binaries from multi-service stacks
    /// (for example `"standalone-zero-db-local"` vs `"self-hosted-multi-service-pod"`).
    pub deployment_shape: String,
    /// Competitor slugs that this configuration must never be conflated with
    /// (for example `firecrawl-local` declares `distinct_from = ["firecrawl"]`).
    #[serde(default)]
    pub distinct_from: Vec<String>,
    /// Primary executable invoked inside the primary container.
    pub executable: String,
    /// Primary pinned OCI image reference.
    pub image: String,
    /// Pinned `sha256:<64 hex>` digest for the primary image or pinned upstream build source.
    pub image_digest: String,
    /// Optional relative path to a pinned `Containerfile` when upstream publishes a
    /// source/crate release rather than a prebuilt OCI image (for example `firecrawl-local`).
    #[serde(default)]
    pub containerfile: Option<String>,
    /// Every container service in the pod (primary plus every auxiliary/sidecar service).
    pub services: Vec<ContainerServiceSpec>,
    /// Effective runtime options/flags/environment applied to the scaffold.
    #[serde(default)]
    pub effective_options: BTreeMap<String, String>,
    /// Hosted-only features explicitly marked unavailable to local comparison.
    #[serde(default)]
    pub unavailable_hosted_features: Vec<String>,
}

/// Complete declarative `competitor.toml` manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompetitorManifest {
    /// Canonical lowercase kebab-case slug (matches directory name).
    pub name: String,
    /// Human-readable display name for reports and Standings.
    pub display_name: String,
    /// Runtime ecosystem (`rust`, `node`, `python`, `go`, `http`).
    pub ecosystem: Ecosystem,
    /// Campaign tier (`core`, `full`, or `scaffold`).
    #[serde(default)]
    pub tier: CompetitorTier,
    /// Pinned upstream version or workspace version.
    pub version: String,
    /// Path to pinned lockfile relative to competitor directory (or `"stdlib"` when zero external deps).
    pub lockfile: String,
    /// SPDX license expression (AGPL/GPL tools remain isolated external processes).
    pub license: String,
    /// Optional upstream homepage or repository URL.
    #[serde(default)]
    pub homepage: Option<String>,
    /// Supported lifecycles (must include at least one of `cold` / `warm`).
    pub lifecycles: Vec<LifecycleKind>,
    /// Structured OS-aware build command (optional for pure interpreted adapters).
    #[serde(default)]
    pub build_cmd: OsCommand,
    /// Structured OS-aware run command (required for active OS).
    pub run_cmd: OsCommand,
    /// Orthogonal 2-axis profile mappings.
    pub profiles: TwoAxisProfiles,
    /// Explicit build/allocator variants orthogonal to guarantee selection (`#4790`).
    #[serde(default)]
    pub build_variants: Vec<BuildAllocatorVariant>,
    /// Workload-preselected documented primary allocator map (`scenario -> allocator`, `#4790`).
    #[serde(default)]
    pub primary_allocator_by_workload: BTreeMap<String, String>,
    /// Optional out-of-process container scaffold configuration (`#4672`, `#4744`).
    #[serde(default)]
    pub container: Option<ContainerScaffoldManifest>,
    /// Explicit per-scenario capability matrix.
    pub scenarios: BTreeMap<String, ScenarioCapability>,
}

impl CompetitorManifest {
    /// Resolve the builds for a compile and guarantee pair (#4790).
    /// If the matrix has no Base cell with the same guarantees, include
    /// the Base allocator variants in the Peak cell.
    #[must_use]
    pub fn resolve_cell_profiles(
        &self,
        compile: CompileAxis,
        guarantee: GuaranteeAxis,
        has_base_axis_for_guarantee: bool,
    ) -> Vec<ProfileMapping> {
        let Some(base_profile) = self.profiles.get(compile, guarantee) else {
            return Vec::new();
        };
        if self.build_variants.is_empty() {
            return vec![base_profile.clone()];
        }
        let has_base_axis_for_guarantee = has_base_axis_for_guarantee
            && self.profiles.get(CompileAxis::Base, guarantee).is_some();
        let mut resolved = Vec::new();
        for variant in &self.build_variants {
            let include = variant.compile_axis == compile
                || (compile == CompileAxis::Peak
                    && !has_base_axis_for_guarantee
                    && variant.compile_axis == CompileAxis::Base);
            if !include {
                continue;
            }
            let mut prof = base_profile.clone();
            prof.allocator.clone_from(&variant.allocator);
            prof.row_class = variant.row_class;
            prof.build_args.clone_from(&variant.build_args);
            if let Some(notes) = &variant.notes {
                prof.notes = Some(notes.clone());
            }
            resolved.push(prof);
        }
        if resolved.is_empty() {
            resolved.push(base_profile.clone());
        }
        resolved
    }

    /// Returns the workload-preselected documented primary allocator for `workload`,
    /// if declared in `primary_allocator_by_workload` (`#4790`).
    #[must_use]
    pub fn documented_primary_allocator(&self, workload: &str) -> Option<&str> {
        self.primary_allocator_by_workload
            .get(workload.trim())
            .map(String::as_str)
    }
}

/// A loaded competitor manifest paired with its on-disk directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedCompetitor {
    /// Parsed and validated manifest.
    pub manifest: CompetitorManifest,
    /// Directory containing `competitor.toml`.
    pub dir: PathBuf,
    /// Workspace root resolved for placeholder expansion.
    pub workspace_root: PathBuf,
}

impl LoadedCompetitor {
    /// Supply the workload before any service is launched, including during
    /// validation. A warm HTTP container must never inherit a rendering engine
    /// started for a different scenario.
    pub(crate) fn scenario_profile(
        &self,
        profile: &ProfileMapping,
        scenario: &str,
    ) -> ProfileMapping {
        let mut effective = profile.clone();
        if self.manifest.container.is_some() {
            effective
                .env
                .insert("GOODFETCH_BENCH_SCENARIO".to_owned(), scenario.to_owned());
        }
        effective
    }
}

/// Typed errors for loading and validating `competitor.toml` manifests.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ManifestError {
    /// Reading a manifest file failed.
    #[error("reading competitor manifest `{}`: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Parsing TOML failed.
    #[error("parsing competitor manifest `{}`: {source}", path.display())]
    Toml {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    /// One or more schema or contract invariants failed.
    #[error("invalid competitor manifest `{}`: {}", path.display(), violations.join("; "))]
    Validation {
        path: PathBuf,
        violations: Vec<String>,
    },
    /// Competitor could not be found in the registry.
    #[error("competitor `{name}` not found under `{}`", registry_dir.display())]
    NotFound { name: String, registry_dir: PathBuf },
}

/// Loads and validates `<dir>/competitor.toml`.
///
/// # Errors
///
/// Returns [`ManifestError`] on I/O, TOML syntax, or schema-contract failure.
pub fn load_competitor_dir(
    dir: &Path,
    workspace_root: &Path,
) -> Result<LoadedCompetitor, ManifestError> {
    let manifest_path = dir.join(COMPETITOR_MANIFEST_FILE);
    let raw = std::fs::read_to_string(&manifest_path).map_err(|source| ManifestError::Io {
        path: manifest_path.clone(),
        source,
    })?;
    let manifest: CompetitorManifest =
        toml::from_str(&raw).map_err(|source| ManifestError::Toml {
            path: manifest_path.clone(),
            source,
        })?;
    validate_manifest(&manifest, dir, workspace_root).map_err(|violations| {
        ManifestError::Validation {
            path: manifest_path,
            violations,
        }
    })?;
    Ok(LoadedCompetitor {
        manifest,
        dir: dir.to_path_buf(),
        workspace_root: workspace_root.to_path_buf(),
    })
}

/// Validates all static invariants of `manifest` without executing external binaries.
///
/// # Errors
///
/// Returns a non-empty list of contract violations when invalid.
pub fn validate_manifest(
    manifest: &CompetitorManifest,
    dir: &Path,
    workspace_root: &Path,
) -> Result<(), Vec<String>> {
    let mut violations = Vec::new();

    if manifest.name.is_empty()
        || !manifest
            .name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        violations.push(format!(
            "name `{}` must be non-empty lowercase ASCII kebab-case",
            manifest.name
        ));
    }
    if manifest.display_name.trim().is_empty() {
        violations.push("display_name must not be empty".to_owned());
    }
    if manifest.version.trim().is_empty() {
        violations.push("version must be pinned and non-empty".to_owned());
    }
    if manifest.license.trim().is_empty() {
        violations.push("license must be a non-empty SPDX expression".to_owned());
    }
    if manifest.lockfile.trim().is_empty() {
        violations.push("lockfile must be a relative path or `stdlib`".to_owned());
    } else if manifest.lockfile != "stdlib" {
        let lock_path = resolve_relative_or_workspace(&manifest.lockfile, dir, workspace_root);
        if !lock_path.is_file() {
            violations.push(format!(
                "declared lockfile `{}` does not exist at `{}`",
                manifest.lockfile,
                lock_path.display()
            ));
        }
    }

    if manifest.lifecycles.is_empty() {
        violations.push("lifecycles must declare at least one of `cold` or `warm`".to_owned());
    }

    check_os_command("build_cmd", &manifest.build_cmd, false, &mut violations);
    check_os_command("run_cmd", &manifest.run_cmd, true, &mut violations);

    validate_two_axis_profiles(&manifest.profiles, &mut violations);
    validate_build_variants(manifest, &mut violations);
    validate_container_scaffold(manifest, dir, &mut violations);

    if manifest.scenarios.is_empty() {
        violations.push("scenarios capability matrix must not be empty".to_owned());
    }
    let mut supported_count = 0usize;
    for (scenario, cap) in &manifest.scenarios {
        if cap.supported {
            supported_count += 1;
            if cap.max_concurrency == Some(0) {
                violations.push(format!(
                    "scenarios.{scenario}: max_concurrency must be positive"
                ));
            }
            if cap.not_supported_reason.is_some() {
                violations.push(format!(
                    "scenarios.{scenario}: `not_supported_reason` must be omitted when supported = true"
                ));
            }
        } else {
            let reason_missing = cap
                .not_supported_reason
                .as_deref()
                .is_none_or(|r| r.trim().is_empty());
            if reason_missing {
                violations.push(format!(
                    "scenarios.{scenario}: `not_supported_reason` is mandatory when supported = false"
                ));
            }
        }
    }
    if supported_count == 0 {
        violations.push("scenarios must mark at least one scenario as supported = true".to_owned());
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

fn check_os_command(
    field: &str,
    cmd: &OsCommand,
    must_be_non_empty: bool,
    violations: &mut Vec<String>,
) {
    let variants: [(&str, Option<&[String]>); 4] = [
        ("default", Some(cmd.default.as_slice())),
        ("linux", cmd.linux.as_deref()),
        ("macos", cmd.macos.as_deref()),
        ("windows", cmd.windows.as_deref()),
    ];
    for (variant, maybe_argv) in variants {
        let Some(argv) = maybe_argv else {
            continue;
        };
        if let Some(program) = argv.first() {
            if program.trim().is_empty() {
                violations.push(format!("{field}.{variant}[0] executable must not be empty"));
            }
            if is_shell_wrapper(program) {
                violations.push(format!(
                    "{field}.{variant}[0] `{program}` uses a shell wrapper; structured OS-native argv is required"
                ));
            }
        }
    }
    if must_be_non_empty {
        for os in [TargetOs::Linux, TargetOs::Macos, TargetOs::Windows] {
            if cmd.argv_for(os).is_empty() {
                violations.push(format!(
                    "{field} resolves to an empty argv on `{}`",
                    os.label()
                ));
            }
        }
    }
}

fn validate_two_axis_profiles(profiles: &TwoAxisProfiles, violations: &mut Vec<String>) {
    validate_profile(
        "profiles.base_matched",
        CompileAxis::Base,
        &profiles.base_matched,
        violations,
    );
    if let Some(base_default) = &profiles.base_default {
        validate_profile(
            "profiles.base_default",
            CompileAxis::Base,
            base_default,
            violations,
        );
        validate_build_guarantee_orthogonality(
            "base",
            base_default,
            &profiles.base_matched,
            violations,
        );
    }
    validate_profile(
        "profiles.peak_matched",
        CompileAxis::Peak,
        &profiles.peak_matched,
        violations,
    );
    if let Some(peak_default) = &profiles.peak_default {
        validate_profile(
            "profiles.peak_default",
            CompileAxis::Peak,
            peak_default,
            violations,
        );
        validate_build_guarantee_orthogonality(
            "peak",
            peak_default,
            &profiles.peak_matched,
            violations,
        );
    }
}

fn validate_build_variants(manifest: &CompetitorManifest, violations: &mut Vec<String>) {
    for (idx, variant) in manifest.build_variants.iter().enumerate() {
        if variant.allocator.trim().is_empty() {
            violations.push(format!(
                "build_variants[{idx}].allocator must be declared and non-empty"
            ));
        }
    }
    if !manifest.build_variants.is_empty() {
        for (workload, primary) in &manifest.primary_allocator_by_workload {
            if !manifest
                .build_variants
                .iter()
                .any(|v| v.allocator == *primary)
            {
                violations.push(format!(
                    "primary_allocator_by_workload.{workload} = `{primary}` does not match any declared build_variants allocator"
                ));
            }
        }
    }
}

fn is_valid_sha256_digest(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_container_scaffold(
    manifest: &CompetitorManifest,
    dir: &Path,
    violations: &mut Vec<String>,
) {
    let is_agpl = manifest.license.to_ascii_uppercase().contains("AGPL");
    if is_agpl {
        if manifest.ecosystem != Ecosystem::Http {
            violations.push(format!(
                "AGPL competitor `{}` must use `ecosystem = \"http\"` out-of-process container isolation (ADR 0018)",
                manifest.name
            ));
        }
        if manifest.lockfile != "stdlib" {
            violations.push(format!(
                "AGPL competitor `{}` must use `lockfile = \"stdlib\"` so zero AGPL packages enter any lockfile (ADR 0018)",
                manifest.name
            ));
        }
        if manifest.container.is_none() {
            violations.push(format!(
                "AGPL competitor `{}` must declare a `[container]` scaffold table with pinned image digests and services (ADR 0018)",
                manifest.name
            ));
        }
    }

    let Some(container) = &manifest.container else {
        return;
    };
    if container.deployment_shape.trim().is_empty() {
        violations.push("container.deployment_shape must be non-empty".to_owned());
    }
    if container.executable.trim().is_empty() {
        violations.push("container.executable must be non-empty".to_owned());
    }
    if container.image.trim().is_empty() {
        violations.push("container.image must be non-empty".to_owned());
    }
    if !is_valid_sha256_digest(&container.image_digest) {
        violations.push(format!(
            "container.image_digest `{}` must be a pinned `sha256:<64 hex>` digest",
            container.image_digest
        ));
    }
    if container.distinct_from.iter().any(|s| s == &manifest.name) {
        violations.push(format!(
            "container.distinct_from must not contain self slug `{}`",
            manifest.name
        ));
    }
    if let Some(cf) = &container.containerfile {
        let cf_path = dir.join(cf);
        if !cf_path.is_file() {
            violations.push(format!(
                "container.containerfile `{cf}` does not exist at `{}`",
                cf_path.display()
            ));
        }
    }
    if container.services.is_empty() {
        violations.push("container.services must declare at least one primary service".to_owned());
    }
    let mut primary_count = 0usize;
    let mut seen_services = std::collections::BTreeSet::new();
    for (idx, svc) in container.services.iter().enumerate() {
        if svc.name.trim().is_empty() {
            violations.push(format!("container.services[{idx}].name must be non-empty"));
        } else if !seen_services.insert(svc.name.as_str()) {
            violations.push(format!(
                "container.services[{idx}].name `{}` is duplicated",
                svc.name
            ));
        }
        if svc.role == ContainerServiceRole::Primary {
            primary_count += 1;
        }
        if svc.image.trim().is_empty() {
            violations.push(format!("container.services[{idx}].image must be non-empty"));
        }
        if !is_valid_sha256_digest(&svc.image_digest) {
            violations.push(format!(
                "container.services[{idx}].image_digest `{}` must be a pinned `sha256:<64 hex>` digest",
                svc.image_digest
            ));
        }
        if svc.executable.trim().is_empty() {
            violations.push(format!(
                "container.services[{idx}].executable must be non-empty"
            ));
        }
    }
    if primary_count == 0 {
        violations.push(
            "container.services must include at least one service with role = \"primary\""
                .to_owned(),
        );
    }
}

fn validate_build_guarantee_orthogonality(
    axis_label: &str,
    default_profile: &ProfileMapping,
    matched_profile: &ProfileMapping,
    violations: &mut Vec<String>,
) {
    if default_profile.allocator != matched_profile.allocator
        || default_profile.pgo != matched_profile.pgo
        || default_profile.symbol_ordering != matched_profile.symbol_ordering
    {
        violations.push(format!(
            "profiles.{axis_label}_default and profiles.{axis_label}_matched must share identical build settings (allocator/pgo/symbol_ordering); guarantee selection must stay separate from build selection (default=({}, {:?}, {}), matched=({}, {:?}, {}))",
            default_profile.allocator,
            default_profile.pgo,
            default_profile.symbol_ordering,
            matched_profile.allocator,
            matched_profile.pgo,
            matched_profile.symbol_ordering
        ));
    }
}

fn validate_profile(
    label: &str,
    axis: CompileAxis,
    profile: &ProfileMapping,
    violations: &mut Vec<String>,
) {
    if profile.allocator.trim().is_empty() {
        violations.push(format!("{label}.allocator must be declared and non-empty"));
    }
    if axis == CompileAxis::Base {
        if profile.pgo != PgoPolicy::None {
            violations.push(format!(
                "{label}.pgo must be `none` on Base compile axis (SPEC CPU 2017 fairness)"
            ));
        }
        if profile.symbol_ordering {
            violations.push(format!(
                "{label}.symbol_ordering must be `false` on Base compile axis"
            ));
        }
    }
}

/// Returns `true` when `program` invokes a POSIX or Windows shell interpreter.
#[must_use]
pub fn is_shell_wrapper(program: &str) -> bool {
    let base = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    FORBIDDEN_SHELL_WRAPPERS.contains(&base.as_str())
}

/// Discovers all valid competitor directories under `registry_dir` sorted by name.
///
/// # Errors
///
/// Returns [`ManifestError`] if reading the directory or validating any manifest fails.
pub fn discover_competitors(
    registry_dir: &Path,
    workspace_root: &Path,
) -> Result<Vec<LoadedCompetitor>, ManifestError> {
    if !registry_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut dirs = Vec::new();
    let entries = std::fs::read_dir(registry_dir).map_err(|source| ManifestError::Io {
        path: registry_dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| ManifestError::Io {
            path: registry_dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if path.is_dir() && path.join(COMPETITOR_MANIFEST_FILE).is_file() {
            dirs.push(path);
        }
    }
    dirs.sort();
    let mut loaded = Vec::with_capacity(dirs.len());
    for dir in dirs {
        loaded.push(load_competitor_dir(&dir, workspace_root)?);
    }
    Ok(loaded)
}

/// Resolved filesystem paths for a Layer 3 arm (including variant arms such as
/// `collie-guard-off`, `playwright-guard-off`, `puppeteer`, and `stagehand`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedArmPaths {
    /// Canonical competitor directory slug under the registry (for example `"playwright"`).
    pub competitor_dir: String,
    /// Full path to the resolved competitor directory.
    pub dir: PathBuf,
    /// Path to `<dir>/competitor.toml`.
    pub manifest_path: PathBuf,
    /// Path to `<dir>/licenses.toml` when present on disk.
    pub licenses_path: Option<PathBuf>,
}

/// Maps a Layer 3 trial arm identifier (including variant arms such as
/// `collie-guard-off`, `playwright-guard-off`, and separated `puppeteer` /
/// `stagehand` arms) to ordered candidate competitor directory slugs under
/// `goodfetch-bench/competitors/`.
#[must_use]
pub fn competitor_dir_candidates(arm: &str) -> Vec<String> {
    let norm = arm.trim().to_ascii_lowercase();
    match norm.as_str() {
        "foxhound"
        | "foxhound-stealth-engine"
        | "foxhound-stealth-basic"
        | "foxhound-stealth-js"
        | "foxhound-identified"
        | "goodfetch-foxhound" => vec!["foxhound".to_owned()],
        "collie"
        | "collie-stealth-engine"
        | "collie-stealth-basic"
        | "collie-stealth-js"
        | "collie-identified"
        | "goodfetch-collie"
        | "collie-guard-off"
        | "goodfetch-collie-guard-off" => {
            vec!["collie".to_owned()]
        }
        "playwright" | "playwright-guard-off" | "stock-headful-chrome" => {
            vec!["playwright".to_owned()]
        }
        "puppeteer" | "puppeteer-guard-off" => {
            vec!["puppeteer".to_owned(), "puppeteer-stagehand".to_owned()]
        }
        "stagehand" | "stagehand-guard-off" => {
            vec!["stagehand".to_owned(), "puppeteer-stagehand".to_owned()]
        }
        other => {
            if let Some(base) = other.strip_suffix("-guard-off")
                && !base.is_empty()
            {
                vec![other.to_owned(), base.to_owned()]
            } else {
                vec![other.to_owned()]
            }
        }
    }
}

/// Resolves `arm` inside `registry_dir` to its competitor directory, manifest,
/// and optional `licenses.toml` file without interpolating raw variant arm names
/// directly as directory names.
#[must_use]
pub fn resolve_arm_paths(arm: &str, registry_dir: &Path) -> Option<ResolvedArmPaths> {
    for slug in competitor_dir_candidates(arm) {
        let dir = registry_dir.join(&slug);
        let manifest_path = dir.join(COMPETITOR_MANIFEST_FILE);
        if manifest_path.is_file() {
            let licenses_candidate = dir.join(COMPETITOR_LICENSES_FILE);
            let licenses_path = licenses_candidate.is_file().then_some(licenses_candidate);
            return Some(ResolvedArmPaths {
                competitor_dir: slug,
                dir,
                manifest_path,
                licenses_path,
            });
        }
    }
    None
}

/// Resolves a competitor by `name` (or variant arm identifier) inside
/// `registry_dir` (or checks `scaffolds_dir` when `name` matches an ecosystem scaffold).
///
/// # Errors
///
/// Returns [`ManifestError`] if no matching directory exists or the manifest is invalid.
pub fn resolve_competitor(
    name: &str,
    registry_dir: &Path,
    scaffolds_dir: &Path,
    workspace_root: &Path,
) -> Result<LoadedCompetitor, ManifestError> {
    if let Some(resolved) = resolve_arm_paths(name, registry_dir) {
        return load_competitor_dir(&resolved.dir, workspace_root);
    }
    let scaffold = scaffolds_dir.join(name);
    if scaffold.join(COMPETITOR_MANIFEST_FILE).is_file() {
        return load_competitor_dir(&scaffold, workspace_root);
    }
    Err(ManifestError::NotFound {
        name: name.to_owned(),
        registry_dir: registry_dir.to_path_buf(),
    })
}

/// Default workspace root discovered from `CARGO_MANIFEST_DIR` or current working directory.
#[must_use]
pub fn default_workspace_root() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Some(parent) = manifest_dir.parent()
        && parent.join("Cargo.toml").is_file()
    {
        return parent.to_path_buf();
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Default Layer 3 competitor registry directory (`<workspace>/goodfetch-bench/competitors`).
#[must_use]
pub fn default_registry_dir(workspace_root: &Path) -> PathBuf {
    workspace_root.join("goodfetch-bench").join("competitors")
}

/// Default Layer 3 ecosystem scaffolds directory (`<workspace>/goodfetch-bench/scaffolds`).
#[must_use]
pub fn default_scaffolds_dir(workspace_root: &Path) -> PathBuf {
    workspace_root.join("goodfetch-bench").join("scaffolds")
}

/// Resolves an executable name on `PATH` across Linux, macOS, and Windows (handling `PATHEXT`).
#[must_use]
pub fn resolve_executable_on_path(program: &str) -> Option<PathBuf> {
    let candidate = Path::new(program);
    if candidate.is_absolute()
        || program.contains(std::path::MAIN_SEPARATOR)
        || program.contains('/')
    {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_owned())
            .split(';')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        vec![String::new()]
    };

    for dir in std::env::split_paths(&path_var) {
        let direct = dir.join(program);
        if direct.is_file() {
            return Some(direct);
        }
        for ext in &exts {
            if !ext.is_empty() {
                let with_ext = dir.join(format!("{program}{ext}"));
                if with_ext.is_file() {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

fn resolve_relative_or_workspace(raw: &str, dir: &Path, workspace_root: &Path) -> PathBuf {
    let expanded = substitute_tokens(raw, TargetOs::current(), dir, workspace_root);
    let path = PathBuf::from(expanded);
    if path.is_absolute() {
        path
    } else {
        dir.join(path)
    }
}

fn substitute_tokens(
    raw: &str,
    os: TargetOs,
    competitor_dir: &Path,
    workspace_root: &Path,
) -> String {
    let target_dir = workspace_root.join("target");
    let bench_bin = resolve_bench_binary(os, &target_dir);
    raw.replace("{dir}", &competitor_dir.to_string_lossy())
        .replace("{workspace}", &workspace_root.to_string_lossy())
        .replace("{target_dir}", &target_dir.to_string_lossy())
        .replace("{bench_bin}", &bench_bin.to_string_lossy())
        .replace("{exe_suffix}", os.exe_suffix())
}

fn resolve_bench_binary(os: TargetOs, target_dir: &Path) -> PathBuf {
    let exe_name = format!("goodfetch-bench{}", os.exe_suffix());
    if let Ok(current) = std::env::current_exe() {
        if current
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == exe_name)
        {
            return current;
        }
        if let Some(dir) = current.parent() {
            let direct = dir.join(&exe_name);
            if direct.is_file() {
                return direct;
            }
            if dir.file_name().is_some_and(|n| n == "deps")
                && let Some(profile_dir) = dir.parent()
            {
                let sibling = profile_dir.join(&exe_name);
                if sibling.is_file() {
                    return sibling;
                }
            }
        }
    }
    for profile in ["release", "debug"] {
        let candidate = target_dir.join(profile).join(&exe_name);
        if candidate.is_file() {
            return candidate;
        }
    }
    target_dir.join("debug").join(&exe_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> CompetitorManifest {
        let mut scenarios = BTreeMap::new();
        scenarios.insert(
            "raw".to_owned(),
            ScenarioCapability {
                supported: true,
                not_supported_reason: None,
                guarantees: vec![DeclaredGuarantee::NoBrowserOnHttp],
                max_concurrency: Some(64),
            },
        );
        scenarios.insert(
            "rendered".to_owned(),
            ScenarioCapability {
                supported: false,
                not_supported_reason: Some("HTTP-only client without JS engine".to_owned()),
                guarantees: Vec::new(),
                max_concurrency: None,
            },
        );
        CompetitorManifest {
            name: "sample-http".to_owned(),
            display_name: "Sample HTTP".to_owned(),
            ecosystem: Ecosystem::Python,
            tier: CompetitorTier::Scaffold,
            version: "1.0.0".to_owned(),
            lockfile: "stdlib".to_owned(),
            license: "MIT".to_owned(),
            homepage: None,
            lifecycles: vec![LifecycleKind::Cold, LifecycleKind::Warm],
            build_cmd: OsCommand::default(),
            run_cmd: OsCommand {
                default: vec!["python3".to_owned(), "{dir}/adapter.py".to_owned()],
                windows: Some(vec!["python".to_owned(), "{dir}/adapter.py".to_owned()]),
                ..OsCommand::default()
            },
            profiles: TwoAxisProfiles {
                base_default: None,
                base_matched: ProfileMapping {
                    allocator: "cpython".to_owned(),
                    row_class: RowClass::Main,
                    pgo: PgoPolicy::None,
                    symbol_ordering: false,
                    build_args: Vec::new(),
                    run_args: Vec::new(),
                    env: BTreeMap::new(),
                    notes: None,
                },
                peak_default: None,
                peak_matched: ProfileMapping {
                    allocator: "cpython".to_owned(),
                    row_class: RowClass::Main,
                    pgo: PgoPolicy::None,
                    symbol_ordering: false,
                    build_args: Vec::new(),
                    run_args: Vec::new(),
                    env: BTreeMap::new(),
                    notes: None,
                },
            },
            build_variants: Vec::new(),
            primary_allocator_by_workload: BTreeMap::new(),
            container: None,
            scenarios,
        }
    }

    #[test]
    fn valid_manifest_passes_and_resolves_os_overrides() {
        let m = sample_manifest();
        let dir = Path::new("/tmp/comp");
        let ws = Path::new("/tmp/ws");
        assert!(validate_manifest(&m, dir, ws).is_ok());
        assert_eq!(
            m.run_cmd.resolve_argv(TargetOs::Linux, dir, ws),
            vec!["python3", "/tmp/comp/adapter.py"]
        );
        assert_eq!(
            m.run_cmd.resolve_argv(TargetOs::Windows, dir, ws),
            vec!["python", "/tmp/comp/adapter.py"]
        );
    }

    #[test]
    fn supported_scenario_needs_a_positive_concurrency_ceiling() {
        let mut manifest = sample_manifest();
        manifest
            .scenarios
            .get_mut("raw")
            .expect("raw")
            .max_concurrency = Some(0);
        let violations =
            validate_manifest(&manifest, Path::new("."), Path::new(".")).expect_err("zero");
        assert!(
            violations
                .iter()
                .any(|message| message.contains("max_concurrency"))
        );
    }

    #[test]
    fn rejects_shell_wrapper_in_run_or_build_cmd() {
        let mut m = sample_manifest();
        m.run_cmd.default = vec!["bash".to_owned(), "-c".to_owned(), "echo hi".to_owned()];
        let err = validate_manifest(&m, Path::new("."), Path::new(".")).unwrap_err();
        assert!(
            err.iter().any(|e| e.contains("shell wrapper")),
            "expected shell wrapper rejection, got: {err:?}"
        );
    }

    #[test]
    fn rejects_unsupported_scenario_without_reason() {
        let mut m = sample_manifest();
        m.scenarios.insert(
            "polite".to_owned(),
            ScenarioCapability {
                supported: false,
                not_supported_reason: None,
                guarantees: Vec::new(),
                max_concurrency: None,
            },
        );
        let err = validate_manifest(&m, Path::new("."), Path::new(".")).unwrap_err();
        assert!(
            err.iter().any(|e| e.contains("not_supported_reason")),
            "expected not_supported_reason rejection, got: {err:?}"
        );
    }

    #[test]
    fn rejects_pgo_or_symbol_ordering_on_base_axis() {
        let mut m = sample_manifest();
        m.profiles.base_matched.pgo = PgoPolicy::HeldOut;
        m.profiles.base_matched.symbol_ordering = true;
        let err = validate_manifest(&m, Path::new("."), Path::new(".")).unwrap_err();
        assert!(err.iter().any(|e| e.contains("pgo must be `none`")));
        assert!(
            err.iter()
                .any(|e| e.contains("symbol_ordering must be `false`"))
        );
    }

    #[test]
    fn variant_arms_resolve_to_canonical_manifests_and_licenses() {
        assert_eq!(
            competitor_dir_candidates("collie-guard-off"),
            vec!["collie"]
        );
        assert_eq!(
            competitor_dir_candidates("playwright-guard-off"),
            vec!["playwright"]
        );
        assert_eq!(
            competitor_dir_candidates("puppeteer"),
            vec!["puppeteer", "puppeteer-stagehand"]
        );
        assert_eq!(
            competitor_dir_candidates("stagehand"),
            vec!["stagehand", "puppeteer-stagehand"]
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        let reg = tmp.path().join("competitors");
        let scaffolds = tmp.path().join("scaffolds");
        let write_comp = |slug: &str, with_licenses: bool| {
            let dir = reg.join(slug);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let mut m = sample_manifest();
            m.name = slug.to_owned();
            std::fs::write(
                dir.join(COMPETITOR_MANIFEST_FILE),
                toml::to_string(&m).expect("toml"),
            )
            .expect("write manifest");
            if with_licenses {
                std::fs::write(dir.join(COMPETITOR_LICENSES_FILE), "# ok\n")
                    .expect("write licenses");
            }
        };

        write_comp("collie", false);
        write_comp("playwright", true);
        write_comp("puppeteer-stagehand", true);

        let collie_paths =
            resolve_arm_paths("collie-guard-off", &reg).expect("collie-guard-off resolves");
        assert_eq!(collie_paths.competitor_dir, "collie");
        assert!(collie_paths.licenses_path.is_none());

        let pw_paths =
            resolve_arm_paths("playwright-guard-off", &reg).expect("playwright-guard-off resolves");
        assert_eq!(pw_paths.competitor_dir, "playwright");
        assert_eq!(
            pw_paths.licenses_path,
            Some(reg.join("playwright").join(COMPETITOR_LICENSES_FILE))
        );

        let pup_shared = resolve_arm_paths("puppeteer", &reg).expect("puppeteer resolves shared");
        assert_eq!(pup_shared.competitor_dir, "puppeteer-stagehand");
        assert!(pup_shared.licenses_path.is_some());

        let stage_shared = resolve_arm_paths("stagehand", &reg).expect("stagehand resolves shared");
        assert_eq!(stage_shared.competitor_dir, "puppeteer-stagehand");

        // Dedicated directories take precedence over shared fallback when present.
        write_comp("puppeteer", true);
        write_comp("stagehand", true);
        let pup_dedicated =
            resolve_arm_paths("puppeteer", &reg).expect("puppeteer resolves dedicated");
        assert_eq!(pup_dedicated.competitor_dir, "puppeteer");
        let stage_dedicated =
            resolve_arm_paths("stagehand", &reg).expect("stagehand resolves dedicated");
        assert_eq!(stage_dedicated.competitor_dir, "stagehand");

        let loaded_pw =
            resolve_competitor("playwright-guard-off", &reg, &scaffolds, tmp.path()).expect("pw");
        assert_eq!(loaded_pw.manifest.name, "playwright");

        assert_eq!(
            competitor_dir_candidates("stock-headful-chrome"),
            vec!["playwright".to_owned()]
        );
        let headful_paths = resolve_arm_paths("stock-headful-chrome", &reg)
            .expect("stock-headful-chrome resolves to playwright");
        assert_eq!(headful_paths.competitor_dir, "playwright");
        assert_eq!(
            headful_paths.licenses_path,
            Some(reg.join("playwright").join(COMPETITOR_LICENSES_FILE))
        );
    }

    #[test]
    fn agpl_competitor_requires_http_stdlib_and_pinned_container_manifest() {
        let mut m = sample_manifest();
        m.name = "agpl-sample".to_owned();
        m.license = "AGPL-3.0-only".to_owned();
        let err = validate_manifest(&m, Path::new("."), Path::new(".")).unwrap_err();
        assert!(
            err.iter().any(|e| e.contains("ecosystem = \"http\"")),
            "expected ecosystem = http violation, got {err:?}"
        );
        assert!(
            err.iter().any(|e| e.contains("[container]")),
            "expected missing [container] violation, got {err:?}"
        );

        let digest = format!("sha256:{}", "a".repeat(64));
        m.ecosystem = Ecosystem::Http;
        m.lockfile = "stdlib".to_owned();
        m.container = Some(ContainerScaffoldManifest {
            deployment_shape: "standalone-zero-db-local".to_owned(),
            distinct_from: vec!["firecrawl".to_owned()],
            executable: "firecrawl-local".to_owned(),
            image: "localhost/goodfetch-firecrawl-local:0.1.1".to_owned(),
            image_digest: digest.clone(),
            containerfile: None,
            services: vec![ContainerServiceSpec {
                name: "firecrawl-local".to_owned(),
                role: ContainerServiceRole::Primary,
                image: "localhost/goodfetch-firecrawl-local:0.1.1".to_owned(),
                image_digest: digest,
                executable: "firecrawl-local".to_owned(),
                required: true,
                effective_options: BTreeMap::from([(
                    "FIRECRAWL_CLOUD".to_owned(),
                    "off".to_owned(),
                )]),
            }],
            effective_options: BTreeMap::from([("FIRECRAWL_CLOUD".to_owned(), "off".to_owned())]),
            unavailable_hosted_features: vec!["firecrawl-cloud-search".to_owned()],
        });
        assert!(
            validate_manifest(&m, Path::new("."), Path::new(".")).is_ok(),
            "valid AGPL container manifest should pass"
        );

        // Reject unpinned digest and missing primary service.
        let mut bad = m.clone();
        if let Some(c) = &mut bad.container {
            c.image_digest = "latest".to_owned();
            c.services[0].role = ContainerServiceRole::Sidecar;
        }
        let err = validate_manifest(&bad, Path::new("."), Path::new(".")).unwrap_err();
        assert!(
            err.iter().any(|e| e.contains("sha256:<64 hex>")),
            "expected unpinned digest rejection, got {err:?}"
        );
        assert!(
            err.iter().any(|e| e.contains("role = \"primary\"")),
            "expected missing primary service rejection, got {err:?}"
        );
    }
}
