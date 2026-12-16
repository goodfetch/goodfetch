//! Deterministic transitive content-key engine for Level 1 sub-block caching
//! and Level 2 per-test journal invalidation across all gate tiers (ADR 0135,
//! spec `#4371` / `#4372`).
//!
//! Decouples cache identity from positional chunking by hashing canonical
//! logical `subblock_id`s over committed git blob OIDs (`HEAD^{tree}`),
//! transitive Cargo/TypeScript/Python dependency closures, Cargo dep-info
//! (failing closed to `HEAD^{tree}` whenever required dep-info is missing),
//! string-literal unowned file readers, `host_fingerprint`, `quarantine.toml`,
//! `ci/known-failures.toml`, and tier-appropriate `GOODFETCH_ORDER_SEED`.
//!
//! Size: single cohesive concern — canonical sub-block identity, deterministic
//! SHA-256 input digestion, and fail-closed dep-info/reader closure rules.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Phase B MR3/MR5/MR6 wires subblock_key into dag_exec and t3-run (#4371)"
    )
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::SystemTime;

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::evidence::{Read as EvidenceRead, RustInputs};
use super::plan::Layer;
use super::steps::Step;
use crate::affected::{self, Job, RepoPath, WorkspaceMembers, strip_runner_prefix};
use crate::git;
use crate::runners::Runner;

/// Domain prefix for Level 1/2 sub-block content keys (`goodfetch-subblock-v2`).
const CONTENT_KEY_DOMAIN: &[u8] = b"goodfetch-subblock-v2\n";

/// Shared test harness and runtime inputs hashed into every sub-block key.
const SHARED_HARNESS_INPUTS: [&str; 23] = [
    ".config/nextest.toml",
    ".cargo",
    "rust-toolchain.toml",
    "Cargo.toml",
    "Cargo.lock",
    "quarantine.toml",
    "ci/gate-build-env.sh",
    "ci/just/test.just",
    "ci/just/gate.just",
    "justfile",
    "ci/pre-merge.sh",
    "ci/keep-going.sh",
    "ci/os-services.sh",
    "ci/nextest-skips.sh",
    "ci/quick-nextest.sh",
    "ci/insta-nextest-wrapper.sh",
    "ci/doctest-run.sh",
    "ci/doctest-env.sh",
    "proving-ground/pages",
    "proving-ground/fixtures",
    "test-support/fixtures",
    "chromium",
    concat!(crate::products::collie_folder!(), "/src/pins.json"),
];

/// Runner-affecting `xtask` files and module folders hashed into every
/// sub-block key (sub-blocks owning `xtask` additionally hash all of `xtask/`).
const XTASK_RUNNER_INPUTS: [&str; 28] = [
    "xtask/Cargo.toml",
    "xtask/src/quarantine.rs",
    "xtask/src/quarantine",
    "xtask/src/test_tools.rs",
    "xtask/src/test_tools",
    "xtask/src/docs_samples.rs",
    "xtask/src/docs_samples",
    "xtask/src/journeys.rs",
    "xtask/src/journeys",
    "xtask/src/stress.rs",
    "xtask/src/stress",
    "xtask/src/repeat.rs",
    "xtask/src/repeat",
    "xtask/src/runners.rs",
    "xtask/src/runners",
    "xtask/src/known_failures.rs",
    "xtask/src/known_failures",
    "xtask/src/junit.rs",
    "xtask/src/junit",
    "xtask/src/gate/subblock_key.rs",
    "xtask/src/gate/subblock_cache.rs",
    "xtask/src/gate/subblock_exec.rs",
    "xtask/src/gate/dag_exec.rs",
    "xtask/src/gate/dag_exec",
    "xtask/src/gate/journal.rs",
    "xtask/src/gate/verdict.rs",
    "xtask/src/gate/inventory.rs",
    "xtask/src/gate/t3.rs",
];

/// Core test-tools binary crates whose `built_from` closures are hashed into
/// `smoke-journeys`, `t3-journeys`, and `t3-conformance` sub-blocks.
const SMOKE_TEST_TOOL_CRATES: [&str; 6] = [
    crate::products::COLLIE.package,
    crate::products::FOXHOUND.package,
    "goodfetch-proving-ground",
    "goodfetch-test-env",
    "goodfetch-scripted-engine",
    "goodfetch-scripted-plugin",
];

/// Workspace-hack crates that affect Cargo feature unification across workspace
/// builds when present.
const WORKSPACE_HACK_CRATES: [&str; 2] =
    ["goodfetch-workspace-hack", "goodfetch-dev-workspace-hack"];

/// Source extensions scanned for unowned file string literals.
const LITERAL_SOURCE_EXTENSIONS: [&str; 7] = ["rs", "ts", "tsx", "mts", "js", "mjs", "py"];

/// Validated 64-character lowercase hexadecimal SHA-256 content key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ContentKey(String);

impl ContentKey {
    /// Parses and validates a 64-character lowercase hex SHA-256 content key.
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        ensure!(
            Self::is_valid(raw),
            "invalid sub-block content key {raw:?}: expected 64 lowercase hexadecimal characters"
        );
        Ok(Self(raw.to_owned()))
    }

    /// Returns whether `raw` is a canonical 64-char lowercase hex SHA-256.
    pub(crate) fn is_valid(raw: &str) -> bool {
        raw.len() == 64
            && raw
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ContentKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated canonical logical sub-block identifier (e.g., `nextest:goodfetch-engine`,
/// `vitest:sdks/typescript/collie`, `vitest::unowned`, `smoke:nextest`,
/// `stress:t2:nextest:goodfetch-engine`, `t3-nextest:goodfetch-foxhound`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SubblockId(String);

impl SubblockId {
    /// Validates and constructs a [`SubblockId`]. Rejects empty strings,
    /// control/whitespace characters, backslashes, and `..` path traversal.
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        ensure!(
            !raw.is_empty() && raw.len() <= 256,
            "invalid subblock_id {raw:?}: must be 1..=256 bytes"
        );
        ensure!(
            !raw.bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'\\'),
            "invalid subblock_id {raw:?}: contains whitespace, control character, or backslash"
        );
        ensure!(
            !raw.contains(".."),
            "invalid subblock_id {raw:?}: must not contain `..`"
        );
        ensure!(
            !raw.starts_with('/') && !raw.ends_with('/'),
            "invalid subblock_id {raw:?}: must not start or end with `/`"
        );
        Ok(Self(raw.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Filesystem-safe deterministic slug suitable for journal filenames and
    /// evidence directory labels (zero path separators, collision-free via
    /// short SHA-256 suffix when punctuation is normalized).
    pub(crate) fn slug(&self) -> String {
        let mut safe = String::with_capacity(self.0.len() + 10);
        for ch in self.0.chars() {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                safe.push(ch);
            } else {
                safe.push('_');
            }
        }
        let hash = format!("{:x}", Sha256::digest(self.0.as_bytes()));
        format!("{safe}-{}", &hash[..8])
    }
}

impl fmt::Display for SubblockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Gate suite / tier envelope included in every sub-block key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SubblockSuite {
    Quick,
    PreMerge,
    T2,
    T3,
    Release,
}

impl SubblockSuite {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::PreMerge => "pre-merge",
            Self::T2 => "t2",
            Self::T3 => "t3",
            Self::Release => "release",
        }
    }
}

/// Stress execution tier for `stress:<tier>:<runner>:<member>` sub-blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StressTier {
    T2,
    T3,
}

impl StressTier {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::T2 => "t2",
            Self::T3 => "t3",
        }
    }
}

/// Canonical logical sub-block kind determining its `subblock_id`, runner
/// label, and exact transitive input closure.
///
/// For `Nextest` and `T3Nextest`, `binary` selects the granularity:
/// - `None`: crate-level sub-block (`nextest:<krate>`, `t3-nextest:<krate>`),
///   preserving single-binary / crate-level callers and existing tests.
/// - `Some(bin)`: binary-level sub-block (`nextest:<krate>::<bin>`,
///   `t3-nextest:<krate>::<bin>`), where `<bin>` uses a collision-free suffix
///   matching nextest's `binary_id`:
///   - integration test target (`kind == "test"`): `<target_name>`
///     (e.g. `"it_gate"` -> `t3-nextest:xtask::it_gate`, nextest `binary_id` = `xtask::it_gate`);
///   - executable unit-test target (`kind == "bin"`): `"bin/<target_name>"`
///     (e.g. `"bin/xtask"` -> `t3-nextest:xtask::bin/xtask`, nextest `binary_id` = `xtask::bin/xtask`);
///   - library / proc-macro unit-test target: [`crate::junit::NEXTEST_LIB_BINARY`]
///     (`"lib/crate"` -> `t3-nextest:<krate>::lib/crate`, nextest `binary_id` = `<krate>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SubblockKind {
    Nextest {
        krate: String,
        binary: Option<String>,
    },
    Rustdoc {
        krate: String,
    },
    Vitest {
        /// Workspace package folder (`None` for `vitest::unowned`).
        package: Option<String>,
    },
    Playwright {
        /// Workspace package folder (`None` for `playwright::unowned`).
        package: Option<String>,
    },
    Pytest {
        /// Workspace package folder (`None` for `pytest::unowned`).
        package: Option<String>,
    },
    Smoke {
        runner: Runner,
        /// Canonical lines from `selection.tsv` for this runner.
        selection_lines: Vec<String>,
        /// Owning workspace members for selected smoke tests.
        owning_members: BTreeSet<String>,
    },
    Stress {
        tier: StressTier,
        runner: Runner,
        member: String,
        /// `(required_count, test_id)` pairs selected by `xtask stress select`.
        selected_tests: Vec<(u32, String)>,
    },
    T3Nextest {
        krate: String,
        binary: Option<String>,
    },
    T3Docker {
        krate: String,
    },
    T3Vitest {
        package: Option<String>,
    },
    T3Playwright {
        package: Option<String>,
    },
    T3Pytest {
        package: Option<String>,
    },
    T3Journeys {
        runner: Runner,
        owning_members: BTreeSet<String>,
    },
    T3Conformance {
        runner: Runner,
        owning_members: BTreeSet<String>,
    },
    T3Visual,
    T3LintDocs,
}

impl SubblockKind {
    /// Canonical `subblock_id` string for this kind.
    pub(crate) fn subblock_id(&self) -> Result<SubblockId> {
        let raw = match self {
            Self::Nextest {
                krate,
                binary: None,
            } => format!("nextest:{krate}"),
            Self::Nextest {
                krate,
                binary: Some(bin),
            } => format!("nextest:{krate}::{bin}"),
            Self::Rustdoc { krate } => format!("rustdoc:{krate}"),
            Self::Vitest { package: Some(pkg) } => format!("vitest:{}", strip_runner_prefix(pkg)),
            Self::Vitest { package: None } => "vitest::unowned".to_owned(),
            Self::Playwright { package: Some(pkg) } => {
                format!("playwright:{}", strip_runner_prefix(pkg))
            }
            Self::Playwright { package: None } => "playwright::unowned".to_owned(),
            Self::Pytest { package: Some(pkg) } => format!("pytest:{}", strip_runner_prefix(pkg)),
            Self::Pytest { package: None } => "pytest::unowned".to_owned(),
            Self::Smoke { runner, .. } => format!("smoke:{}", runner.name()),
            Self::Stress {
                tier,
                runner,
                member,
                ..
            } => format!(
                "stress:{}:{}:{}",
                tier.as_str(),
                runner.name(),
                strip_runner_prefix(member)
            ),
            Self::T3Nextest {
                krate,
                binary: None,
            } => format!("t3-nextest:{krate}"),
            Self::T3Nextest {
                krate,
                binary: Some(bin),
            } => format!("t3-nextest:{krate}::{bin}"),
            Self::T3Docker { krate } => format!("t3-docker:{krate}"),
            Self::T3Vitest { package: Some(pkg) } => {
                format!("t3-vitest:{}", strip_runner_prefix(pkg))
            }
            Self::T3Vitest { package: None } => "t3-vitest::unowned".to_owned(),
            Self::T3Playwright { package: Some(pkg) } => {
                format!("t3-playwright:{}", strip_runner_prefix(pkg))
            }
            Self::T3Playwright { package: None } => "t3-playwright::unowned".to_owned(),
            Self::T3Pytest { package: Some(pkg) } => {
                format!("t3-pytest:{}", strip_runner_prefix(pkg))
            }
            Self::T3Pytest { package: None } => "t3-pytest::unowned".to_owned(),
            Self::T3Journeys { runner, .. } => format!("t3-journeys:{}", runner.name()),
            Self::T3Conformance { runner, .. } => format!("t3-conformance:{}", runner.name()),
            Self::T3Visual => "t3-visual".to_owned(),
            Self::T3LintDocs => "t3-lint-docs".to_owned(),
        };
        SubblockId::parse(&raw)
    }

    /// Canonical runner label for the common envelope.
    pub(crate) const fn runner_name(&self) -> &'static str {
        match self {
            Self::Nextest { .. } | Self::T3Nextest { .. } | Self::T3Docker { .. } => "nextest",
            Self::Rustdoc { .. } => "rustdoc",
            Self::Vitest { .. } | Self::T3Vitest { .. } => "vitest",
            Self::Playwright { .. } | Self::T3Playwright { .. } | Self::T3Visual => "playwright",
            Self::Pytest { .. } | Self::T3Pytest { .. } => "pytest",
            Self::Smoke { runner, .. }
            | Self::Stress { runner, .. }
            | Self::T3Journeys { runner, .. }
            | Self::T3Conformance { runner, .. } => match runner {
                Runner::Nextest => "nextest",
                Runner::Vitest => "vitest",
                Runner::Playwright => "playwright",
                Runner::Pytest => "pytest",
            },
            Self::T3LintDocs => "lint-docs",
        }
    }

    const fn stress_tier(&self) -> Option<StressTier> {
        match self {
            Self::Stress { tier, .. } => Some(*tier),
            _ => None,
        }
    }

    const fn uses_nextest_skipped(&self) -> bool {
        matches!(
            self,
            Self::Nextest { .. }
                | Self::T3Nextest { .. }
                | Self::T3Docker { .. }
                | Self::Smoke {
                    runner: Runner::Nextest,
                    ..
                }
                | Self::Stress {
                    runner: Runner::Nextest,
                    ..
                }
                | Self::T3Journeys {
                    runner: Runner::Nextest,
                    ..
                }
                | Self::T3Conformance {
                    runner: Runner::Nextest,
                    ..
                }
        )
    }

    fn owns_xtask(&self) -> bool {
        match self {
            // Binary-scoped `xtask` sub-blocks hash `XTASK_RUNNER_INPUTS` in the
            // common envelope and hash `xtask`'s own non-test files + only that
            // binary's test files in `hash_rust_subblock`, so editing
            // `xtask/tests/it_gate/` never invalidates `xtask::it_release`.
            Self::Nextest {
                krate,
                binary: None,
            }
            | Self::Rustdoc { krate }
            | Self::T3Nextest {
                krate,
                binary: None,
            }
            | Self::T3Docker { krate } => krate == "xtask",
            Self::Stress { member, .. } => strip_runner_prefix(member) == "xtask",
            Self::Smoke { owning_members, .. }
            | Self::T3Journeys { owning_members, .. }
            | Self::T3Conformance { owning_members, .. } => owning_members.contains("xtask"),
            _ => false,
        }
    }
}

/// Library / proc-macro Cargo target kinds mapped to [`crate::junit::NEXTEST_LIB_BINARY`].
const LIB_TARGET_KINDS: [&str; 5] = ["lib", "rlib", "dylib", "cdylib", "proc-macro"];

/// Returns the sorted canonical per-binary suffixes of every runnable nextest
/// test binary of `krate` (targets without `required-features`):
/// - [`crate::junit::NEXTEST_LIB_BINARY`] (`"lib/crate"`) for a library/proc-macro target
/// - `"bin/<name>"` for an executable target
/// - `"<name>"` for an integration `test` target
pub(crate) fn crate_nextest_binaries(workspace: &WorkspaceMembers, krate: &str) -> Vec<String> {
    let Some(pkg) = workspace
        .cargo_packages()
        .iter()
        .find(|pkg| pkg.name == krate)
    else {
        return Vec::new();
    };
    let mut binaries = BTreeSet::new();
    for target in &pkg.targets {
        if !target.required_features.is_empty() {
            continue;
        }
        if target
            .kind
            .iter()
            .any(|kind| LIB_TARGET_KINDS.contains(&kind.as_str()))
        {
            binaries.insert(crate::junit::NEXTEST_LIB_BINARY.to_owned());
        } else if target.kind.iter().any(|kind| kind == "bin") {
            binaries.insert(format!("bin/{}", target.name));
        } else if !target.kind.is_empty() && target.kind.iter().all(|kind| kind == "test") {
            binaries.insert(target.name.clone());
        }
    }
    binaries.into_iter().collect()
}

/// Returns `Some(binaries)` when `krate` has `>= 2` integration `test` targets
/// without `required-features` (e.g. `xtask` with `it_gate`, `it_release`,
/// `it_docs_features`, `it_heavy_fixtures` plus `bin/xtask`, or
/// `goodfetch-bench`), or `None` when `krate` stays at crate-level granularity
/// (`binary: None`).
pub(crate) fn crate_split_binaries(
    workspace: &WorkspaceMembers,
    krate: &str,
) -> Option<Vec<String>> {
    let pkg = workspace
        .cargo_packages()
        .iter()
        .find(|pkg| pkg.name == krate)?;
    let integration_tests = pkg
        .targets
        .iter()
        .filter(|target| {
            target.required_features.is_empty()
                && !target.kind.is_empty()
                && target.kind.iter().all(|kind| kind == "test")
        })
        .count();
    if integration_tests < 2 {
        return None;
    }
    let binaries = crate_nextest_binaries(workspace, krate);
    (!binaries.is_empty()).then_some(binaries)
}

/// Complete specification of a single logical sub-block whose content key is
/// being computed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SubblockSpec {
    /// Gate step name (`"quick"`, `"t2-suite"`, `"pre-merge"`, `"smoke-journeys"`,
    /// `"stress"`, `"t3-run"`, ...).
    pub(crate) step: String,
    pub(crate) kind: SubblockKind,
    pub(crate) suite: SubblockSuite,
    pub(crate) layer: Layer,
    pub(crate) nextest_profile: Option<String>,
    pub(crate) cargo_profile: Option<String>,
    /// Vitest cost-tag filter active in `t2-suite`.
    pub(crate) vitest_t2_tags_filter: Option<String>,
    /// Whether Pytest `test_*_attached.py` Chromium tests are included in `t2-suite`.
    pub(crate) pytest_t2_attached: bool,
    /// Whether `conformance/mcp` TS/Python tests are included in `t2-suite`.
    pub(crate) mcp_conformance_t2: bool,
    /// `GOODFETCH_DOCS_SAMPLES_EXPECTED_PRODUCTS` for `rustdoc:<crate>`.
    pub(crate) docs_samples_expected_products: Option<String>,
    /// `GOODFETCH_DOCS_AXE_SEPARATE` for Playwright `website` sub-blocks.
    pub(crate) docs_axe_separate: Option<String>,
    /// `GOODFETCH_DOCS_LINKS_SEPARATE` for Playwright `website` sub-blocks.
    pub(crate) docs_links_separate: Option<String>,
    /// Latched `GOODFETCH_DOCS_SITE_PREBUILT` (`true` = `"1"`, `false` = `"0"`)
    /// for Playwright `website` sub-blocks.
    pub(crate) docs_site_prebuilt: Option<bool>,
}

impl SubblockSpec {
    /// Sets `docs_site_prebuilt` when this spec targets Playwright `website`
    /// (`Playwright` or `T3Playwright`), leaving all other sub-blocks untouched.
    pub(crate) fn with_docs_site_prebuilt(mut self, docs_site_prebuilt: Option<bool>) -> Self {
        if matches!(
            &self.kind,
            SubblockKind::Playwright { package: Some(pkg) }
                | SubblockKind::T3Playwright { package: Some(pkg) }
                if strip_runner_prefix(pkg) == "website"
        ) {
            self.docs_site_prebuilt = docs_site_prebuilt;
        }
        self
    }
}

/// Sorted snapshot of every tracked `(repo_path, git_blob_oid)` in `HEAD^{tree}`,
/// loaded once with a single `git ls-tree -r -z` invocation.
#[derive(Clone, Debug, Default)]
pub(crate) struct GitTreeIndex {
    entries: Vec<(String, String)>,
}

impl GitTreeIndex {
    /// Reads all tracked blob `(path, oid)` entries from `tree`.
    pub(crate) fn from_git(root: &Path, tree: &str) -> Result<Self> {
        let raw = git::bytes(root, &["ls-tree", "-r", "-z", tree])
            .with_context(|| format!("listing tracked blobs in git tree {tree}"))?;
        let text = String::from_utf8(raw).context("git ls-tree output is not UTF-8")?;
        let mut entries = Vec::new();
        for record in text.split('\0').filter(|entry| !entry.is_empty()) {
            let Some((meta, path)) = record.split_once('\t') else {
                bail!("malformed git ls-tree record: {record:?}");
            };
            let mut parts = meta.split_whitespace();
            let _mode = parts.next();
            let _kind = parts.next();
            let Some(oid) = parts.next() else {
                bail!("malformed git ls-tree metadata: {meta:?}");
            };
            entries.push((path.to_owned(), oid.to_owned()));
        }
        entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        Ok(Self { entries })
    }

    /// Returns the git blob OID of `path`, if tracked.
    pub(crate) fn blob(&self, path: &str) -> Option<&str> {
        self.entries
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(path))
            .ok()
            .map(|idx| self.entries[idx].1.as_str())
    }

    /// Iterates every tracked `(path, oid)` equal to or nested inside `prefix`.
    pub(crate) fn under<'a>(&'a self, prefix: &'a str) -> Vec<(&'a str, &'a str)> {
        let trimmed = prefix.trim_end_matches('/');
        if trimmed.is_empty() {
            return Vec::new();
        }
        let start = self
            .entries
            .partition_point(|(path, _)| path.as_str() < trimmed);
        let mut out = Vec::new();
        for (path, oid) in &self.entries[start..] {
            if path == trimmed {
                out.push((path.as_str(), oid.as_str()));
            } else if let Some(rest) = path.strip_prefix(trimmed) {
                if rest.starts_with('/') {
                    out.push((path.as_str(), oid.as_str()));
                } else if rest.as_bytes().first().is_some_and(|&byte| byte > b'/') {
                    break;
                }
            } else {
                break;
            }
        }
        out
    }

    /// Iterates every tracked `(path, oid)` in deterministic sorted order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|(path, oid)| (path.as_str(), oid.as_str()))
    }
}

/// Directory under `<records>` holding persisted per-`HEAD^{tree}` key indexes.
pub(crate) const TREE_KEY_INDEX_DIR: &str = "t3-key-index";

/// Schema version for `<records>/t3-key-index/<tree>.json`.
pub(crate) const TREE_KEY_INDEX_SCHEMA_VERSION: u32 = 1;

/// Maximum number of `<tree>.json` files retained under `<records>/t3-key-index/`.
pub(crate) const TREE_KEY_INDEX_MAX_ENTRIES: usize = 8;

/// Immutable per-`HEAD^{tree}` index persisted at
/// `<records>/t3-key-index/<tree>.json` so warm `phase-plan` / `phase-record`
/// invocations skip scanning all tracked source files and git blobs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedTreeKeyIndex {
    schema_version: u32,
    tree: String,
    tests_read_elsewhere: BTreeSet<String>,
    /// Sorted unowned repo paths matching `UnownedLiteralIndex::entries`.
    unowned_paths: Vec<String>,
    /// Sparse map of `"<blob_oid>:<syntax_tag>"` -> sorted indices into
    /// `unowned_paths` (only blobs with >= 1 match are stored).
    blob_literal_matches: BTreeMap<String, Vec<usize>>,
}

/// Syntax family for comment stripping and string-literal delimiters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum LiteralSyntax {
    Rust,
    Python,
    JsTs,
}

impl LiteralSyntax {
    fn from_ext(ext: &str) -> Self {
        match ext {
            "rs" => Self::Rust,
            "py" => Self::Python,
            _ => Self::JsTs,
        }
    }

    const fn tag(self) -> char {
        match self {
            Self::Rust => 'r',
            Self::Python => 'p',
            Self::JsTs => 'j',
        }
    }

    const fn ext_sample(self) -> &'static str {
        match self {
            Self::Rust => "rs",
            Self::Python => "py",
            Self::JsTs => "ts",
        }
    }
}

fn blob_match_key(oid: &str, syntax: LiteralSyntax) -> String {
    let mut key = String::with_capacity(oid.len() + 2);
    key.push_str(oid);
    key.push(':');
    key.push(syntax.tag());
    key
}

/// Precomputed lookup tables shared across all sub-blocks of a gate invocation
/// so `RustInputs::reached`, unowned path/directory-prefix indexing, and
/// per-blob unowned literal matching happen once instead of $O(N^2)$ per crate.
pub(crate) struct PrecomputedKeyData {
    missing_dep_info: BTreeMap<String, EvidenceRead>,
    unowned_index: UnownedLiteralIndex,
    /// Memoized per-`(blob_oid, syntax)` matches into `unowned_index.entries`.
    blob_literal_matches: BTreeMap<String, Vec<usize>>,
}

impl PrecomputedKeyData {
    /// Builds all precomputed indexes for `(root, workspace, tree_index, rust_inputs)`
    /// in a single pass + a single `git cat-file --batch` invocation, memoizing
    /// unowned literal matches once per unique `(blob_oid, syntax)`.
    pub(crate) fn build(
        root: &Path,
        workspace: &WorkspaceMembers,
        tree_index: &GitTreeIndex,
        rust_inputs: Option<&RustInputs>,
    ) -> Result<Self> {
        let missing_dep_info = rust_inputs
            .map(|inputs| inputs.reached(workspace, &BTreeSet::new()))
            .unwrap_or_default();
        let unowned_index = UnownedLiteralIndex::build(workspace, tree_index);
        let blob_literal_matches = compute_blob_literal_matches(root, tree_index, &unowned_index)?;
        Ok(Self {
            missing_dep_info,
            unowned_index,
            blob_literal_matches,
        })
    }

    /// Loads `(tests_read_elsewhere, PrecomputedKeyData)` from
    /// `<records>/t3-key-index/<tree>.json` on a valid warm hit, or computes
    /// and atomically persists it (pruning to the latest 8 trees) on a miss,
    /// schema/tree mismatch, or corrupt file (fail-open to recompute).
    pub(crate) fn load_or_build_for_tree(
        records: &Path,
        root: &Path,
        tree: &str,
        workspace: &WorkspaceMembers,
        tree_index: &GitTreeIndex,
        rust_inputs: Option<&RustInputs>,
    ) -> Result<(BTreeSet<String>, Self)> {
        let missing_dep_info = rust_inputs
            .map(|inputs| inputs.reached(workspace, &BTreeSet::new()))
            .unwrap_or_default();
        let unowned_index = UnownedLiteralIndex::build(workspace, tree_index);

        if let Some((tests_read_elsewhere, blob_literal_matches)) =
            try_load_tree_key_index(records, tree, &unowned_index)
        {
            return Ok((
                tests_read_elsewhere,
                Self {
                    missing_dep_info,
                    unowned_index,
                    blob_literal_matches,
                },
            ));
        }

        let tests_read_elsewhere =
            SubblockKeyContext::discover_tests_read_elsewhere(root, workspace, tree_index)?;
        let blob_literal_matches = compute_blob_literal_matches(root, tree_index, &unowned_index)?;

        let persisted = PersistedTreeKeyIndex {
            schema_version: TREE_KEY_INDEX_SCHEMA_VERSION,
            tree: tree.to_owned(),
            tests_read_elsewhere: tests_read_elsewhere.clone(),
            unowned_paths: unowned_index.paths_snapshot(),
            blob_literal_matches: blob_literal_matches.clone(),
        };
        let _ = save_and_prune_tree_key_index(records, &persisted);

        Ok((
            tests_read_elsewhere,
            Self {
                missing_dep_info,
                unowned_index,
                blob_literal_matches,
            },
        ))
    }

    fn missing_dep_info_reason(&self, krate: &str) -> Option<&str> {
        self.missing_dep_info
            .get(krate)
            .filter(|read| read.missing_dep_info)
            .map(|read| read.why.as_str())
    }

    fn has_unowned_entries(&self) -> bool {
        !self.unowned_index.is_empty()
    }

    fn hash_matched_literals(&self, hasher: &mut Sha256, source_files: &[(&str, &str, &str)]) {
        let mut matched_indices = BTreeSet::new();
        for &(_, oid, ext) in source_files {
            matched_indices.extend(self.literal_matches(oid, ext).iter().copied());
        }
        self.unowned_index
            .hash_matched_entries(hasher, &matched_indices);
    }

    fn literal_matches(&self, oid: &str, ext: &str) -> &[usize] {
        let key = blob_match_key(oid, LiteralSyntax::from_ext(ext));
        self.blob_literal_matches
            .get(&key)
            .map_or(&[], Vec::as_slice)
    }
}

fn tree_key_index_dir(records: &Path) -> PathBuf {
    records.join(TREE_KEY_INDEX_DIR)
}

fn tree_key_index_path(records: &Path, tree: &str) -> PathBuf {
    tree_key_index_dir(records).join(format!("{tree}.json"))
}

fn is_valid_tree_oid(tree: &str) -> bool {
    tree.len() == 40
        && tree
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

type LoadedTreeKeyIndex = (BTreeSet<String>, BTreeMap<String, Vec<usize>>);

fn try_load_tree_key_index(
    records: &Path,
    tree: &str,
    unowned_index: &UnownedLiteralIndex,
) -> Option<LoadedTreeKeyIndex> {
    if !is_valid_tree_oid(tree) {
        return None;
    }
    let path = tree_key_index_path(records, tree);
    let raw = std::fs::read_to_string(&path).ok()?;
    let parsed: PersistedTreeKeyIndex = serde_json::from_str(&raw).ok()?;
    if parsed.schema_version != TREE_KEY_INDEX_SCHEMA_VERSION || parsed.tree != tree {
        return None;
    }
    if !unowned_index.validates_persisted(&parsed.unowned_paths, &parsed.blob_literal_matches) {
        return None;
    }
    Some((parsed.tests_read_elsewhere, parsed.blob_literal_matches))
}

fn save_and_prune_tree_key_index(records: &Path, index: &PersistedTreeKeyIndex) -> Result<()> {
    if !is_valid_tree_oid(&index.tree) {
        return Ok(());
    }
    let dir = tree_key_index_dir(records);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating tree key index directory {}", dir.display()))?;
    let dest = tree_key_index_path(records, &index.tree);
    let tmp = dir.join(format!(".tmp-{}-{}.json", index.tree, std::process::id()));
    let encoded = serde_json::to_vec(index).context("serializing persisted t3-key-index JSON")?;
    std::fs::write(&tmp, encoded)
        .with_context(|| format!("writing temporary tree key index {}", tmp.display()))?;
    std::fs::rename(&tmp, &dest).with_context(|| {
        format!(
            "atomically installing tree key index {} -> {}",
            tmp.display(),
            dest.display()
        )
    })?;
    prune_tree_key_index_dir(&dir, &dest, TREE_KEY_INDEX_MAX_ENTRIES)?;
    Ok(())
}

fn prune_tree_key_index_dir(dir: &Path, keep_path: &Path, max_entries: usize) -> Result<()> {
    let mut entries: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with(".tmp-")
            || !Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        entries.push((mtime, path));
    }
    if entries.len() <= max_entries {
        return Ok(());
    }
    // Sort newest first; break ties deterministically by path so `keep_path` is
    // always retained.
    entries.sort_by(|left, right| {
        let left_keep = left.1 == keep_path;
        let right_keep = right.1 == keep_path;
        right_keep
            .cmp(&left_keep)
            .then_with(|| right.0.cmp(&left.0))
            .then_with(|| right.1.cmp(&left.1))
    });
    for (_, stale) in entries.into_iter().skip(max_entries) {
        let _ = std::fs::remove_file(stale);
    }
    Ok(())
}

fn compute_blob_literal_matches(
    root: &Path,
    tree_index: &GitTreeIndex,
    unowned_index: &UnownedLiteralIndex,
) -> Result<BTreeMap<String, Vec<usize>>> {
    if unowned_index.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut source_oids: BTreeSet<&str> = BTreeSet::new();
    let mut unique_blob_syntaxes: BTreeSet<(&str, LiteralSyntax)> = BTreeSet::new();
    for (path, oid) in tree_index.iter() {
        let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !LITERAL_SOURCE_EXTENSIONS.contains(&ext) {
            continue;
        }
        source_oids.insert(oid);
        unique_blob_syntaxes.insert((oid, LiteralSyntax::from_ext(ext)));
    }
    if source_oids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let source_blobs = git_cat_file_batch(root, &source_oids)?;
    let mut matches: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut matched_set = BTreeSet::new();
    let mut literals = Vec::new();
    for (oid, syntax) in unique_blob_syntaxes {
        let Some(text) = source_blobs.get(oid) else {
            continue;
        };
        matched_set.clear();
        scan_blob_literals(
            text,
            syntax.ext_sample(),
            unowned_index,
            &mut literals,
            &mut matched_set,
        );
        if !matched_set.is_empty() {
            matches.insert(
                blob_match_key(oid, syntax),
                matched_set.iter().copied().collect(),
            );
        }
    }
    Ok(matches)
}

/// Inverted index over tracked unowned files (excluding `rnd/`) supporting
/// exact-path, directory-prefix, and file-name literal lookup in $O(\log U)$.
#[derive(Clone, Debug)]
struct UnownedLiteralIndex {
    entries: Vec<(String, String)>,
    by_exact_path: BTreeMap<String, usize>,
    by_dir_prefix: BTreeMap<String, Vec<usize>>,
    by_file_name: BTreeMap<String, Vec<usize>>,
}

impl UnownedLiteralIndex {
    fn build(workspace: &WorkspaceMembers, tree_index: &GitTreeIndex) -> Self {
        let mut entries = Vec::new();
        let mut by_exact_path = BTreeMap::new();
        let mut by_dir_prefix: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut by_file_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();

        for (path, oid) in tree_index.iter() {
            if workspace.owner(path).is_some() || RepoPath::new(path).is_in("rnd") {
                continue;
            }
            let idx = entries.len();
            entries.push((path.to_owned(), oid.to_owned()));
            by_exact_path.insert(path.to_owned(), idx);

            let parts: Vec<&str> = path.split('/').collect();
            if let Some(name) = parts.last() {
                by_file_name
                    .entry((*name).to_owned())
                    .or_default()
                    .push(idx);
            }
            for end in 1..parts.len() {
                let folder = parts[..end].join("/");
                by_dir_prefix.entry(folder).or_default().push(idx);
            }
        }

        Self {
            entries,
            by_exact_path,
            by_dir_prefix,
            by_file_name,
        }
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn match_literal(&self, literal: &str, matched: &mut BTreeSet<usize>) {
        let trimmed = literal.trim_end_matches('/');
        if trimmed.is_empty() {
            return;
        }
        let mut exact_or_dir = false;
        if let Some(&idx) = self.by_exact_path.get(trimmed) {
            matched.insert(idx);
            exact_or_dir = true;
        }
        if let Some(indices) = self.by_dir_prefix.get(trimmed) {
            matched.extend(indices.iter().copied());
            exact_or_dir = true;
        }
        if !exact_or_dir && !literal.ends_with('/') {
            let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
            if let Some(indices) = self.by_file_name.get(name) {
                matched.extend(indices.iter().copied());
            }
        }
    }

    fn paths_snapshot(&self) -> Vec<String> {
        self.entries.iter().map(|(path, _)| path.clone()).collect()
    }

    fn validates_persisted(
        &self,
        unowned_paths: &[String],
        blob_literal_matches: &BTreeMap<String, Vec<usize>>,
    ) -> bool {
        if unowned_paths.len() != self.entries.len() {
            return false;
        }
        for (cached_path, (expected_path, _)) in unowned_paths.iter().zip(self.entries.iter()) {
            if cached_path != expected_path {
                return false;
            }
        }
        let max_idx = self.entries.len();
        for indices in blob_literal_matches.values() {
            if indices.iter().any(|&idx| idx >= max_idx) {
                return false;
            }
        }
        true
    }

    fn hash_matched_entries(&self, hasher: &mut Sha256, matched_indices: &BTreeSet<usize>) {
        for &idx in matched_indices {
            let (path, oid) = &self.entries[idx];
            hash_kv(hasher, "literal_read", path, oid);
        }
    }
}

/// Shared immutable context for computing deterministic content keys across all
/// sub-blocks of a gate invocation without re-running `git ls-tree` or
/// `tests_read_elsewhere` per sub-block.
#[derive(Clone, Copy)]
pub(crate) struct SubblockKeyContext<'a> {
    pub(crate) root: &'a Path,
    /// Full 40-hex commit OID of verified clean `HEAD`.
    #[cfg_attr(
        test,
        expect(
            dead_code,
            reason = "carried for clean-HEAD verification and Phase B callers (#4371)"
        )
    )]
    pub(crate) head: &'a str,
    /// Full 40-hex git tree OID (`HEAD^{tree}`) used as the fail-closed
    /// fallback whenever required Cargo dep-info is missing.
    pub(crate) tree: &'a str,
    pub(crate) tree_index: &'a GitTreeIndex,
    /// Full 64-hex `xtask::gate::host::host_fingerprint`.
    pub(crate) host_fingerprint: &'a str,
    pub(crate) workspace: &'a WorkspaceMembers,
    /// Cargo dep-info and `rerun-if-changed` inputs (`None` fails closed to
    /// `HEAD^{tree}` for Rust sub-blocks).
    pub(crate) rust_inputs: Option<&'a RustInputs>,
    /// Crates whose `tests/` folder is referenced outside `tests/`
    /// (`affected::tests_read_elsewhere`, preserving `#2238` everywhere else).
    pub(crate) tests_read_elsewhere: &'a BTreeSet<String>,
    /// Optional `GOODFETCH_ORDER_SEED` (hashed only on tiers requiring seeded
    /// order; omitted on `T2` outside `Layer::Release` per `P12`/`N7`).
    pub(crate) order_seed: Option<&'a str>,
    /// Precomputed digest of `target/skipped.txt` (when omitted, read from disk
    /// under `root/target/skipped.txt`).
    pub(crate) skipped_txt_digest: Option<&'a str>,
    /// Precomputed digest of `target/docs-samples/manifest.json` (when omitted,
    /// read from disk under `root/target/docs-samples/manifest.json`).
    pub(crate) docs_samples_manifest_digest: Option<&'a str>,
    /// Precomputed digest of `target/docs-site/build` (when omitted, computed
    /// from disk under `root/target/docs-site/build`).
    pub(crate) docs_site_build_digest: Option<&'a str>,
    /// Optional precomputed per-invocation lookup tables (`PrecomputedKeyData::build`)
    /// eliminating repeated `RustInputs::reached`, unowned-index builds, and
    /// `git cat-file --batch` calls across sub-blocks.
    pub(crate) precomputed: Option<&'a PrecomputedKeyData>,
}

impl SubblockKeyContext<'_> {
    /// Builds [`PrecomputedKeyData`] for this context's `(root, workspace,
    /// tree_index, rust_inputs)`.
    pub(crate) fn precompute(&self) -> Result<PrecomputedKeyData> {
        PrecomputedKeyData::build(self.root, self.workspace, self.tree_index, self.rust_inputs)
    }

    /// Discovers every workspace crate whose `tests/` files are referenced
    /// outside its own `tests/` folder via [`affected::tests_read_elsewhere`].
    pub(crate) fn discover_tests_read_elsewhere(
        root: &Path,
        workspace: &WorkspaceMembers,
        tree_index: &GitTreeIndex,
    ) -> Result<BTreeSet<String>> {
        let mut tests_paths = Vec::new();
        for (path, _) in tree_index.iter() {
            let repo_path = RepoPath::new(path);
            if workspace.tests_owner(&repo_path).is_some() {
                tests_paths.push(repo_path);
            }
        }
        let reached = affected::tests_read_elsewhere(root, workspace, &tests_paths)?;
        Ok(reached.into_keys().collect())
    }
}

/// Output of [`compute_subblock_key_detailed`], exposing whether missing Cargo
/// dep-info forced a fail-closed `HEAD^{tree}` pin (disallowing cross-commit
/// reuse while still permitting same-commit resume).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComputedSubblockKey {
    pub(crate) subblock_id: SubblockId,
    pub(crate) content_key: ContentKey,
    pub(crate) pinned_to_tree: bool,
    pub(crate) pin_reason: Option<String>,
}

/// Computes the pure deterministic SHA-256 [`ContentKey`] for `spec` under `ctx`.
///
/// Fails closed to pinning `HEAD^{tree}` whenever a Rust sub-block (or any
/// transitive dependency crate it relies on) lacks required Cargo dep-info, so
/// missing dep-info can never cause a cross-commit false cache hit.
pub(crate) fn compute_subblock_key(
    ctx: &SubblockKeyContext<'_>,
    spec: &SubblockSpec,
) -> Result<ContentKey> {
    Ok(compute_subblock_key_detailed(ctx, spec)?.content_key)
}

/// Computes the deterministic [`ContentKey`] together with fail-closed
/// dep-info pin metadata for observability and caching policy decisions.
pub(crate) fn compute_subblock_key_detailed(
    ctx: &SubblockKeyContext<'_>,
    spec: &SubblockSpec,
) -> Result<ComputedSubblockKey> {
    ensure!(
        !ctx.host_fingerprint.trim().is_empty(),
        "subblock content key requires a non-empty host_fingerprint"
    );
    ensure!(
        !ctx.tree.trim().is_empty(),
        "subblock content key requires a non-empty git tree OID"
    );

    let subblock_id = spec.kind.subblock_id()?;
    let mut hasher = Sha256::new();
    hasher.update(CONTENT_KEY_DOMAIN);

    hash_common_envelope(ctx, &mut hasher, spec, &subblock_id)?;

    let mut pin_reason: Option<String> = None;
    hash_kind_inputs(ctx, &mut hasher, spec, &mut pin_reason)?;

    let pinned_to_tree = pin_reason.is_some();
    if let Some(reason) = &pin_reason {
        hash_field(&mut hasher, "fail_closed_tree", ctx.tree);
        hash_field(&mut hasher, "fail_closed_reason", reason);
    }

    let content_key = ContentKey(format!("{:x}", hasher.finalize()));
    Ok(ComputedSubblockKey {
        subblock_id,
        content_key,
        pinned_to_tree,
        pin_reason,
    })
}

fn hash_common_envelope(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    spec: &SubblockSpec,
    subblock_id: &SubblockId,
) -> Result<()> {
    hash_field(hasher, "step", &spec.step);
    hash_field(hasher, "subblock_id", subblock_id.as_str());
    hash_field(hasher, "runner", spec.kind.runner_name());
    hash_field(hasher, "suite", spec.suite.as_str());
    hash_field(hasher, "layer", spec.layer.name());
    hash_opt_field(hasher, "nextest_profile", spec.nextest_profile.as_deref());
    hash_opt_field(hasher, "cargo_profile", spec.cargo_profile.as_deref());
    if Step::is_t2_suite_name(&spec.step) || spec.suite == SubblockSuite::T2 {
        hash_opt_field(
            hasher,
            "vitest_t2_tags_filter",
            spec.vitest_t2_tags_filter.as_deref(),
        );
        hash_field(
            hasher,
            "pytest_t2_attached",
            if spec.pytest_t2_attached { "1" } else { "0" },
        );
        hash_field(
            hasher,
            "mcp_conformance_t2",
            if spec.mcp_conformance_t2 { "1" } else { "0" },
        );
    }
    if let Some(tier) = spec.kind.stress_tier() {
        hash_field(hasher, "stress_tier", tier.as_str());
    }
    hash_field(hasher, "host_fingerprint", ctx.host_fingerprint);

    for path in SHARED_HARNESS_INPUTS {
        hash_tree_path(hasher, "shared", ctx.tree_index, path);
    }
    if includes_known_failures(spec) {
        hash_tree_path(
            hasher,
            "known_failures",
            ctx.tree_index,
            "ci/known-failures.toml",
        );
    }
    if spec.kind.owns_xtask() {
        hash_tree_path(hasher, "xtask_all", ctx.tree_index, "xtask");
    } else {
        for path in XTASK_RUNNER_INPUTS {
            hash_tree_path(hasher, "xtask_runner", ctx.tree_index, path);
        }
    }
    if spec.kind.uses_nextest_skipped() {
        let skipped = resolve_file_digest(ctx.root, "target/skipped.txt", ctx.skipped_txt_digest)?;
        hash_field(hasher, "skipped_txt", &skipped);
    }
    Ok(())
}

fn hash_kind_inputs(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    spec: &SubblockSpec,
    pin_reason: &mut Option<String>,
) -> Result<()> {
    match &spec.kind {
        SubblockKind::Nextest { krate, binary } | SubblockKind::T3Nextest { krate, binary } => {
            let target = RustSubblockTarget::new(krate, binary.as_deref(), false);
            hash_rust_subblock(ctx, hasher, target, spec, pin_reason)?;
        }
        SubblockKind::T3Docker { krate } => {
            let target = RustSubblockTarget::new(krate, None, false);
            hash_rust_subblock(ctx, hasher, target, spec, pin_reason)?;
        }
        SubblockKind::Rustdoc { krate } => {
            let target = RustSubblockTarget::new(krate, None, true);
            hash_rust_subblock(ctx, hasher, target, spec, pin_reason)?;
        }
        SubblockKind::Vitest { package } | SubblockKind::T3Vitest { package } => {
            hash_vitest_subblock(ctx, hasher, package.as_deref(), spec)?;
        }
        SubblockKind::Playwright { package } | SubblockKind::T3Playwright { package } => {
            hash_playwright_subblock(ctx, hasher, package.as_deref(), spec)?;
        }
        SubblockKind::Pytest { package } | SubblockKind::T3Pytest { package } => {
            hash_pytest_subblock(ctx, hasher, package.as_deref(), spec)?;
        }
        SubblockKind::Smoke {
            runner,
            selection_lines,
            owning_members,
        } => {
            hash_smoke_subblock(
                ctx,
                hasher,
                *runner,
                selection_lines,
                owning_members,
                spec,
                pin_reason,
            )?;
        }
        SubblockKind::Stress {
            runner,
            member,
            selected_tests,
            ..
        } => {
            hash_stress_subblock(
                ctx,
                hasher,
                *runner,
                member,
                selected_tests,
                spec,
                pin_reason,
            )?;
        }
        SubblockKind::T3Journeys {
            runner,
            owning_members,
        } => {
            hash_journeys_like_subblock(
                ctx,
                hasher,
                *runner,
                owning_members,
                &[],
                spec,
                pin_reason,
            )?;
        }
        SubblockKind::T3Conformance {
            runner,
            owning_members,
        } => {
            hash_tree_path(hasher, "conformance", ctx.tree_index, "conformance");
            hash_journeys_like_subblock(
                ctx,
                hasher,
                *runner,
                owning_members,
                &[],
                spec,
                pin_reason,
            )?;
        }
        SubblockKind::T3Visual => {
            hash_t3_visual_subblock(ctx, hasher, spec)?;
        }
        SubblockKind::T3LintDocs => {
            hash_t3_lint_docs_subblock(ctx, hasher);
        }
    }
    Ok(())
}

fn hash_t3_visual_subblock(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    spec: &SubblockSpec,
) -> Result<()> {
    hash_tree_path(hasher, "visual", ctx.tree_index, "ci/visual");
    for path in ctx.workspace.job_input_paths(Job::Visual) {
        hash_tree_path(hasher, "visual_job", ctx.tree_index, &path);
    }
    hash_playwright_common(ctx, hasher)?;
    hash_order_seed_if_needed(hasher, ctx.order_seed, spec, true);
    Ok(())
}

fn hash_t3_lint_docs_subblock(ctx: &SubblockKeyContext<'_>, hasher: &mut Sha256) {
    for path in [
        "docs",
        "website",
        "TESTING.md",
        "GLOSSARY.md",
        "STYLE.md",
        "xtask/modules.toml",
        ".config/nextest.toml",
    ] {
        hash_tree_path(hasher, "lint_docs", ctx.tree_index, path);
    }
}

/// Whether `ci/known-failures.toml` influences this sub-block (`t2-suite`,
/// `smoke-journeys`, `stress:t2`).
fn includes_known_failures(spec: &SubblockSpec) -> bool {
    Step::from_name(&spec.step).is_some_and(Step::is_t2_waivable)
        || matches!(spec.kind, SubblockKind::Smoke { .. })
        || matches!(
            spec.kind,
            SubblockKind::Stress {
                tier: StressTier::T2,
                ..
            }
        )
        || spec.suite == SubblockSuite::T2
}

/// Whether a TS/Python sub-block hashes `GOODFETCH_ORDER_SEED`:
/// - `Form::T2` (`SubblockSuite::T2`) outside `Layer::Release`: seedless (`P12`/`N7`)
/// - `Quick`, `PreMerge`, `T3`, `Release`, or `Layer::Release`: seeded
/// - `Stress` on shuffled runners (Vitest/Playwright/pytest): seeded
fn requires_order_seed(spec: &SubblockSpec, is_shuffled_runner: bool) -> bool {
    if !is_shuffled_runner {
        return false;
    }
    if matches!(spec.kind, SubblockKind::Stress { .. }) {
        return true;
    }
    if spec.layer == Layer::Release {
        return true;
    }
    !matches!(spec.suite, SubblockSuite::T2)
}

fn hash_order_seed_if_needed(
    hasher: &mut Sha256,
    order_seed: Option<&str>,
    spec: &SubblockSpec,
    is_shuffled_runner: bool,
) {
    if requires_order_seed(spec, is_shuffled_runner) {
        hash_opt_field(hasher, "order_seed", order_seed);
    }
}

#[derive(Clone, Copy)]
struct RustSubblockTarget<'a> {
    krate: &'a str,
    binary: Option<&'a str>,
    is_rustdoc: bool,
}

impl<'a> RustSubblockTarget<'a> {
    const fn new(krate: &'a str, binary: Option<&'a str>, is_rustdoc: bool) -> Self {
        Self {
            krate,
            binary,
            is_rustdoc,
        }
    }
}

enum OwnCrateSourceScope {
    /// Exclude `<crate_folder>/tests/` (for `lib` / `bin` unit-test binaries).
    NonTestsOnly,
    /// Include all non-`tests/` files, own integration test files/folder, and
    /// shared non-sibling files under `<crate_folder>/tests/`, excluding files
    /// and folders owned by sibling integration `test` targets.
    IntegrationExcluding {
        excluded_files: BTreeSet<String>,
        excluded_dirs: BTreeSet<String>,
    },
}

impl OwnCrateSourceScope {
    fn includes(&self, crate_folder: &str, path: &str) -> bool {
        let trimmed = crate_folder.trim_end_matches('/');
        match self {
            Self::NonTestsOnly => {
                let tests_prefix = format!("{trimmed}/tests/");
                let tests_exact = format!("{trimmed}/tests");
                !path.starts_with(&tests_prefix) && path != tests_exact
            }
            Self::IntegrationExcluding {
                excluded_files,
                excluded_dirs,
            } => {
                if excluded_files.contains(path) {
                    return false;
                }
                !excluded_dirs
                    .iter()
                    .any(|dir| path == dir || path.starts_with(&format!("{dir}/")))
            }
        }
    }
}

struct ResolvedRustBinary {
    /// Cargo dep-info stem (`target.name.replace('-', "_")`) of this binary.
    dep_info_name: String,
    /// All dep-info stems required for this binary (non-test targets it links
    /// against or executes, plus `dep_info_name`).
    required_dep_info_names: Vec<String>,
    /// File filter for `<crate_folder>` source hashing and literal scanning.
    source_scope: OwnCrateSourceScope,
}

fn relative_target_src(
    pkg: &crate::metadata::Package,
    crate_folder: &str,
    target: &crate::metadata::Target,
) -> Option<String> {
    let manifest_dir = pkg.manifest_path.parent()?;
    let rel = target.src_path.strip_prefix(manifest_dir).ok()?;
    let rel_str = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    if rel_str.is_empty() {
        return None;
    }
    let folder = crate_folder.trim_end_matches('/');
    if folder.is_empty() {
        Some(rel_str)
    } else {
        Some(format!("{folder}/{rel_str}"))
    }
}

fn resolve_rust_binary(
    workspace: &WorkspaceMembers,
    krate: &str,
    crate_folder: &str,
    binary: &str,
) -> Option<ResolvedRustBinary> {
    let pkg = workspace
        .cargo_packages()
        .iter()
        .find(|pkg| pkg.name == krate)?;

    let (target, is_integration_test, is_bin_target) = if binary == crate::junit::NEXTEST_LIB_BINARY
    {
        let t = pkg.targets.iter().find(|t| {
            t.required_features.is_empty()
                && t.kind
                    .iter()
                    .any(|kind| LIB_TARGET_KINDS.contains(&kind.as_str()))
        })?;
        (t, false, false)
    } else if let Some(bin_name) = binary.strip_prefix("bin/") {
        let t = pkg.targets.iter().find(|t| {
            t.required_features.is_empty()
                && t.kind.iter().any(|kind| kind == "bin")
                && t.name == bin_name
        })?;
        (t, false, true)
    } else {
        let t = pkg.targets.iter().find(|t| {
            t.required_features.is_empty()
                && !t.kind.is_empty()
                && t.kind.iter().all(|kind| kind == "test")
                && t.name == binary
        })?;
        (t, true, false)
    };

    let dep_info_name = target.name.replace('-', "_");
    let mut required = BTreeSet::new();
    required.insert(dep_info_name.clone());
    for candidate in &pkg.targets {
        if !candidate.required_features.is_empty() {
            continue;
        }
        let is_lib = candidate
            .kind
            .iter()
            .any(|kind| LIB_TARGET_KINDS.contains(&kind.as_str()));
        let is_bin = candidate.kind.iter().any(|kind| kind == "bin");
        if (is_bin_target && is_lib) || (is_integration_test && (is_lib || is_bin)) {
            required.insert(candidate.name.replace('-', "_"));
        }
    }

    let source_scope = if is_integration_test {
        integration_exclusion_scope(pkg, crate_folder, target)
    } else {
        OwnCrateSourceScope::NonTestsOnly
    };

    Some(ResolvedRustBinary {
        dep_info_name,
        required_dep_info_names: required.into_iter().collect(),
        source_scope,
    })
}

fn integration_exclusion_scope(
    pkg: &crate::metadata::Package,
    crate_folder: &str,
    target: &crate::metadata::Target,
) -> OwnCrateSourceScope {
    let own_rel = relative_target_src(pkg, crate_folder, target);
    let own_dir = own_rel
        .as_deref()
        .and_then(|rel| rel.strip_suffix("/main.rs"))
        .map(str::to_owned);
    let tests_root = format!("{}/tests", crate_folder.trim_end_matches('/'));
    let tests_prefix = format!("{tests_root}/");
    let mut excluded_files = BTreeSet::new();
    let mut excluded_dirs = BTreeSet::new();
    for other in &pkg.targets {
        if other.kind.is_empty()
            || !other.kind.iter().all(|kind| kind == "test")
            || other.name == target.name
        {
            continue;
        }
        let Some(other_rel) = relative_target_src(pkg, crate_folder, other) else {
            continue;
        };
        if let Some(parent_dir) = other_rel.strip_suffix("/main.rs") {
            let owns_self = own_dir.as_deref() == Some(parent_dir)
                || own_rel
                    .as_deref()
                    .is_some_and(|rel| rel.starts_with(&format!("{parent_dir}/")));
            if parent_dir != tests_root && !owns_self {
                excluded_dirs.insert(parent_dir.to_owned());
            }
        } else {
            if own_rel.as_deref() != Some(other_rel.as_str()) {
                excluded_files.insert(other_rel.clone());
            }
            if let Some(stem_dir) = other_rel.strip_suffix(".rs")
                && stem_dir.starts_with(&tests_prefix)
            {
                let owns_self = own_dir.as_deref() == Some(stem_dir)
                    || own_rel
                        .as_deref()
                        .is_some_and(|rel| rel.starts_with(&format!("{stem_dir}/")));
                if !owns_self {
                    excluded_dirs.insert(stem_dir.to_owned());
                }
            }
        }
    }
    OwnCrateSourceScope::IntegrationExcluding {
        excluded_files,
        excluded_dirs,
    }
}

fn hash_scoped_own_crate_folder(
    hasher: &mut Sha256,
    index: &GitTreeIndex,
    folder: &str,
    scope: &OwnCrateSourceScope,
) {
    let trimmed = folder.trim_end_matches('/');
    let blobs = index.under(trimmed);
    if blobs.is_empty() {
        hash_kv(hasher, "own_crate", trimmed, "absent");
        return;
    }
    for (path, oid) in blobs {
        if scope.includes(trimmed, path) {
            hash_kv(hasher, "own_crate", path, oid);
        }
    }
}

fn resolve_own_crate_binary(
    ctx: &SubblockKeyContext<'_>,
    krate: &str,
    binary: Option<&str>,
    crate_folder: Option<&str>,
    pin_reason: &mut Option<String>,
) -> Option<ResolvedRustBinary> {
    let bin = binary?;
    let Some(folder) = crate_folder else {
        set_pin(
            pin_reason,
            format!("unknown workspace crate `{krate}` for test binary `{bin}`"),
        );
        return None;
    };
    let resolved = resolve_rust_binary(ctx.workspace, krate, folder, bin);
    if resolved.is_none() {
        set_pin(
            pin_reason,
            format!("unknown test binary `{bin}` for workspace crate `{krate}`"),
        );
    }
    resolved
}

/// Hashes a Rust crate or per-binary sub-block (`nextest:<crate>[::<bin>]`,
/// `rustdoc:<crate>`, `t3-nextest:<crate>[::<bin>]`, `t3-docker:<crate>`).
fn hash_rust_subblock(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    target: RustSubblockTarget<'_>,
    spec: &SubblockSpec,
    pin_reason: &mut Option<String>,
) -> Result<()> {
    let krate = target.krate;
    let crate_folder = ctx.workspace.folder(krate);
    let resolved_binary = resolve_own_crate_binary(
        ctx,
        krate,
        target.binary,
        crate_folder.as_deref(),
        pin_reason,
    );

    if let Some(folder) = &crate_folder {
        if let Some(ref resolved) = resolved_binary {
            hash_scoped_own_crate_folder(hasher, ctx.tree_index, folder, &resolved.source_scope);
        } else {
            hash_tree_path(hasher, "own_crate", ctx.tree_index, folder);
        }
    } else {
        set_pin(
            pin_reason,
            format!("unknown workspace crate `{krate}` cannot resolve folder"),
        );
    }

    let mut dep_crates = ctx.workspace.transitive_dependency_crates(krate);
    let all_crates = ctx.workspace.crate_names();
    for hack in WORKSPACE_HACK_CRATES {
        if all_crates.contains(hack) {
            dep_crates.insert(hack.to_owned());
        }
    }

    let mut hashed_crate_folders = BTreeSet::new();
    let mut literal_folders: Vec<(String, LiteralFolderScope<'_>)> = Vec::new();
    if let Some(folder) = &crate_folder {
        hashed_crate_folders.insert(folder.clone());
        let own_scope = resolved_binary
            .as_ref()
            .map_or(LiteralFolderScope::All, |r| {
                LiteralFolderScope::Binary(&r.source_scope)
            });
        literal_folders.push((folder.clone(), own_scope));
    }

    for dep in dep_crates.iter().filter(|dep| dep.as_str() != krate) {
        if let Some(dep_folder) = ctx.workspace.folder(dep) {
            hashed_crate_folders.insert(dep_folder.clone());
            let include_tests = ctx.tests_read_elsewhere.contains(dep);
            let scope = if include_tests {
                LiteralFolderScope::All
            } else {
                LiteralFolderScope::ExcludeTests
            };
            literal_folders.push((dep_folder.clone(), scope));
            hash_crate_folder(
                hasher,
                "dep_crate",
                ctx.tree_index,
                &dep_folder,
                include_tests,
            );
        }
    }

    for folder in ctx.workspace.transitive_dependency_folders(krate) {
        if !hashed_crate_folders.contains(&folder) {
            hash_tree_path(hasher, "reads_pkg", ctx.tree_index, &folder);
            literal_folders.push((folder, LiteralFolderScope::All));
        }
    }

    hash_rust_dep_info(
        ctx,
        hasher,
        krate,
        crate_folder.as_deref(),
        target.binary.map(|bin| (bin, resolved_binary.as_ref())),
        &dep_crates,
        pin_reason,
    );
    hash_literal_readers_scoped(ctx, hasher, &literal_folders)?;

    if is_product_rust_crate(krate) {
        let manifest_digest = resolve_file_digest(
            ctx.root,
            "target/docs-samples/manifest.json",
            ctx.docs_samples_manifest_digest,
        )?;
        hash_field(hasher, "docs_samples_manifest", &manifest_digest);
    }
    if target.is_rustdoc {
        hash_opt_field(
            hasher,
            "docs_samples_expected_products",
            spec.docs_samples_expected_products.as_deref(),
        );
    }
    Ok(())
}

fn is_product_rust_crate(krate: &str) -> bool {
    krate == crate::products::COLLIE.package || krate == crate::products::FOXHOUND.package
}

fn collect_own_dep_info_paths<'a>(
    rust_inputs: &'a RustInputs,
    krate: &str,
    own_folder: Option<&str>,
    binary: Option<(&str, Option<&ResolvedRustBinary>)>,
    external_paths: &mut BTreeSet<&'a str>,
) {
    match binary {
        Some((_, Some(resolved))) => {
            let mut add_unscoped = |inputs: Option<&'a BTreeSet<String>>| {
                let Some(inputs) = inputs else { return };
                for path in inputs {
                    let already_hashed = own_folder.is_some_and(|folder| {
                        RepoPath::new(path.as_str()).is_in(folder)
                            && resolved.source_scope.includes(folder, path.as_str())
                    });
                    if !already_hashed {
                        external_paths.insert(path.as_str());
                    }
                }
            };
            add_unscoped(rust_inputs.crate_inputs(krate));
            add_unscoped(rust_inputs.target_inputs(krate, &resolved.dep_info_name));
        }
        Some((_, None)) => {}
        None => {
            let own_prefix = own_folder.map(RepoPath::new);
            for inputs in [
                rust_inputs.crate_inputs(krate),
                rust_inputs.test_inputs(krate),
            ]
            .into_iter()
            .flatten()
            {
                for path in inputs {
                    if own_prefix
                        .as_ref()
                        .is_none_or(|prefix| !RepoPath::new(path.as_str()).is_in(prefix.as_str()))
                    {
                        external_paths.insert(path.as_str());
                    }
                }
            }
        }
    }
}

/// Hashes Cargo dep-info files outside `<crate_folder>` (and any cross-target
/// or `tests/` dep-info reads for binary-scoped sub-blocks) for `krate` and its
/// transitive dependency crates; sets `pin_reason` fail-closed whenever dep-info
/// is absent or incomplete.
fn hash_rust_dep_info(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    krate: &str,
    own_folder: Option<&str>,
    binary: Option<(&str, Option<&ResolvedRustBinary>)>,
    dep_crates: &BTreeSet<String>,
    pin_reason: &mut Option<String>,
) {
    let Some(rust_inputs) = ctx.rust_inputs else {
        let label = match binary {
            Some((bin, _)) => format!("{krate}::{bin}"),
            None => krate.to_owned(),
        };
        set_pin(
            pin_reason,
            format!("missing Cargo dep-info for `{label}` (no RustInputs loaded)"),
        );
        return;
    };

    let missing_reason = match binary {
        Some((bin, Some(resolved))) => rust_inputs
            .missing_targets_reason(krate, &resolved.required_dep_info_names)
            .map(|why| format!("missing Cargo dep-info for `{krate}::{bin}`: {why}")),
        Some((bin, None)) => Some(format!(
            "cannot verify Cargo dep-info for unknown test binary `{krate}::{bin}`"
        )),
        None => {
            let raw = if let Some(pre) = ctx.precomputed {
                pre.missing_dep_info_reason(krate).map(str::to_owned)
            } else {
                rust_inputs
                    .reached(ctx.workspace, &BTreeSet::new())
                    .get(krate)
                    .filter(|read| read.missing_dep_info)
                    .map(|read| read.why.clone())
            };
            raw.map(|why| format!("missing Cargo dep-info for `{krate}`: {why}"))
        }
    };
    if let Some(why) = missing_reason {
        set_pin(pin_reason, why);
        return;
    }

    let mut external_paths: BTreeSet<&str> = BTreeSet::new();
    collect_own_dep_info_paths(rust_inputs, krate, own_folder, binary, &mut external_paths);

    for dep in dep_crates.iter().filter(|dep| dep.as_str() != krate) {
        let Some(dep_inputs) = rust_inputs.crate_inputs(dep) else {
            if !WORKSPACE_HACK_CRATES.contains(&dep.as_str()) {
                set_pin(
                    pin_reason,
                    format!(
                        "missing Cargo dep-info for transitive dependency `{dep}` of `{krate}`"
                    ),
                );
                return;
            }
            continue;
        };
        let dep_folder = ctx.workspace.folder(dep).map(RepoPath::new);
        for path in dep_inputs {
            if dep_folder
                .as_ref()
                .is_none_or(|prefix| !RepoPath::new(path.as_str()).is_in(prefix.as_str()))
            {
                external_paths.insert(path.as_str());
            }
        }
    }

    for path in external_paths {
        if let Some(oid) = ctx.tree_index.blob(path) {
            hash_kv(hasher, "dep_info_blob", path, oid);
        } else {
            let full = ctx.root.join(path);
            if let Ok(bytes) = std::fs::read(&full) {
                let digest = format!("{:x}", Sha256::digest(&bytes));
                hash_kv(hasher, "dep_info_disk", path, &digest);
            } else {
                hash_kv(hasher, "dep_info_absent", path, "absent");
            }
        }
    }
}

fn hash_vitest_common(ctx: &SubblockKeyContext<'_>, hasher: &mut Sha256) {
    for path in [
        "pnpm-lock.yaml",
        "pnpm-workspace.yaml",
        "package.json",
        "vitest.config.ts",
    ] {
        hash_tree_path(hasher, "vitest_cfg", ctx.tree_index, path);
    }
    hash_root_matching(hasher, "tsconfig", ctx.tree_index, |path| {
        !path.contains('/')
            && path.starts_with("tsconfig")
            && Path::new(path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    });
    hash_root_matching(hasher, "vitest_cfg_extra", ctx.tree_index, |path| {
        !path.contains('/') && path.starts_with("vitest.config.") && path != "vitest.config.ts"
    });
}

fn hash_vitest_subblock(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    package: Option<&str>,
    spec: &SubblockSpec,
) -> Result<()> {
    hash_vitest_common(ctx, hasher);
    hash_non_rust_member_closure(ctx, hasher, package, "ts:", ".test.")?;

    if let Some(pkg) = package {
        let bare = strip_runner_prefix(pkg);
        if matches!(bare, "sdks/typescript/collie" | "sdks/typescript/foxhound") {
            let manifest_digest = resolve_file_digest(
                ctx.root,
                "target/docs-samples/manifest.json",
                ctx.docs_samples_manifest_digest,
            )?;
            hash_field(hasher, "docs_samples_manifest", &manifest_digest);
        }
    }

    hash_order_seed_if_needed(hasher, ctx.order_seed, spec, true);
    Ok(())
}

fn hash_playwright_common(ctx: &SubblockKeyContext<'_>, hasher: &mut Sha256) -> Result<()> {
    for path in [
        "pnpm-lock.yaml",
        "pnpm-workspace.yaml",
        "package.json",
        "playwright.config.ts",
        "ci/visual/image.toml",
    ] {
        hash_tree_path(hasher, "playwright_cfg", ctx.tree_index, path);
    }
    super::docs_axe::hash_playwright_browsers_json(ctx.root, hasher)?;
    Ok(())
}

fn hash_playwright_subblock(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    package: Option<&str>,
    spec: &SubblockSpec,
) -> Result<()> {
    hash_playwright_common(ctx, hasher)?;
    hash_non_rust_member_closure(ctx, hasher, package, "ts:", ".spec.")?;

    if package.map(strip_runner_prefix) == Some("website") {
        if spec.docs_site_prebuilt == Some(false) {
            // L-09: When `target/docs-site/build` is absent at latch (`prebuilt=0`),
            // `website/tests/build.setup.ts` builds the docs site from scratch via
            // `xtask docs-site render` and `pnpm --filter @goodfetch/website run build`.
            // Hash those build sources (with a narrow v2 tag) so stale `prebuilt=0`
            // entries cannot falsely hit after edits to `docs/`, `xtask/`, owned
            // SDK `README.md`s, or `target/docs-samples/manifest.json`.
            hash_field(hasher, "docs_site_build_sources", "v2");
            for path in ctx.workspace.job_input_paths(Job::Docs) {
                hash_tree_path(hasher, "docs_site_src", ctx.tree_index, &path);
            }
            let xtask_crates = ctx.workspace.transitive_dependency_crates("xtask");
            if xtask_crates.is_empty() {
                hash_crate_folder(hasher, "docs_site_xtask", ctx.tree_index, "xtask", false);
            } else {
                for krate in &xtask_crates {
                    if let Some(folder) = ctx.workspace.folder(krate) {
                        let include_tests = ctx.tests_read_elsewhere.contains(krate);
                        hash_crate_folder(
                            hasher,
                            "docs_site_xtask",
                            ctx.tree_index,
                            &folder,
                            include_tests,
                        );
                    }
                }
            }
            let manifest_digest = resolve_file_digest(
                ctx.root,
                "target/docs-samples/manifest.json",
                ctx.docs_samples_manifest_digest,
            )?;
            hash_field(hasher, "docs_samples_manifest", &manifest_digest);
        } else {
            let build_digest = match ctx.docs_site_build_digest {
                Some(digest) => digest.to_owned(),
                None => digest_directory_if_present(&ctx.root.join("target/docs-site/build"))?,
            };
            hash_field(hasher, "docs_site_build", &build_digest);
        }
        hash_opt_field(
            hasher,
            "docs_axe_separate",
            spec.docs_axe_separate.as_deref(),
        );
        hash_opt_field(
            hasher,
            "docs_links_separate",
            spec.docs_links_separate.as_deref(),
        );
        hash_opt_field(
            hasher,
            "docs_site_prebuilt",
            spec.docs_site_prebuilt
                .map(|prebuilt| if prebuilt { "1" } else { "0" }),
        );
    }

    hash_order_seed_if_needed(hasher, ctx.order_seed, spec, true);
    Ok(())
}

fn hash_pytest_subblock(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    package: Option<&str>,
    spec: &SubblockSpec,
) -> Result<()> {
    // Scoped format bump for per-testcase pytest JUnit splitting so earlier
    // empty 112B pytest L1 entries cleanly miss without perturbing Nextest,
    // Vitest, Playwright, or Stress keys.
    if matches!(
        spec.kind,
        SubblockKind::Pytest { .. } | SubblockKind::T3Pytest { .. }
    ) {
        hash_field(hasher, "pytest_junit_split", "v2");
    }
    for path in ["uv.lock", "pyproject.toml"] {
        hash_tree_path(hasher, "pytest_cfg", ctx.tree_index, path);
    }
    hash_ancestor_conftest_files(ctx.tree_index, hasher, package);
    hash_non_rust_member_closure(ctx, hasher, package, "pytest:", ".py")?;

    if let Some(pkg) = package {
        let bare = strip_runner_prefix(pkg);
        if matches!(bare, "sdks/python/collie" | "sdks/python/foxhound") {
            let manifest_digest = resolve_file_digest(
                ctx.root,
                "target/docs-samples/manifest.json",
                ctx.docs_samples_manifest_digest,
            )?;
            hash_field(hasher, "docs_samples_manifest", &manifest_digest);
        }
    }

    hash_order_seed_if_needed(hasher, ctx.order_seed, spec, true);
    Ok(())
}

/// Hashes `<pkg>` + transitive workspace packages + `loaded_by_every_run` +
/// `Package::runs` Rust executable `built_from` closures (excluding `tests/`
/// unless `tests_read_elsewhere`) + string-literal unowned readers.
fn hash_non_rust_member_closure(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    package: Option<&str>,
    prefix_hint: &str,
    unowned_marker: &str,
) -> Result<()> {
    let Some(pkg) = package else {
        // Unowned tests: hash all tracked unowned files in matching test trees
        // (including sibling unowned helpers), plus every workspace member of
        // that ecosystem with its `transitive_dependency_folders` (including
        // `loaded_by_every_run`), `transitive_dependency_crates` (`runs`
        // closures), and string-literal unowned readers.
        let mut unowned_test_dirs = BTreeSet::new();
        for (path, oid) in ctx.tree_index.iter() {
            if ctx.workspace.owner(path).is_none()
                && !RepoPath::new(path).is_in("rnd")
                && path.contains(unowned_marker)
            {
                hash_kv(hasher, "unowned_test", path, oid);
                if let Some((parent, _)) = path.rsplit_once('/')
                    && !parent.is_empty()
                {
                    unowned_test_dirs.insert(parent.to_owned());
                }
            }
        }
        let mut literal_folders: Vec<(String, bool)> = Vec::new();
        for dir in &unowned_test_dirs {
            for (path, oid) in ctx.tree_index.under(dir) {
                if ctx.workspace.owner(path).is_none() && !RepoPath::new(path).is_in("rnd") {
                    hash_kv(hasher, "unowned_tree_file", path, oid);
                }
            }
            literal_folders.push((dir.clone(), true));
        }

        let target_kind = if prefix_hint == "pytest:" {
            affected::Kind::Python
        } else {
            affected::Kind::TypeScript
        };
        let mut all_crate_deps = BTreeSet::new();
        let mut all_pkg_folders = BTreeSet::new();
        for (member, kind) in ctx.workspace.all() {
            if kind != target_kind {
                continue;
            }
            all_crate_deps.extend(ctx.workspace.transitive_dependency_crates(&member));
            all_pkg_folders.extend(ctx.workspace.transitive_dependency_folders(&member));
        }

        let mut crate_folders = BTreeSet::new();
        for dep in &all_crate_deps {
            if let Some(folder) = ctx.workspace.folder(dep) {
                crate_folders.insert(folder.clone());
                let include_tests = ctx.tests_read_elsewhere.contains(dep);
                literal_folders.push((folder.clone(), include_tests));
                hash_crate_folder(
                    hasher,
                    "unowned_runs_crate",
                    ctx.tree_index,
                    &folder,
                    include_tests,
                );
            }
        }
        for folder in &all_pkg_folders {
            if !crate_folders.contains(folder) {
                hash_tree_path(hasher, "unowned_pkg_closure", ctx.tree_index, folder);
                literal_folders.push((folder.clone(), true));
            }
        }
        hash_literal_readers(ctx, hasher, &literal_folders)?;
        return Ok(());
    };

    let qualified = resolve_member_key(ctx.workspace, pkg, prefix_hint);
    let crate_deps = ctx.workspace.transitive_dependency_crates(&qualified);
    let mut crate_folders = BTreeSet::new();
    let mut literal_folders: Vec<(String, bool)> = Vec::new();
    for dep in &crate_deps {
        if let Some(folder) = ctx.workspace.folder(dep) {
            crate_folders.insert(folder.clone());
            let include_tests = ctx.tests_read_elsewhere.contains(dep);
            literal_folders.push((folder.clone(), include_tests));
            hash_crate_folder(hasher, "runs_crate", ctx.tree_index, &folder, include_tests);
        }
    }

    let folders = ctx.workspace.transitive_dependency_folders(&qualified);
    let bare = strip_runner_prefix(pkg);
    if folders.is_empty() {
        hash_tree_path(hasher, "pkg_direct", ctx.tree_index, bare);
        literal_folders.push((bare.to_owned(), true));
    } else {
        for folder in &folders {
            if !crate_folders.contains(folder) {
                hash_tree_path(hasher, "pkg_closure", ctx.tree_index, folder);
                literal_folders.push((folder.clone(), true));
            }
        }
    }

    hash_literal_readers(ctx, hasher, &literal_folders)
}

fn hash_smoke_subblock(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    runner: Runner,
    selection_lines: &[String],
    owning_members: &BTreeSet<String>,
    spec: &SubblockSpec,
    pin_reason: &mut Option<String>,
) -> Result<()> {
    // Scoped key bump ONLY on `SubblockKind::Smoke` so earlier empty-owner
    // `smoke:*` L1 entries on disk cleanly miss without perturbing any other
    // sub-block keys.
    hash_field(hasher, "smoke_owners", "v2");
    hash_journeys_like_subblock(
        ctx,
        hasher,
        runner,
        owning_members,
        selection_lines,
        spec,
        pin_reason,
    )
}

fn hash_journeys_like_subblock(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    runner: Runner,
    owning_members: &BTreeSet<String>,
    selection_lines: &[String],
    spec: &SubblockSpec,
    pin_reason: &mut Option<String>,
) -> Result<()> {
    let mut sorted_lines = selection_lines.to_vec();
    sorted_lines.sort();
    sorted_lines.dedup();
    for line in &sorted_lines {
        hash_field(hasher, "selection_line", line);
    }

    // `goodfetch-protocol` journeys catalog.
    if let Some(proto_folder) = ctx.workspace.folder("goodfetch-protocol") {
        hash_crate_folder(
            hasher,
            "journeys_catalog",
            ctx.tree_index,
            &proto_folder,
            ctx.tests_read_elsewhere.contains("goodfetch-protocol"),
        );
    } else {
        hash_tree_path(
            hasher,
            "journeys_catalog",
            ctx.tree_index,
            "crates/goodfetch-protocol",
        );
    }

    // All 6 core test-tools executables' transitive `built_from` closures.
    let mut tool_crates = BTreeSet::new();
    for tool_crate in SMOKE_TEST_TOOL_CRATES {
        tool_crates.extend(ctx.workspace.transitive_dependency_crates(tool_crate));
    }
    for krate in &tool_crates {
        if let Some(folder) = ctx.workspace.folder(krate) {
            let include_tests = ctx.tests_read_elsewhere.contains(krate);
            hash_crate_folder(hasher, "test_tool", ctx.tree_index, &folder, include_tests);
        }
    }

    hash_journeys_owning_members(ctx, hasher, runner, owning_members, spec, pin_reason)?;

    match runner {
        Runner::Nextest => {}
        Runner::Vitest => {
            hash_vitest_common(ctx, hasher);
            hash_order_seed_if_needed(hasher, ctx.order_seed, spec, true);
        }
        Runner::Playwright => {
            hash_playwright_common(ctx, hasher)?;
            hash_order_seed_if_needed(hasher, ctx.order_seed, spec, true);
        }
        Runner::Pytest => {
            hash_tree_path(hasher, "pytest_cfg", ctx.tree_index, "uv.lock");
            hash_tree_path(hasher, "pytest_cfg", ctx.tree_index, "pyproject.toml");
            hash_ancestor_conftest_files(ctx.tree_index, hasher, None);
            for member in owning_members {
                if member == affected::UNOWNED {
                    continue;
                }
                let resolved = resolve_member_key(ctx.workspace, member, "pytest:");
                if ctx.workspace.kind(&resolved) == Some(affected::Kind::Python) {
                    hash_ancestor_conftest_files(ctx.tree_index, hasher, Some(&resolved));
                }
            }
            hash_order_seed_if_needed(hasher, ctx.order_seed, spec, true);
        }
    }

    Ok(())
}

fn hash_journeys_owning_members(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    runner: Runner,
    owning_members: &BTreeSet<String>,
    spec: &SubblockSpec,
    pin_reason: &mut Option<String>,
) -> Result<()> {
    let prefix_hint = match runner {
        Runner::Nextest => None,
        Runner::Vitest | Runner::Playwright => Some("ts:"),
        Runner::Pytest => Some("pytest:"),
    };
    let ts_unowned_marker = if runner == Runner::Playwright {
        ".spec."
    } else {
        ".test."
    };
    for member in owning_members {
        if member == affected::UNOWNED {
            match runner {
                Runner::Nextest => {}
                Runner::Vitest | Runner::Playwright => {
                    hash_non_rust_member_closure(ctx, hasher, None, "ts:", ts_unowned_marker)?;
                }
                Runner::Pytest => {
                    hash_non_rust_member_closure(ctx, hasher, None, "pytest:", ".py")?;
                }
            }
            continue;
        }
        let resolved = match prefix_hint {
            Some(hint) => resolve_member_key(ctx.workspace, member, hint),
            None => member.clone(),
        };
        match ctx.workspace.kind(&resolved) {
            Some(affected::Kind::Crate) => {
                hash_rust_subblock(
                    ctx,
                    hasher,
                    RustSubblockTarget {
                        krate: &resolved,
                        binary: None,
                        is_rustdoc: false,
                    },
                    spec,
                    pin_reason,
                )?;
            }
            Some(affected::Kind::TypeScript) => {
                hash_non_rust_member_closure(
                    ctx,
                    hasher,
                    Some(&resolved),
                    "ts:",
                    ts_unowned_marker,
                )?;
            }
            Some(affected::Kind::Python) => {
                hash_non_rust_member_closure(ctx, hasher, Some(&resolved), "pytest:", ".py")?;
            }
            None => {
                hash_tree_path(
                    hasher,
                    "smoke_owner_direct",
                    ctx.tree_index,
                    strip_runner_prefix(member),
                );
            }
        }
    }
    Ok(())
}

/// Returns `true` for either unowned-test sentinel (`affected::UNOWNED` =
/// `":unowned"` or the legacy internal `"::unowned"`).
pub(super) fn is_unowned_sentinel(member: &str) -> bool {
    member == affected::UNOWNED || member == "::unowned"
}

fn hash_stress_subblock(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    runner: Runner,
    member: &str,
    selected_tests: &[(u32, String)],
    spec: &SubblockSpec,
    pin_reason: &mut Option<String>,
) -> Result<()> {
    let mut sorted = selected_tests.to_vec();
    sorted.sort();
    sorted.dedup();
    for (count, test_id) in &sorted {
        hash_kv(hasher, "stress_test", &count.to_string(), test_id);
    }

    let pkg = (!is_unowned_sentinel(member)).then_some(member);
    match runner {
        Runner::Nextest => {
            hash_rust_subblock(
                ctx,
                hasher,
                RustSubblockTarget {
                    krate: strip_runner_prefix(member),
                    binary: None,
                    is_rustdoc: false,
                },
                spec,
                pin_reason,
            )?;
        }
        Runner::Vitest => {
            hash_vitest_subblock(ctx, hasher, pkg, spec)?;
        }
        Runner::Playwright => {
            hash_playwright_subblock(ctx, hasher, pkg, spec)?;
        }
        Runner::Pytest => {
            hash_pytest_subblock(ctx, hasher, pkg, spec)?;
        }
    }
    Ok(())
}

fn resolve_member_key(workspace: &WorkspaceMembers, member: &str, prefix_hint: &str) -> String {
    let bare = strip_runner_prefix(member);
    let prefixed = format!("{prefix_hint}{bare}");
    if workspace.kind(&prefixed).is_some() {
        return prefixed;
    }
    if workspace.kind(member).is_some() {
        return member.to_owned();
    }
    member.to_owned()
}

/// Hashes all tracked blobs in `folder`, excluding `<folder>/tests/` unless
/// `include_tests` is true (`#2238`).
fn hash_crate_folder(
    hasher: &mut Sha256,
    tag: &str,
    index: &GitTreeIndex,
    folder: &str,
    include_tests: bool,
) {
    let trimmed = folder.trim_end_matches('/');
    let tests_prefix = format!("{trimmed}/tests/");
    let blobs = index.under(trimmed);
    if blobs.is_empty() {
        hash_kv(hasher, tag, trimmed, "absent");
        return;
    }
    for (path, oid) in blobs {
        if !include_tests && (path.starts_with(&tests_prefix) || path == format!("{trimmed}/tests"))
        {
            continue;
        }
        hash_kv(hasher, tag, path, oid);
    }
}

/// Hashes root `conftest.py` and every tracked ancestor `conftest.py` along
/// `package`'s directory chain.
fn hash_ancestor_conftest_files(index: &GitTreeIndex, hasher: &mut Sha256, package: Option<&str>) {
    let mut candidates = BTreeSet::new();
    candidates.insert("conftest.py".to_owned());
    if let Some(pkg) = package {
        let bare = strip_runner_prefix(pkg).trim_end_matches('/');
        let mut prefix = String::new();
        for segment in bare.split('/').filter(|s| !s.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(segment);
            candidates.insert(format!("{prefix}/conftest.py"));
        }
    }
    for candidate in candidates {
        hash_tree_path(hasher, "conftest", index, &candidate);
    }
}

enum LiteralFolderScope<'a> {
    All,
    ExcludeTests,
    Binary(&'a OwnCrateSourceScope),
}

impl LiteralFolderScope<'_> {
    fn includes(&self, folder: &str, path: &str) -> bool {
        match self {
            Self::All => true,
            Self::ExcludeTests => {
                let tests_prefix = format!("{folder}/tests/");
                let tests_exact = format!("{folder}/tests");
                !path.starts_with(&tests_prefix) && path != tests_exact
            }
            Self::Binary(scope) => scope.includes(folder, path),
        }
    }
}

/// Scans committed source blobs inside `folders` (each paired with whether its
/// `tests/` subfolder is included) for string literals naming any tracked
/// unowned file or directory prefix in `ctx.tree_index`, and hashes the git
/// blob OID of each matched unowned file.
fn hash_literal_readers(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    folders: &[(String, bool)],
) -> Result<()> {
    let scoped: Vec<(String, LiteralFolderScope<'_>)> = folders
        .iter()
        .map(|(folder, include_tests)| {
            (
                folder.clone(),
                if *include_tests {
                    LiteralFolderScope::All
                } else {
                    LiteralFolderScope::ExcludeTests
                },
            )
        })
        .collect();
    hash_literal_readers_scoped(ctx, hasher, &scoped)
}

fn hash_literal_readers_scoped(
    ctx: &SubblockKeyContext<'_>,
    hasher: &mut Sha256,
    folders: &[(String, LiteralFolderScope<'_>)],
) -> Result<()> {
    let owned_index = if ctx.precomputed.is_some() {
        None
    } else {
        Some(UnownedLiteralIndex::build(ctx.workspace, ctx.tree_index))
    };
    let has_unowned = ctx.precomputed.map_or_else(
        || owned_index.as_ref().is_some_and(|idx| !idx.is_empty()),
        PrecomputedKeyData::has_unowned_entries,
    );
    if !has_unowned || folders.is_empty() {
        return Ok(());
    }

    let mut source_files: Vec<(&str, &str, &str)> = Vec::new();
    let mut seen_paths = BTreeSet::new();
    let mut needed_oids = BTreeSet::new();
    for (folder, scope) in folders {
        let trimmed = folder.trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        for (path, oid) in ctx.tree_index.under(trimmed) {
            if !scope.includes(trimmed, path) {
                continue;
            }
            let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !LITERAL_SOURCE_EXTENSIONS.contains(&ext) {
                continue;
            }
            if seen_paths.insert(path) {
                source_files.push((path, oid, ext));
                if ctx.precomputed.is_none() {
                    needed_oids.insert(oid);
                }
            }
        }
    }
    if source_files.is_empty() {
        return Ok(());
    }

    if let Some(pre) = ctx.precomputed {
        pre.hash_matched_literals(hasher, &source_files);
    } else if let Some(index) = owned_index.as_ref() {
        let mut matched_indices = BTreeSet::new();
        let blobs = git_cat_file_batch(ctx.root, &needed_oids)?;
        let mut literals = Vec::new();
        for (_, oid, ext) in source_files {
            let Some(text) = blobs.get(oid) else {
                continue;
            };
            scan_blob_literals(text, ext, index, &mut literals, &mut matched_indices);
        }
        index.hash_matched_entries(hasher, &matched_indices);
    }
    Ok(())
}

/// Scans one source blob's non-comment lines for string literals matching any
/// tracked unowned file or directory prefix in `index`.
fn scan_blob_literals<'a>(
    text: &'a str,
    ext: &str,
    index: &UnownedLiteralIndex,
    literals: &mut Vec<&'a str>,
    matched_indices: &mut BTreeSet<usize>,
) {
    let markers: &[&str] = if ext == "py" {
        &["#"]
    } else {
        &["//", "/*", "*"]
    };
    for line in text.lines() {
        let trimmed = line.trim_start();
        if markers.iter().any(|marker| trimmed.starts_with(marker)) {
            continue;
        }
        literals.clear();
        extract_quoted_literals(line, ext, literals);
        for lit in literals.iter() {
            index.match_literal(lit, matched_indices);
        }
    }
}

/// Extracts quoted string literal contents from one source line using
/// extension-aware delimiters (avoiding Rust `'a` lifetime false splits).
fn extract_quoted_literals<'a>(line: &'a str, ext: &str, out: &mut Vec<&'a str>) {
    let quotes: &[u8] = match ext {
        "rs" => b"\"",
        "py" => b"\"'",
        _ => b"\"'`",
    };
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if quotes.contains(&byte) {
            let delimiter = byte;
            i += 1;
            let start = i;
            let mut escaped = false;
            while i < bytes.len() {
                if escaped {
                    escaped = false;
                    i += 1;
                    continue;
                }
                if bytes[i] == b'\\' {
                    escaped = true;
                    i += 1;
                    continue;
                }
                if bytes[i] == delimiter {
                    if let Ok(lit) = std::str::from_utf8(&bytes[start..i])
                        && !lit.is_empty()
                    {
                        out.push(lit);
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
}

/// Reads UTF-8 git blobs for `oids` in a single `git cat-file --batch` call.
fn git_cat_file_batch(root: &Path, oids: &BTreeSet<&str>) -> Result<BTreeMap<String, String>> {
    if oids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut child = git::command(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning git cat-file --batch")?;
    let mut stdin = child
        .stdin
        .take()
        .context("taking stdin of git cat-file --batch")?;
    let stdout = child
        .stdout
        .take()
        .context("taking stdout of git cat-file --batch")?;

    let mut blobs = BTreeMap::new();
    let read_result: Result<()> = std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> std::io::Result<()> {
            for oid in oids {
                writeln!(stdin, "{oid}")?;
            }
            drop(stdin);
            Ok(())
        });

        let mut reader = BufReader::new(stdout);
        let mut header = String::new();
        loop {
            header.clear();
            let n = reader
                .read_line(&mut header)
                .context("reading header from git cat-file --batch")?;
            if n == 0 {
                break;
            }
            let line = header.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(oid) = parts.next() else {
                continue;
            };
            let Some(kind) = parts.next() else {
                continue;
            };
            if kind == "missing" {
                continue;
            }
            let Some(size_str) = parts.next() else {
                bail!("malformed git cat-file --batch header: {line:?}");
            };
            let size: usize = size_str
                .parse()
                .with_context(|| format!("parsing blob size in {line:?}"))?;
            let mut buf = vec![0_u8; size];
            reader
                .read_exact(&mut buf)
                .with_context(|| format!("reading {size} bytes for git blob {oid}"))?;
            let mut trailing = [0_u8; 1];
            reader
                .read_exact(&mut trailing)
                .with_context(|| format!("reading trailing newline for git blob {oid}"))?;
            if kind == "blob"
                && let Ok(text) = String::from_utf8(buf)
            {
                blobs.insert(oid.to_owned(), text);
            }
        }

        writer
            .join()
            .map_err(|_| anyhow::anyhow!("git cat-file --batch writer thread panicked"))?
            .context("writing OIDs to git cat-file --batch")?;
        Ok(())
    });

    let output = child
        .wait_with_output()
        .context("waiting for git cat-file --batch")?;
    read_result?;
    if !output.status.success() {
        bail!(
            "git cat-file --batch failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(blobs)
}

fn resolve_file_digest(
    root: &Path,
    relative: &str,
    override_digest: Option<&str>,
) -> Result<String> {
    if let Some(digest) = override_digest {
        return Ok(digest.to_owned());
    }
    let path = root.join(relative);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(format!("{:x}", Sha256::digest(&bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok("absent".to_owned()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn digest_directory_if_present(dir: &Path) -> Result<String> {
    if !dir.is_dir() {
        return Ok("absent".to_owned());
    }
    let mut files = Vec::new();
    collect_regular_files(dir, dir, &mut files)?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    let mut hasher = Sha256::new();
    for (rel, full) in files {
        let bytes = std::fs::read(&full)
            .with_context(|| format!("reading built artifact {}", full.display()))?;
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn collect_regular_files(
    base: &Path,
    dir: &Path,
    out: &mut Vec<(String, std::path::PathBuf)>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry.with_context(|| format!("reading entry in {}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading file type of {}", path.display()))?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_regular_files(base, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(base)
                .with_context(|| format!("stripping {} from {}", base.display(), path.display()))?;
            let normalized = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push((normalized, path));
        }
    }
    Ok(())
}

fn hash_tree_path(hasher: &mut Sha256, tag: &str, index: &GitTreeIndex, path: &str) {
    let entries = index.under(path);
    if entries.is_empty() {
        hash_kv(hasher, tag, path, "absent");
        return;
    }
    for (entry_path, oid) in entries {
        hash_kv(hasher, tag, entry_path, oid);
    }
}

fn hash_root_matching(
    hasher: &mut Sha256,
    tag: &str,
    index: &GitTreeIndex,
    predicate: impl Fn(&str) -> bool,
) {
    for (path, oid) in index.iter() {
        if predicate(path) {
            hash_kv(hasher, tag, path, oid);
        }
    }
}

fn set_pin(slot: &mut Option<String>, reason: String) {
    if slot.is_none() {
        *slot = Some(reason);
    }
}

fn hash_field(hasher: &mut Sha256, tag: &str, value: &str) {
    hasher.update((tag.len() as u64).to_le_bytes());
    hasher.update(tag.as_bytes());
    hasher.update(b":");
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
    hasher.update(b"\n");
}

fn hash_opt_field(hasher: &mut Sha256, tag: &str, value: Option<&str>) {
    match value {
        Some(v) => hash_field(hasher, tag, v),
        None => hash_field(hasher, tag, "<none>"),
    }
}

fn hash_kv(hasher: &mut Sha256, tag: &str, key: &str, value: &str) {
    hasher.update((tag.len() as u64).to_le_bytes());
    hasher.update(tag.as_bytes());
    hasher.update(b":");
    hasher.update((key.len() as u64).to_le_bytes());
    hasher.update(key.as_bytes());
    hasher.update(b"=");
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
    hasher.update(b"\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use std::ffi::OsStr;
    use std::process::Command;

    const HOST_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HOST_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    /// Creates a minimal real Cargo + pnpm + uv fixture repository with git
    /// history:
    /// - `crates/lib-a` (library crate with `src/lib.rs` and `tests/it.rs`)
    /// - `crates/app-b` (depends on `lib-a`, reads `TESTING.md` literal)
    /// - `crates/unrelated-c` (independent crate)
    /// - `crates/tool-bin` (executable crate run by `packages/ts-pkg`)
    /// - `packages/ts-pkg` (pnpm package running `tool-bin`)
    /// - `packages/py-pkg` (uv package)
    fn make_fixture_repo() -> (
        tempfile::TempDir,
        WorkspaceMembers,
        String,
        String,
        GitTreeIndex,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        write(
            root,
            "Cargo.toml",
            r#"[workspace]
resolver = "2"
members = [
  "crates/lib-a",
  "crates/app-b",
  "crates/unrelated-c",
  "crates/tool-bin",
]
"#,
        );
        write(
            root,
            "crates/lib-a/Cargo.toml",
            r#"[package]
name = "lib-a"
version = "0.1.0"
edition = "2021"
"#,
        );
        write(
            root,
            "crates/lib-a/src/lib.rs",
            "pub fn value() -> u32 { 1 }\n",
        );
        write(
            root,
            "crates/lib-a/tests/it.rs",
            "#[test]\nfn it_works() { assert_eq!(lib_a::value(), 1); }\n",
        );

        write(
            root,
            "crates/app-b/Cargo.toml",
            r#"[package]
name = "app-b"
version = "0.1.0"
edition = "2021"

[dependencies]
lib-a = { path = "../lib-a" }
"#,
        );
        write(
            root,
            "crates/app-b/src/lib.rs",
            "pub const DOC: &str = \"TESTING.md\";\npub fn run() -> u32 { lib_a::value() + 1 }\n",
        );

        write(
            root,
            "crates/unrelated-c/Cargo.toml",
            r#"[package]
name = "unrelated-c"
version = "0.1.0"
edition = "2021"
"#,
        );
        write(
            root,
            "crates/unrelated-c/src/lib.rs",
            "pub fn other() -> u32 { 42 }\n",
        );

        write(
            root,
            "crates/tool-bin/Cargo.toml",
            r#"[package]
name = "tool-bin"
version = "0.1.0"
edition = "2021"
"#,
        );
        write(root, "crates/tool-bin/src/main.rs", "fn main() {}\n");

        write(root, "pnpm-workspace.yaml", "packages:\n  - 'packages/*'\n");
        write(root, "pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        write(root, "package.json", r#"{"name":"fixture","private":true}"#);
        write(root, "vitest.config.ts", "export default {};\n");
        write(root, "playwright.config.ts", "export default {};\n");
        write(
            root,
            "packages/ts-pkg/package.json",
            r#"{"name":"@fixture/ts-pkg","version":"0.0.0","goodfetch":{"runs":["tool-bin"]}}"#,
        );
        write(
            root,
            "packages/ts-pkg/src/index.test.ts",
            "export const x = 1;\n",
        );

        write(
            root,
            "pyproject.toml",
            "[tool.uv.workspace]\nmembers = [\"packages/py-pkg\"]\n",
        );
        write(root, "uv.lock", "version = 1\n");
        write(root, "conftest.py", "# root conftest\n");
        write(
            root,
            "packages/py-pkg/pyproject.toml",
            "[project]\nname = \"py-pkg\"\nversion = \"0.1.0\"\n[tool.goodfetch]\nruns = [\"tool-bin\"]\n",
        );
        write(root, "packages/py-pkg/test_ok.py", "def test_ok(): pass\n");

        write(root, "quarantine.toml", "# empty\n");
        write(root, "ci/known-failures.toml", "# empty\n");
        write(root, "TESTING.md", "# Testing\n");
        write(root, "UNRELATED.md", "# Unrelated\n");

        init_and_commit(root);
        let head = git::line(root, &["rev-parse", "HEAD"]).unwrap();
        let tree = git::line(root, &["rev-parse", "HEAD^{tree}"]).unwrap();
        let index = GitTreeIndex::from_git(root, &tree).unwrap();
        let workspace = WorkspaceMembers::read(OsStr::new("cargo"), root).unwrap();
        (dir, workspace, head, tree, index)
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    fn init_and_commit(root: &Path) {
        run_git(root, &["init", "-q"]);
        run_git(root, &["config", "user.name", "Test"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
    }

    fn commit_all(root: &Path, msg: &str) -> (String, String, GitTreeIndex) {
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", msg]);
        let head = git::line(root, &["rev-parse", "HEAD"]).unwrap();
        let tree = git::line(root, &["rev-parse", "HEAD^{tree}"]).unwrap();
        let index = GitTreeIndex::from_git(root, &tree).unwrap();
        (head, tree, index)
    }

    fn run_git(root: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Creates synthetic Cargo dep-info files under `root/target/debug/deps/`
    /// so `evidence::rust_inputs` sees complete dep-info for all crates.
    fn write_complete_dep_info(root: &Path, extra_app_b_read: Option<&str>) -> RustInputs {
        let canonical = std::fs::canonicalize(root).unwrap();
        let target = canonical.join("target");
        let deps = target.join("debug/deps");
        std::fs::create_dir_all(&deps).unwrap();

        let lib_a_src = canonical.join("crates/lib-a/src/lib.rs");
        let lib_a_it = canonical.join("crates/lib-a/tests/it.rs");
        let app_b_src = canonical.join("crates/app-b/src/lib.rs");
        let unrelated_src = canonical.join("crates/unrelated-c/src/lib.rs");
        let tool_src = canonical.join("crates/tool-bin/src/main.rs");

        std::fs::write(
            deps.join("lib_a-0001.d"),
            format!("lib_a: {}\n", lib_a_src.display()),
        )
        .unwrap();
        std::fs::write(
            deps.join("it-0002.d"),
            format!("it: {}\n", lib_a_it.display()),
        )
        .unwrap();
        let mut app_b_line = format!("app_b: {}", app_b_src.display());
        if let Some(extra) = extra_app_b_read {
            app_b_line.push(' ');
            app_b_line.push_str(&canonical.join(extra).display().to_string());
        }
        app_b_line.push('\n');
        std::fs::write(deps.join("app_b-0003.d"), app_b_line).unwrap();
        std::fs::write(
            deps.join("unrelated_c-0004.d"),
            format!("unrelated_c: {}\n", unrelated_src.display()),
        )
        .unwrap();
        std::fs::write(
            deps.join("tool_bin-0005.d"),
            format!("tool_bin: {}\n", tool_src.display()),
        )
        .unwrap();

        let members = WorkspaceMembers::read(OsStr::new("cargo"), &canonical).unwrap();
        super::super::evidence::rust_inputs(&canonical, OsStr::new("cargo"), &target, &members)
            .unwrap()
    }

    fn base_rust_spec(krate: &str, suite: SubblockSuite) -> SubblockSpec {
        SubblockSpec {
            step: match suite {
                SubblockSuite::Quick => "quick".to_owned(),
                SubblockSuite::T2 => "t2-suite".to_owned(),
                SubblockSuite::PreMerge => "pre-merge".to_owned(),
                SubblockSuite::T3 => "t3-run".to_owned(),
                SubblockSuite::Release => "release".to_owned(),
            },
            kind: SubblockKind::Nextest {
                krate: krate.to_owned(),
                binary: None,
            },
            suite,
            layer: Layer::Merge,
            nextest_profile: Some("t2".to_owned()),
            cargo_profile: Some("test".to_owned()),
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        }
    }

    #[test]
    fn subblock_id_validates_and_builds_safe_slugs() {
        let id = SubblockId::parse("vitest:sdks/typescript/collie").unwrap();
        let slug = id.slug();
        assert!(!slug.contains('/'));
        assert!(!slug.contains(':'));
        assert!(SubblockId::parse("").is_err());
        assert!(SubblockId::parse("nextest:../escape").is_err());
        assert!(SubblockId::parse("nextest:bad\tid").is_err());

        let valid_key = ContentKey::parse(HOST_A).unwrap();
        assert_eq!(valid_key.as_str(), HOST_A);
        assert!(ContentKey::parse("short").is_err());
        assert!(ContentKey::parse(&HOST_A.to_ascii_uppercase()).is_err());

        // Exercise canonical IDs across all SubblockKind, SubblockSuite, and StressTier variants.
        let kinds = [
            SubblockKind::Rustdoc {
                krate: "app-b".to_owned(),
            },
            SubblockKind::Vitest { package: None },
            SubblockKind::Playwright { package: None },
            SubblockKind::Playwright {
                package: Some("website".to_owned()),
            },
            SubblockKind::Pytest { package: None },
            SubblockKind::T3Nextest {
                krate: "app-b".to_owned(),
                binary: None,
            },
            SubblockKind::T3Nextest {
                krate: "xtask".to_owned(),
                binary: Some("it_gate".to_owned()),
            },
            SubblockKind::Nextest {
                krate: "xtask".to_owned(),
                binary: Some("bin/xtask".to_owned()),
            },
            SubblockKind::Nextest {
                krate: "app-b".to_owned(),
                binary: Some(crate::junit::NEXTEST_LIB_BINARY.to_owned()),
            },
            SubblockKind::T3Docker {
                krate: "app-b".to_owned(),
            },
            SubblockKind::T3Vitest { package: None },
            SubblockKind::T3Playwright { package: None },
            SubblockKind::T3Pytest { package: None },
            SubblockKind::T3Journeys {
                runner: Runner::Nextest,
                owning_members: BTreeSet::new(),
            },
            SubblockKind::T3Conformance {
                runner: Runner::Nextest,
                owning_members: BTreeSet::new(),
            },
            SubblockKind::T3Visual,
            SubblockKind::T3LintDocs,
            SubblockKind::Stress {
                tier: StressTier::T3,
                runner: Runner::Nextest,
                member: "app-b".to_owned(),
                selected_tests: Vec::new(),
            },
        ];
        for kind in kinds {
            assert_ne!(kind.subblock_id().unwrap().as_str(), "");
        }
        assert_eq!(SubblockSuite::T3.as_str(), "t3");
        assert_eq!(SubblockSuite::Release.as_str(), "release");
    }

    fn make_ctx<'a>(
        root: &'a Path,
        head: &'a str,
        tree: &'a str,
        tree_index: &'a GitTreeIndex,
        workspace: &'a WorkspaceMembers,
        rust_inputs: Option<&'a RustInputs>,
        tests_read_elsewhere: &'a BTreeSet<String>,
    ) -> SubblockKeyContext<'a> {
        SubblockKeyContext {
            root,
            head,
            tree,
            tree_index,
            host_fingerprint: HOST_A,
            workspace,
            rust_inputs,
            tests_read_elsewhere,
            order_seed: Some("seed-1"),
            skipped_txt_digest: Some("none"),
            docs_samples_manifest_digest: Some("none"),
            docs_site_build_digest: None,
            precomputed: None,
        }
    }

    #[test]
    fn rust_key_preserves_2238_and_unrelated_edits_and_respects_tests_read_elsewhere() {
        let (dir, workspace, head1, tree1, idx1) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, None);
        let spec = base_rust_spec("app-b", SubblockSuite::T2);
        let empty =
            SubblockKeyContext::discover_tests_read_elsewhere(root, &workspace, &idx1).unwrap();
        let ctx1 = make_ctx(
            root,
            &head1,
            &tree1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );
        let r1 = compute_subblock_key_detailed(&ctx1, &spec).unwrap();
        assert!(!r1.pinned_to_tree);

        // Unrelated crate + unrelated unowned doc MUST NOT invalidate `app-b`.
        write(
            root,
            "crates/unrelated-c/src/lib.rs",
            "pub fn other() -> u32 { 99 }\n",
        );
        write(root, "UNRELATED.md", "# Changed unrelated doc\n");
        let (head2, tree2, idx2) = commit_all(root, "edit unrelated");
        let ctx2 = SubblockKeyContext {
            head: &head2,
            tree: &tree2,
            tree_index: &idx2,
            ..ctx1
        };
        assert_eq!(
            r1.content_key,
            compute_subblock_key(&ctx2, &spec).unwrap(),
            "unrelated crate/file edit must preserve ContentKey"
        );

        // Editing `lib-a/tests/it.rs` preserves `app-b` (#2238) unless flagged.
        write(
            root,
            "crates/lib-a/tests/it.rs",
            "#[test]\nfn it_works() { assert_eq!(lib_a::value(), 1); /* edited */ }\n",
        );
        let (head3, tree3, idx3) = commit_all(root, "edit dep tests only");
        let ctx3 = SubblockKeyContext {
            head: &head3,
            tree: &tree3,
            tree_index: &idx3,
            ..ctx2
        };
        assert_eq!(
            r1.content_key,
            compute_subblock_key(&ctx3, &spec).unwrap(),
            "dependency tests/-only edit must preserve #2238 ContentKey"
        );

        let mut flagged = BTreeSet::new();
        flagged.insert("lib-a".to_owned());
        let ctx2_flagged = SubblockKeyContext {
            tests_read_elsewhere: &flagged,
            ..ctx2
        };
        let ctx3_flagged = SubblockKeyContext {
            tests_read_elsewhere: &flagged,
            ..ctx3
        };
        assert_ne!(
            compute_subblock_key(&ctx2_flagged, &spec).unwrap(),
            compute_subblock_key(&ctx3_flagged, &spec).unwrap(),
            "tests_read_elsewhere must include dependency tests/ in ContentKey"
        );
    }

    #[test]
    fn rust_key_invalidates_on_transitive_dep_src_literal_reader_and_own_src() {
        let (dir, workspace, head1, tree1, idx1) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, None);
        let spec = base_rust_spec("app-b", SubblockSuite::T2);
        let empty = BTreeSet::new();
        let ctx1 = make_ctx(
            root,
            &head1,
            &tree1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );
        let k1 = compute_subblock_key(&ctx1, &spec).unwrap();

        // Transitive dep src edit busts key.
        write(
            root,
            "crates/lib-a/src/lib.rs",
            "pub fn value() -> u32 { 2 }\n",
        );
        let (head2, tree2, idx2) = commit_all(root, "edit dep src");
        let ctx2 = SubblockKeyContext {
            head: &head2,
            tree: &tree2,
            tree_index: &idx2,
            ..ctx1
        };
        let k2 = compute_subblock_key(&ctx2, &spec).unwrap();
        assert_ne!(
            k1, k2,
            "transitive dependency src edit must bust ContentKey"
        );

        // Literal-read unowned file edit busts key.
        write(root, "TESTING.md", "# Updated Testing\n");
        let (head3, tree3, idx3) = commit_all(root, "edit TESTING.md");
        let ctx3 = SubblockKeyContext {
            head: &head3,
            tree: &tree3,
            tree_index: &idx3,
            ..ctx2
        };
        let k3 = compute_subblock_key(&ctx3, &spec).unwrap();
        assert_ne!(
            k2, k3,
            "literal-read unowned file edit must bust ContentKey"
        );

        // Own source edit busts key.
        write(
            root,
            "crates/app-b/src/lib.rs",
            "pub const DOC: &str = \"TESTING.md\";\npub fn run() -> u32 { lib_a::value() + 2 }\n",
        );
        let (head4, tree4, idx4) = commit_all(root, "edit app-b src");
        let ctx4 = SubblockKeyContext {
            head: &head4,
            tree: &tree4,
            tree_index: &idx4,
            ..ctx3
        };
        assert_ne!(
            k3,
            compute_subblock_key(&ctx4, &spec).unwrap(),
            "own crate edit must bust ContentKey"
        );
    }

    #[test]
    fn missing_dep_info_fails_closed_to_head_tree() {
        let (dir, workspace, head1, tree1, idx1) = make_fixture_repo();
        let root = dir.path();
        let spec = base_rust_spec("app-b", SubblockSuite::T2);
        let empty = BTreeSet::new();
        let ctx1 = make_ctx(root, &head1, &tree1, &idx1, &workspace, None, &empty);
        let r1 = compute_subblock_key_detailed(&ctx1, &spec).unwrap();
        assert!(
            r1.pinned_to_tree,
            "missing RustInputs must pin to HEAD^{{tree}}"
        );

        write(root, "UNRELATED.md", "# Touched\n");
        let (head2, tree2, idx2) = commit_all(root, "unrelated commit");
        let ctx2 = SubblockKeyContext {
            head: &head2,
            tree: &tree2,
            tree_index: &idx2,
            ..ctx1
        };
        let r2 = compute_subblock_key_detailed(&ctx2, &spec).unwrap();
        assert!(r2.pinned_to_tree);
        assert_ne!(
            r1.content_key, r2.content_key,
            "missing dep-info must not reuse across commits"
        );
    }

    #[test]
    fn host_fingerprint_quarantine_and_known_failures_invalidation() {
        let (dir, workspace, head1, tree1, idx1) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, None);
        let empty = BTreeSet::new();
        let ctx_a = make_ctx(
            root,
            &head1,
            &tree1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );

        let t2_rust = base_rust_spec("app-b", SubblockSuite::T2);
        let t1_rust = base_rust_spec("app-b", SubblockSuite::Quick);
        let t3_rust = base_rust_spec("app-b", SubblockSuite::PreMerge);

        let ctx_b = SubblockKeyContext {
            host_fingerprint: HOST_B,
            ..ctx_a
        };
        assert_ne!(
            compute_subblock_key(&ctx_a, &t2_rust).unwrap(),
            compute_subblock_key(&ctx_b, &t2_rust).unwrap(),
            "host_fingerprint change must bust ContentKey"
        );

        // `ci/known-failures.toml` edit busts T2, preserves T1 & T3 PreMerge.
        let k_t2_before = compute_subblock_key(&ctx_a, &t2_rust).unwrap();
        let k_t1_before = compute_subblock_key(&ctx_a, &t1_rust).unwrap();
        let k_t3_before = compute_subblock_key(&ctx_a, &t3_rust).unwrap();
        write(root, "ci/known-failures.toml", "# added known failure\n");
        let (head2, tree2, idx2) = commit_all(root, "edit known-failures");
        let ctx_kf = SubblockKeyContext {
            head: &head2,
            tree: &tree2,
            tree_index: &idx2,
            ..ctx_a
        };
        assert_ne!(
            k_t2_before,
            compute_subblock_key(&ctx_kf, &t2_rust).unwrap(),
            "known-failures.toml edit must bust T2"
        );
        assert_eq!(
            k_t1_before,
            compute_subblock_key(&ctx_kf, &t1_rust).unwrap(),
            "known-failures.toml edit must preserve T1 quick"
        );
        assert_eq!(
            k_t3_before,
            compute_subblock_key(&ctx_kf, &t3_rust).unwrap(),
            "known-failures.toml edit must preserve T3 pre-merge"
        );

        // `quarantine.toml` edit busts all tiers.
        let k_t1_pre_q = compute_subblock_key(&ctx_kf, &t1_rust).unwrap();
        write(root, "quarantine.toml", "# quarantined\n");
        let (head3, tree3, idx3) = commit_all(root, "edit quarantine");
        let ctx_q = SubblockKeyContext {
            head: &head3,
            tree: &tree3,
            tree_index: &idx3,
            ..ctx_kf
        };
        assert_ne!(
            k_t1_pre_q,
            compute_subblock_key(&ctx_q, &t1_rust).unwrap(),
            "quarantine.toml edit must bust ContentKey"
        );
    }

    fn assert_t2_selection_flags_separate_keys(ctx: &SubblockKeyContext<'_>, base: &SubblockSpec) {
        let base_key = compute_subblock_key(ctx, base).unwrap();
        let skip_mcp = SubblockSpec {
            mcp_conformance_t2: false,
            ..base.clone()
        };
        assert_ne!(
            base_key,
            compute_subblock_key(ctx, &skip_mcp).unwrap(),
            "mcp_conformance_t2 must separate t2-suite subblock keys"
        );
        let skip_attached = SubblockSpec {
            pytest_t2_attached: false,
            ..base.clone()
        };
        assert_ne!(
            base_key,
            compute_subblock_key(ctx, &skip_attached).unwrap(),
            "pytest_t2_attached must separate t2-suite subblock keys"
        );
    }

    #[test]
    fn non_rust_order_seed_and_runs_binary_invalidation() {
        let (dir, workspace, head1, tree1, idx1) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, None);
        let empty = BTreeSet::new();
        let ctx1 = make_ctx(
            root,
            &head1,
            &tree1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );

        let vitest_t2 = SubblockSpec {
            step: "t2-suite".to_owned(),
            kind: SubblockKind::Vitest {
                package: Some("packages/ts-pkg".to_owned()),
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: None,
            cargo_profile: None,
            vitest_t2_tags_filter: Some("hermetic".to_owned()),
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        };
        let vitest_t3 = SubblockSpec {
            step: "pre-merge".to_owned(),
            suite: SubblockSuite::PreMerge,
            ..vitest_t2.clone()
        };
        let ctx_seed2 = SubblockKeyContext {
            order_seed: Some("seed-2"),
            ..ctx1
        };
        assert_eq!(
            compute_subblock_key(&ctx1, &vitest_t2).unwrap(),
            compute_subblock_key(&ctx_seed2, &vitest_t2).unwrap(),
            "Vitest in Form::T2 must stay seedless per P12"
        );
        assert_ne!(
            compute_subblock_key(&ctx1, &vitest_t3).unwrap(),
            compute_subblock_key(&ctx_seed2, &vitest_t3).unwrap(),
            "Vitest in Form::All/PreMerge must include GOODFETCH_ORDER_SEED"
        );
        assert_t2_selection_flags_separate_keys(&ctx1, &vitest_t2);

        let py_spec = SubblockSpec {
            step: "t2-suite".to_owned(),
            kind: SubblockKind::Pytest {
                package: Some("packages/py-pkg".to_owned()),
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: None,
            cargo_profile: None,
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        };
        let ts_before = compute_subblock_key(&ctx1, &vitest_t2).unwrap();
        let py_before = compute_subblock_key(&ctx1, &py_spec).unwrap();
        write(
            root,
            "crates/tool-bin/src/main.rs",
            "fn main() { let _ = 1; }\n",
        );
        let (head2, tree2, idx2) = commit_all(root, "edit tool-bin");
        let ctx_tool = SubblockKeyContext {
            head: &head2,
            tree: &tree2,
            tree_index: &idx2,
            ..ctx1
        };
        assert_ne!(
            ts_before,
            compute_subblock_key(&ctx_tool, &vitest_t2).unwrap(),
            "runs binary crate edit must bust Vitest package"
        );
        assert_ne!(
            py_before,
            compute_subblock_key(&ctx_tool, &py_spec).unwrap(),
            "runs binary crate edit must bust pytest package"
        );
    }

    #[test]
    fn dep_info_external_file_read_busts_key_when_edited() {
        let (dir, workspace, head1, tree1, idx1) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, Some("UNRELATED.md"));
        let spec = base_rust_spec("app-b", SubblockSuite::T2);
        let empty = BTreeSet::new();
        let ctx1 = make_ctx(
            root,
            &head1,
            &tree1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );
        let k1 = compute_subblock_key(&ctx1, &spec).unwrap();
        write(root, "UNRELATED.md", "# Modified via include_str\n");
        let (head2, tree2, idx2) = commit_all(root, "edit dep-info file");
        let ctx2 = SubblockKeyContext {
            head: &head2,
            tree: &tree2,
            tree_index: &idx2,
            ..ctx1
        };
        assert_ne!(
            k1,
            compute_subblock_key(&ctx2, &spec).unwrap(),
            "file listed in Cargo dep-info must bust ContentKey"
        );
    }

    #[test]
    fn smoke_subblock_key_captures_selection_and_is_seedless_for_nextest() {
        let (dir, workspace, head1, tree1, idx1) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, None);
        let empty = BTreeSet::new();
        let ctx1 = make_ctx(
            root,
            &head1,
            &tree1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );
        let ctx_seed_b = SubblockKeyContext {
            order_seed: Some("seed-b"),
            ..ctx1
        };

        let mut owners = BTreeSet::new();
        owners.insert("app-b".to_owned());
        let smoke1 = SubblockSpec {
            step: "smoke-journeys".to_owned(),
            kind: SubblockKind::Smoke {
                runner: Runner::Nextest,
                selection_lines: vec!["nextest\tapp-b::it a".to_owned()],
                owning_members: owners.clone(),
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: Some("t2".to_owned()),
            cargo_profile: Some("test".to_owned()),
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        };
        let smoke2 = SubblockSpec {
            kind: SubblockKind::Smoke {
                runner: Runner::Nextest,
                selection_lines: vec![
                    "nextest\tapp-b::it a".to_owned(),
                    "nextest\tapp-b::it b".to_owned(),
                ],
                owning_members: owners,
            },
            ..smoke1.clone()
        };
        assert_eq!(
            compute_subblock_key(&ctx1, &smoke1).unwrap(),
            compute_subblock_key(&ctx_seed_b, &smoke1).unwrap(),
            "smoke:nextest must be seedless"
        );
        assert_ne!(
            compute_subblock_key(&ctx1, &smoke1).unwrap(),
            compute_subblock_key(&ctx1, &smoke2).unwrap(),
            "smoke selection change must bust ContentKey"
        );
    }

    #[test]
    fn stress_subblock_key_captures_counts_and_shuffled_runner_order_seed() {
        let (dir, workspace, head1, tree1, idx1) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, None);
        let empty = BTreeSet::new();
        let ctx1 = make_ctx(
            root,
            &head1,
            &tree1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );
        let ctx_seed_b = SubblockKeyContext {
            order_seed: Some("seed-b"),
            ..ctx1
        };

        let stress_rust = SubblockSpec {
            step: "stress".to_owned(),
            kind: SubblockKind::Stress {
                tier: StressTier::T2,
                runner: Runner::Nextest,
                member: "app-b".to_owned(),
                selected_tests: vec![(20, "app-b::it a".to_owned())],
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: Some("t2".to_owned()),
            cargo_profile: Some("test".to_owned()),
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        };
        let stress_rust_count = SubblockSpec {
            kind: SubblockKind::Stress {
                tier: StressTier::T2,
                runner: Runner::Nextest,
                member: "app-b".to_owned(),
                selected_tests: vec![(10, "app-b::it a".to_owned())],
            },
            ..stress_rust.clone()
        };
        assert_eq!(
            compute_subblock_key(&ctx1, &stress_rust).unwrap(),
            compute_subblock_key(&ctx_seed_b, &stress_rust).unwrap(),
            "stress nextest must be seedless"
        );
        assert_ne!(
            compute_subblock_key(&ctx1, &stress_rust).unwrap(),
            compute_subblock_key(&ctx1, &stress_rust_count).unwrap(),
            "stress required_count change must bust ContentKey"
        );

        let stress_vitest = SubblockSpec {
            step: "stress".to_owned(),
            kind: SubblockKind::Stress {
                tier: StressTier::T2,
                runner: Runner::Vitest,
                member: "packages/ts-pkg".to_owned(),
                selected_tests: vec![(10, "suite > test_a".to_owned())],
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: None,
            cargo_profile: None,
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        };
        assert_ne!(
            compute_subblock_key(&ctx1, &stress_vitest).unwrap(),
            compute_subblock_key(&ctx_seed_b, &stress_vitest).unwrap(),
            "stress vitest must include GOODFETCH_ORDER_SEED"
        );
    }

    #[test]
    fn unowned_subblock_key_invalidates_on_ecosystem_pkg_and_sibling_helper() {
        let (dir, workspace, head1, tree1, idx1) = make_fixture_repo();
        let root = dir.path();
        let empty = BTreeSet::new();
        let unowned_spec = SubblockSpec {
            step: "t2-suite".to_owned(),
            kind: SubblockKind::Vitest { package: None },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: None,
            cargo_profile: None,
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        };
        write(root, "extra-tests/unowned.test.ts", "export const a = 1;\n");
        write(root, "extra-tests/helper.ts", "export const h = 1;\n");
        let (h_base, t_base, idx_base) = commit_all(root, "add unowned test and sibling helper");
        let ctx_base = make_ctx(root, &h_base, &t_base, &idx_base, &workspace, None, &empty);
        let key_base = compute_subblock_key(&ctx_base, &unowned_spec).unwrap();

        // Editing sibling unowned helper inside the same test tree must bust ::unowned.
        write(root, "extra-tests/helper.ts", "export const h = 2;\n");
        let (h_sib, t_sib, idx_sib) = commit_all(root, "edit sibling unowned helper");
        let ctx_sib = make_ctx(root, &h_sib, &t_sib, &idx_sib, &workspace, None, &empty);
        let key_sib = compute_subblock_key(&ctx_sib, &unowned_spec).unwrap();
        assert_ne!(
            key_base, key_sib,
            "editing sibling helper in unowned test tree must invalidate vitest::unowned"
        );

        // Editing an ecosystem workspace package (`packages/ts-pkg`) must bust ::unowned.
        write(root, "packages/ts-pkg/index.ts", "export const x = 999;\n");
        let (h_pkg, t_pkg, idx_pkg) = commit_all(root, "edit ts ecosystem workspace package");
        let ctx_pkg = make_ctx(root, &h_pkg, &t_pkg, &idx_pkg, &workspace, None, &empty);
        let key_pkg = compute_subblock_key(&ctx_pkg, &unowned_spec).unwrap();
        assert_ne!(
            key_sib, key_pkg,
            "editing ecosystem workspace package must invalidate vitest::unowned"
        );
        let _ = (head1, tree1, idx1);
    }

    #[test]
    fn literal_readers_match_dir_literals_dep_crates_rust_attrs_and_committed_blobs() {
        let (dir, workspace, _, _, _) = make_fixture_repo();
        let root = dir.path();
        // Unowned files under `skills/` and `docs/guide.md`.
        write(root, "skills/alpha/SKILL.md", "skill v1\n");
        write(root, "docs/guide.md", "guide v1\n");
        // Transitive dep `lib-a` references directory literal `"skills"` AND
        // uses a Rust `#[doc = include_str!("../../docs/guide.md")]` attribute.
        write(
            root,
            "crates/lib-a/src/lib.rs",
            "#[doc = include_str!(\"../../docs/guide.md\")]\n\
             pub fn skills_dir() -> &'static str { \"skills\" }\n",
        );
        let (h1, t1, idx1) = commit_all(root, "add dir literal and rust attr in dep crate");
        let rust_inputs = write_complete_dep_info(root, None);
        let empty = BTreeSet::new();
        let spec = base_rust_spec("app-b", SubblockSuite::T2);

        let ctx1 = make_ctx(
            root,
            &h1,
            &t1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );
        let pre1 = ctx1.precompute().unwrap();
        let ctx1_pre = SubblockKeyContext {
            precomputed: Some(&pre1),
            ..ctx1
        };
        let key1 = compute_subblock_key(&ctx1, &spec).unwrap();
        let key1_pre = compute_subblock_key(&ctx1_pre, &spec).unwrap();
        assert_eq!(
            key1, key1_pre,
            "PrecomputedKeyData must produce identical ContentKey"
        );

        // Dirtying worktree disk without committing MUST NOT change key for `idx1`
        // (proving committed git blobs are read via `git cat-file --batch`).
        write(
            root,
            "crates/lib-a/src/lib.rs",
            "pub fn skills_dir() -> &'static str { \"unrelated\" }\n",
        );
        let key1_dirty_disk = compute_subblock_key(&ctx1, &spec).unwrap();
        assert_eq!(
            key1, key1_dirty_disk,
            "hash_literal_readers must read committed git blobs, not dirty worktree disk"
        );
        // Restore lib-a before committing unowned edits.
        write(
            root,
            "crates/lib-a/src/lib.rs",
            "#[doc = include_str!(\"../../docs/guide.md\")]\n\
             pub fn skills_dir() -> &'static str { \"skills\" }\n",
        );

        // Editing an unowned file inside `"skills"` must invalidate `app-b` via dep `lib-a`.
        write(root, "skills/alpha/SKILL.md", "skill v2\n");
        let (h2, t2, idx2) = commit_all(root, "edit file under skills dir");
        let ctx2 = make_ctx(
            root,
            &h2,
            &t2,
            &idx2,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );
        let key2 = compute_subblock_key(&ctx2, &spec).unwrap();
        assert_ne!(
            key1, key2,
            "directory literal in transitive dep crate must invalidate consumer ContentKey"
        );

        // Editing `docs/guide.md` referenced by `#[doc = include_str!(...)]` must invalidate `app-b`.
        write(root, "docs/guide.md", "guide v2\n");
        let (h3, t3, idx3) = commit_all(root, "edit doc referenced by #[doc = include_str!]");
        let ctx3 = make_ctx(
            root,
            &h3,
            &t3,
            &idx3,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );
        let key3 = compute_subblock_key(&ctx3, &spec).unwrap();
        assert_ne!(
            key2, key3,
            "Rust #[doc = include_str!(...)] attribute must not be stripped as a comment"
        );
    }

    #[test]
    fn smoke_vitest_and_pytest_include_full_config_and_conftest_closures() {
        let (dir, workspace, _, _, _) = make_fixture_repo();
        let root = dir.path();
        write(root, "pnpm-workspace.yaml", "packages: ['packages/*']\n");
        write(root, "tsconfig.json", "{}\n");
        write(root, "conftest.py", "ROOT_CONFTEST = 1\n");
        let (h1, t1, idx1) = commit_all(root, "add vitest workspace/tsconfig and root conftest");
        let empty = BTreeSet::new();

        let smoke_vitest = SubblockSpec {
            step: "smoke-journeys".to_owned(),
            kind: SubblockKind::Smoke {
                runner: Runner::Vitest,
                selection_lines: vec!["vitest-core".to_owned()],
                owning_members: BTreeSet::new(),
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: None,
            cargo_profile: None,
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        };
        let smoke_pytest = SubblockSpec {
            kind: SubblockKind::Smoke {
                runner: Runner::Pytest,
                selection_lines: vec!["pytest-core".to_owned()],
                owning_members: BTreeSet::new(),
            },
            ..smoke_vitest.clone()
        };

        let ctx1 = make_ctx(root, &h1, &t1, &idx1, &workspace, None, &empty);
        let k_vitest_1 = compute_subblock_key(&ctx1, &smoke_vitest).unwrap();
        let k_pytest_1 = compute_subblock_key(&ctx1, &smoke_pytest).unwrap();

        write(
            root,
            "pnpm-workspace.yaml",
            "packages: ['packages/*']\ncatalog:\n  vitest: 5.0.6\n",
        );
        let (h2, t2, idx2) = commit_all(root, "bump vitest catalog in pnpm-workspace.yaml");
        let ctx2 = make_ctx(root, &h2, &t2, &idx2, &workspace, None, &empty);
        assert_ne!(
            k_vitest_1,
            compute_subblock_key(&ctx2, &smoke_vitest).unwrap(),
            "smoke:vitest must invalidate on pnpm-workspace.yaml change"
        );

        write(root, "conftest.py", "ROOT_CONFTEST = 2\n");
        let (h3, t3, idx3) = commit_all(root, "edit root conftest.py");
        let ctx3 = make_ctx(root, &h3, &t3, &idx3, &workspace, None, &empty);
        assert_ne!(
            k_pytest_1,
            compute_subblock_key(&ctx3, &smoke_pytest).unwrap(),
            "smoke:pytest must invalidate on ancestor conftest.py change"
        );
    }

    #[test]
    fn tree_key_index_persists_hits_and_invalidates_on_schema_or_tree_mismatch() {
        let (dir, workspace, head, tree, idx) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, None);
        let records = tempfile::tempdir().unwrap();
        let spec = base_rust_spec("app-b", SubblockSuite::T3);

        // Cold build creates `<records>/t3-key-index/<tree>.json` and matches unprecomputed key.
        let (tests_cold, pre_cold) = PrecomputedKeyData::load_or_build_for_tree(
            records.path(),
            root,
            &tree,
            &workspace,
            &idx,
            Some(&rust_inputs),
        )
        .unwrap();
        let index_file = tree_key_index_path(records.path(), &tree);
        assert!(index_file.is_file());

        let ctx_unpre = make_ctx(
            root,
            &head,
            &tree,
            &idx,
            &workspace,
            Some(&rust_inputs),
            &tests_cold,
        );
        let key_unpre = compute_subblock_key(&ctx_unpre, &spec).unwrap();
        let ctx_cold = SubblockKeyContext {
            precomputed: Some(&pre_cold),
            ..ctx_unpre
        };
        let key_cold = compute_subblock_key(&ctx_cold, &spec).unwrap();
        assert_eq!(key_unpre, key_cold);

        // Warm hit: inject a distinct marker in `tests_read_elsewhere` inside the persisted file
        // to prove warm load reads from disk rather than rescanning.
        let mut persisted: PersistedTreeKeyIndex =
            serde_json::from_str(&std::fs::read_to_string(&index_file).unwrap()).unwrap();
        persisted
            .tests_read_elsewhere
            .insert("cached-marker-crate".to_owned());
        std::fs::write(&index_file, serde_json::to_vec(&persisted).unwrap()).unwrap();

        let (tests_warm, pre_warm) = PrecomputedKeyData::load_or_build_for_tree(
            records.path(),
            root,
            &tree,
            &workspace,
            &idx,
            Some(&rust_inputs),
        )
        .unwrap();
        assert!(tests_warm.contains("cached-marker-crate"));
        let ctx_warm = SubblockKeyContext {
            precomputed: Some(&pre_warm),
            ..ctx_unpre
        };
        assert_eq!(key_cold, compute_subblock_key(&ctx_warm, &spec).unwrap());

        // Schema version mismatch must fail-open to recompute and overwrite the stale index.
        persisted.schema_version = TREE_KEY_INDEX_SCHEMA_VERSION + 99;
        std::fs::write(&index_file, serde_json::to_vec(&persisted).unwrap()).unwrap();
        let (tests_schema_miss, _) = PrecomputedKeyData::load_or_build_for_tree(
            records.path(),
            root,
            &tree,
            &workspace,
            &idx,
            Some(&rust_inputs),
        )
        .unwrap();
        assert!(!tests_schema_miss.contains("cached-marker-crate"));
        assert_eq!(tests_schema_miss, tests_cold);

        // Tree OID mismatch inside the file must fail-open to recompute.
        persisted.schema_version = TREE_KEY_INDEX_SCHEMA_VERSION;
        persisted.tree = "0".repeat(40);
        std::fs::write(&index_file, serde_json::to_vec(&persisted).unwrap()).unwrap();
        let (tests_tree_miss, _) = PrecomputedKeyData::load_or_build_for_tree(
            records.path(),
            root,
            &tree,
            &workspace,
            &idx,
            Some(&rust_inputs),
        )
        .unwrap();
        assert!(!tests_tree_miss.contains("cached-marker-crate"));
        assert_eq!(tests_tree_miss, tests_cold);
    }

    #[test]
    fn tree_key_index_recovers_from_corruption_and_prunes_to_eight_trees() {
        let (dir, workspace, _, tree, idx) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, None);
        let records = tempfile::tempdir().unwrap();

        let (tests_cold, _) = PrecomputedKeyData::load_or_build_for_tree(
            records.path(),
            root,
            &tree,
            &workspace,
            &idx,
            Some(&rust_inputs),
        )
        .unwrap();
        let index_file = tree_key_index_path(records.path(), &tree);

        // Corrupt JSON must fail-open to recompute (never crash).
        std::fs::write(&index_file, "{not-valid-json").unwrap();
        let (tests_corrupt_miss, _) = PrecomputedKeyData::load_or_build_for_tree(
            records.path(),
            root,
            &tree,
            &workspace,
            &idx,
            Some(&rust_inputs),
        )
        .unwrap();
        assert_eq!(tests_corrupt_miss, tests_cold);

        // Pruning: populate 10 fake tree entries and ensure writing a new tree prunes to 8.
        let index_dir = tree_key_index_dir(records.path());
        for i in 0..10_u8 {
            let fake_tree = format!("{i:02x}{}", "a".repeat(38));
            std::fs::write(index_dir.join(format!("{fake_tree}.json")), "{}").unwrap();
        }
        std::fs::remove_file(&index_file).unwrap();
        let _ = PrecomputedKeyData::load_or_build_for_tree(
            records.path(),
            root,
            &tree,
            &workspace,
            &idx,
            Some(&rust_inputs),
        )
        .unwrap();
        let remaining: Vec<PathBuf> = std::fs::read_dir(&index_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
            .collect();
        assert_eq!(remaining.len(), TREE_KEY_INDEX_MAX_ENTRIES);
        assert!(index_file.is_file());
    }

    /// Creates a minimal workspace with a multi-binary `xtask` crate (`bin/xtask`,
    /// `tests/it_gate/main.rs`, `tests/it_release/main.rs`, and shared
    /// `tests/common/mod.rs`) plus a single-integration-binary `lib-a` crate.
    fn make_multi_binary_fixture_repo() -> (
        tempfile::TempDir,
        WorkspaceMembers,
        String,
        String,
        GitTreeIndex,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        write(
            root,
            "Cargo.toml",
            r#"[workspace]
resolver = "2"
members = ["xtask", "crates/lib-a"]
"#,
        );
        write(
            root,
            "xtask/Cargo.toml",
            r#"[package]
name = "xtask"
version = "0.1.0"
edition = "2021"
"#,
        );
        write(root, "xtask/src/main.rs", "fn main() {}\n");
        write(
            root,
            "xtask/tests/common/mod.rs",
            "pub fn helper() -> u32 { 1 }\n",
        );
        write(
            root,
            "xtask/tests/it_gate/main.rs",
            "#[path = \"../common/mod.rs\"] mod common;\nconst GATE_DOC: &str = \"GATE_ONLY.md\";\n#[test] fn gate_ok() { assert_eq!(common::helper(), 1); }\n",
        );
        write(
            root,
            "xtask/tests/it_release/main.rs",
            "#[path = \"../common/mod.rs\"] mod common;\n#[test] fn release_ok() { assert_eq!(common::helper(), 1); }\n",
        );

        write(
            root,
            "crates/lib-a/Cargo.toml",
            r#"[package]
name = "lib-a"
version = "0.1.0"
edition = "2021"
"#,
        );
        write(
            root,
            "crates/lib-a/src/lib.rs",
            "pub fn val() -> u32 { 1 }\n",
        );
        write(
            root,
            "crates/lib-a/tests/it.rs",
            "#[test] fn single_it() { assert_eq!(lib_a::val(), 1); }\n",
        );
        write(root, "GATE_ONLY.md", "# gate doc v1\n");
        write(root, "quarantine.toml", "# empty\n");
        write(root, "ci/known-failures.toml", "# empty\n");

        init_and_commit(root);
        let head = git::line(root, &["rev-parse", "HEAD"]).unwrap();
        let tree = git::line(root, &["rev-parse", "HEAD^{tree}"]).unwrap();
        let index = GitTreeIndex::from_git(root, &tree).unwrap();
        let workspace = WorkspaceMembers::read(OsStr::new("cargo"), root).unwrap();
        (dir, workspace, head, tree, index)
    }

    fn write_multi_binary_dep_info(
        root: &Path,
        include_xtask_bin: bool,
        include_it_gate: bool,
        include_it_release: bool,
    ) -> RustInputs {
        let canonical = std::fs::canonicalize(root).unwrap();
        let target = canonical.join("target");
        let _ = std::fs::remove_dir_all(&target);
        let deps = target.join("debug/deps");
        std::fs::create_dir_all(&deps).unwrap();

        if include_xtask_bin {
            std::fs::write(
                deps.join("xtask-0001.d"),
                format!("xtask: {}\n", canonical.join("xtask/src/main.rs").display()),
            )
            .unwrap();
        }
        if include_it_gate {
            std::fs::write(
                deps.join("it_gate-0002.d"),
                format!(
                    "it_gate: {} {}\n",
                    canonical.join("xtask/tests/it_gate/main.rs").display(),
                    canonical.join("xtask/tests/common/mod.rs").display()
                ),
            )
            .unwrap();
        }
        if include_it_release {
            std::fs::write(
                deps.join("it_release-0003.d"),
                format!(
                    "it_release: {} {}\n",
                    canonical.join("xtask/tests/it_release/main.rs").display(),
                    canonical.join("xtask/tests/common/mod.rs").display()
                ),
            )
            .unwrap();
        }
        std::fs::write(
            deps.join("lib_a-0004.d"),
            format!(
                "lib_a: {}\n",
                canonical.join("crates/lib-a/src/lib.rs").display()
            ),
        )
        .unwrap();
        std::fs::write(
            deps.join("it-0005.d"),
            format!(
                "it: {}\n",
                canonical.join("crates/lib-a/tests/it.rs").display()
            ),
        )
        .unwrap();

        let members = WorkspaceMembers::read(OsStr::new("cargo"), &canonical).unwrap();
        super::super::evidence::rust_inputs(&canonical, OsStr::new("cargo"), &target, &members)
            .unwrap()
    }

    fn binary_rust_spec(
        krate: &str,
        binary: Option<&str>,
        suite: SubblockSuite,
        t3: bool,
    ) -> SubblockSpec {
        let kind = if t3 {
            SubblockKind::T3Nextest {
                krate: krate.to_owned(),
                binary: binary.map(str::to_owned),
            }
        } else {
            SubblockKind::Nextest {
                krate: krate.to_owned(),
                binary: binary.map(str::to_owned),
            }
        };
        SubblockSpec {
            step: if t3 {
                "t3-run".to_owned()
            } else {
                "t2-suite".to_owned()
            },
            kind,
            suite,
            layer: Layer::Merge,
            nextest_profile: Some(if t3 { "t3" } else { "t2" }.to_owned()),
            cargo_profile: Some("test".to_owned()),
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        }
    }

    #[test]
    fn per_binary_subblock_ids_and_slugs_are_canonical_and_collision_free() {
        let gate_nextest = binary_rust_spec("xtask", Some("it_gate"), SubblockSuite::T2, false);
        let bin_nextest = binary_rust_spec("xtask", Some("bin/xtask"), SubblockSuite::T2, false);
        let gate_t3 = binary_rust_spec("xtask", Some("it_gate"), SubblockSuite::T3, true);
        assert_eq!(
            gate_nextest.kind.subblock_id().unwrap().as_str(),
            "nextest:xtask::it_gate"
        );
        assert_eq!(
            gate_t3.kind.subblock_id().unwrap().as_str(),
            "t3-nextest:xtask::it_gate"
        );
        assert_eq!(
            bin_nextest.kind.subblock_id().unwrap().as_str(),
            "nextest:xtask::bin/xtask"
        );
        let lib_slug = SubblockId::parse("nextest:lib-a::lib/crate")
            .unwrap()
            .slug();
        assert_ne!(
            lib_slug,
            SubblockId::parse("nextest:lib-a::lib").unwrap().slug()
        );
    }

    #[test]
    fn per_binary_subblock_keys_isolate_integration_binaries_and_literals() {
        let (dir, workspace, head1, tree1, idx1) = make_multi_binary_fixture_repo();
        let root = dir.path();

        assert_eq!(
            crate_split_binaries(&workspace, "xtask"),
            Some(vec![
                "bin/xtask".to_owned(),
                "it_gate".to_owned(),
                "it_release".to_owned(),
            ])
        );
        assert_eq!(crate_split_binaries(&workspace, "lib-a"), None);

        let gate_nextest = binary_rust_spec("xtask", Some("it_gate"), SubblockSuite::T2, false);
        let release_nextest =
            binary_rust_spec("xtask", Some("it_release"), SubblockSuite::T2, false);
        let bin_nextest = binary_rust_spec("xtask", Some("bin/xtask"), SubblockSuite::T2, false);
        let gate_t3 = binary_rust_spec("xtask", Some("it_gate"), SubblockSuite::T3, true);
        let release_t3 = binary_rust_spec("xtask", Some("it_release"), SubblockSuite::T3, true);

        let rust_inputs = write_multi_binary_dep_info(root, true, true, true);
        let empty = BTreeSet::new();
        let ctx1 = make_ctx(
            root,
            &head1,
            &tree1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );

        let k_gate_1 = compute_subblock_key_detailed(&ctx1, &gate_nextest).unwrap();
        let k_rel_1 = compute_subblock_key_detailed(&ctx1, &release_nextest).unwrap();
        let k_bin_1 = compute_subblock_key_detailed(&ctx1, &bin_nextest).unwrap();
        let k_gate_t3_1 = compute_subblock_key_detailed(&ctx1, &gate_t3).unwrap();
        let k_rel_t3_1 = compute_subblock_key_detailed(&ctx1, &release_t3).unwrap();
        assert!(!k_gate_1.pinned_to_tree && !k_rel_1.pinned_to_tree && !k_bin_1.pinned_to_tree);

        // Editing `xtask/tests/it_gate/...` invalidates ONLY `xtask::it_gate`.
        write(
            root,
            "xtask/tests/it_gate/main.rs",
            "#[path = \"../common/mod.rs\"] mod common;\nconst GATE_DOC: &str = \"GATE_ONLY.md\";\n#[test] fn gate_ok() { assert_eq!(common::helper(), 1); /* edited */ }\n",
        );
        let (head2, tree2, idx2) = commit_all(root, "edit it_gate only");
        let ctx2 = SubblockKeyContext {
            head: &head2,
            tree: &tree2,
            tree_index: &idx2,
            ..ctx1
        };
        assert_ne!(
            k_gate_1.content_key,
            compute_subblock_key(&ctx2, &gate_nextest).unwrap()
        );
        assert_ne!(
            k_gate_t3_1.content_key,
            compute_subblock_key(&ctx2, &gate_t3).unwrap()
        );
        assert_eq!(
            k_rel_1.content_key,
            compute_subblock_key(&ctx2, &release_nextest).unwrap()
        );
        assert_eq!(
            k_rel_t3_1.content_key,
            compute_subblock_key(&ctx2, &release_t3).unwrap()
        );
        assert_eq!(
            k_bin_1.content_key,
            compute_subblock_key(&ctx2, &bin_nextest).unwrap()
        );

        // Unowned literal read only by `it_gate` invalidates ONLY `it_gate`.
        let k_gate_2 = compute_subblock_key(&ctx2, &gate_nextest).unwrap();
        write(root, "GATE_ONLY.md", "# gate doc v2\n");
        let (head3, tree3, idx3) = commit_all(root, "edit GATE_ONLY.md");
        let ctx3 = SubblockKeyContext {
            head: &head3,
            tree: &tree3,
            tree_index: &idx3,
            ..ctx2
        };
        assert_ne!(
            k_gate_2,
            compute_subblock_key(&ctx3, &gate_nextest).unwrap()
        );
        assert_eq!(
            k_rel_1.content_key,
            compute_subblock_key(&ctx3, &release_nextest).unwrap()
        );
    }

    #[test]
    fn per_binary_subblock_keys_invalidate_on_shared_src_and_fail_closed_on_missing_dep_info() {
        let (dir, workspace, head1, tree1, idx1) = make_multi_binary_fixture_repo();
        let root = dir.path();
        let gate_nextest = binary_rust_spec("xtask", Some("it_gate"), SubblockSuite::T2, false);
        let release_nextest =
            binary_rust_spec("xtask", Some("it_release"), SubblockSuite::T2, false);
        let bin_nextest = binary_rust_spec("xtask", Some("bin/xtask"), SubblockSuite::T2, false);
        let rust_inputs = write_multi_binary_dep_info(root, true, true, true);
        let empty = BTreeSet::new();
        let ctx1 = make_ctx(
            root,
            &head1,
            &tree1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );

        let k_gate_1 = compute_subblock_key(&ctx1, &gate_nextest).unwrap();
        let k_rel_1 = compute_subblock_key(&ctx1, &release_nextest).unwrap();
        let k_bin_1 = compute_subblock_key(&ctx1, &bin_nextest).unwrap();

        // Shared `xtask/tests/common/mod.rs` invalidates BOTH integration binaries, not `bin/xtask`.
        write(
            root,
            "xtask/tests/common/mod.rs",
            "pub fn helper() -> u32 { 2 }\n",
        );
        let (head2, tree2, idx2) = commit_all(root, "edit shared tests/common");
        let ctx2 = SubblockKeyContext {
            head: &head2,
            tree: &tree2,
            tree_index: &idx2,
            ..ctx1
        };
        let k_gate_2 = compute_subblock_key(&ctx2, &gate_nextest).unwrap();
        let k_rel_2 = compute_subblock_key(&ctx2, &release_nextest).unwrap();
        assert_ne!(k_gate_1, k_gate_2);
        assert_ne!(k_rel_1, k_rel_2);
        assert_eq!(k_bin_1, compute_subblock_key(&ctx2, &bin_nextest).unwrap());

        // `xtask/src/main.rs` invalidates ALL binaries of `xtask`.
        write(root, "xtask/src/main.rs", "fn main() { let _ = 42; }\n");
        let (head3, tree3, idx3) = commit_all(root, "edit xtask src");
        let ctx3 = SubblockKeyContext {
            head: &head3,
            tree: &tree3,
            tree_index: &idx3,
            ..ctx2
        };
        assert_ne!(
            k_gate_2,
            compute_subblock_key(&ctx3, &gate_nextest).unwrap()
        );
        assert_ne!(
            k_rel_2,
            compute_subblock_key(&ctx3, &release_nextest).unwrap()
        );
        assert_ne!(k_bin_1, compute_subblock_key(&ctx3, &bin_nextest).unwrap());

        // Missing dep-info for `it_release` fails closed ONLY for `it_release`.
        let partial_inputs = write_multi_binary_dep_info(root, true, true, false);
        let ctx_partial = SubblockKeyContext {
            rust_inputs: Some(&partial_inputs),
            ..ctx3
        };
        assert!(
            !compute_subblock_key_detailed(&ctx_partial, &gate_nextest)
                .unwrap()
                .pinned_to_tree
        );
        assert!(
            !compute_subblock_key_detailed(&ctx_partial, &bin_nextest)
                .unwrap()
                .pinned_to_tree
        );
        assert!(
            compute_subblock_key_detailed(&ctx_partial, &release_nextest)
                .unwrap()
                .pinned_to_tree
        );

        // Missing dep-info for `bin/xtask` fails closed for ALL binaries.
        let no_bin_inputs = write_multi_binary_dep_info(root, false, true, true);
        let ctx_no_bin = SubblockKeyContext {
            rust_inputs: Some(&no_bin_inputs),
            ..ctx3
        };
        for spec in [&gate_nextest, &release_nextest, &bin_nextest] {
            assert!(
                compute_subblock_key_detailed(&ctx_no_bin, spec)
                    .unwrap()
                    .pinned_to_tree
            );
        }
    }

    #[test]
    fn website_playwright_key_separates_docs_site_prebuilt_without_perturbing_other_runners() {
        let (dir, workspace, head1, tree1, idx1) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, None);
        let empty = BTreeSet::new();
        let ctx = make_ctx(
            root,
            &head1,
            &tree1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );

        let website_base = SubblockSpec {
            step: "t2-suite".to_owned(),
            kind: SubblockKind::Playwright {
                package: Some("website".to_owned()),
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: Some("t2".to_owned()),
            cargo_profile: Some("test".to_owned()),
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: Some("1".to_owned()),
            docs_links_separate: Some("1".to_owned()),
            docs_site_prebuilt: None,
        };
        let website_prebuilt_false = website_base.clone().with_docs_site_prebuilt(Some(false));
        let website_prebuilt_true = website_base.clone().with_docs_site_prebuilt(Some(true));

        let k_false = compute_subblock_key(&ctx, &website_prebuilt_false).unwrap();
        let k_true = compute_subblock_key(&ctx, &website_prebuilt_true).unwrap();
        let k_none = compute_subblock_key(&ctx, &website_base).unwrap();
        assert_ne!(
            k_false, k_true,
            "playwright:website key must separate docs_site_prebuilt=false from true"
        );
        assert_ne!(k_false, k_none);
        assert_ne!(k_true, k_none);

        // Non-website Playwright, Vitest, and Nextest must ignore with_docs_site_prebuilt.
        let other_pw = SubblockSpec {
            kind: SubblockKind::Playwright {
                package: Some("packages/ts-pkg".to_owned()),
            },
            ..website_base.clone()
        };
        assert_eq!(
            compute_subblock_key(&ctx, &other_pw.clone().with_docs_site_prebuilt(Some(false)))
                .unwrap(),
            compute_subblock_key(&ctx, &other_pw.clone().with_docs_site_prebuilt(Some(true)))
                .unwrap(),
            "non-website Playwright key must not depend on docs_site_prebuilt"
        );

        let vitest_spec = SubblockSpec {
            kind: SubblockKind::Vitest {
                package: Some("packages/ts-pkg".to_owned()),
            },
            ..website_base.clone()
        };
        assert_eq!(
            compute_subblock_key(
                &ctx,
                &vitest_spec.clone().with_docs_site_prebuilt(Some(false))
            )
            .unwrap(),
            compute_subblock_key(
                &ctx,
                &vitest_spec.clone().with_docs_site_prebuilt(Some(true))
            )
            .unwrap(),
            "Vitest key must not depend on docs_site_prebuilt"
        );

        let nextest_spec = base_rust_spec("app-b", SubblockSuite::T2);
        assert_eq!(
            compute_subblock_key(
                &ctx,
                &nextest_spec.clone().with_docs_site_prebuilt(Some(false))
            )
            .unwrap(),
            compute_subblock_key(
                &ctx,
                &nextest_spec.clone().with_docs_site_prebuilt(Some(true))
            )
            .unwrap(),
            "Nextest key must not depend on docs_site_prebuilt"
        );
    }

    #[test]
    fn dual_manifest_pytest_key_matches_prefixed_and_unprefixed_package_names() {
        let (dir, _ws, _head, _tree, _idx) = make_fixture_repo();
        let root = dir.path();
        write(
            root,
            "pnpm-workspace.yaml",
            "packages:\n  - 'packages/*'\n  - 'adapters/dual'\n",
        );
        write(
            root,
            "adapters/dual/package.json",
            r#"{"name":"@fixture/dual","version":"0.0.0"}"#,
        );
        write(
            root,
            "pyproject.toml",
            "[tool.uv.workspace]\nmembers = [\"packages/py-pkg\", \"adapters/dual\"]\n",
        );
        write(
            root,
            "adapters/dual/pyproject.toml",
            "[project]\nname = \"fixture-dual\"\nversion = \"0.1.0\"\ndependencies = [\"py-pkg\"]\n",
        );
        let (head2, tree2, idx2) = commit_all(root, "add dual-manifest package");
        let workspace = WorkspaceMembers::read(OsStr::new("cargo"), root).unwrap();
        let rust_inputs = write_complete_dep_info(root, None);
        let empty = BTreeSet::new();
        let ctx = make_ctx(
            root,
            &head2,
            &tree2,
            &idx2,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );

        let bare = SubblockSpec {
            step: "t2-suite".to_owned(),
            kind: SubblockKind::Pytest {
                package: Some("adapters/dual".to_owned()),
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: Some("t2".to_owned()),
            cargo_profile: Some("test".to_owned()),
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        };
        let prefixed = SubblockSpec {
            kind: SubblockKind::Pytest {
                package: Some("pytest:adapters/dual".to_owned()),
            },
            ..bare.clone()
        };
        assert_eq!(
            compute_subblock_key(&ctx, &bare).unwrap(),
            compute_subblock_key(&ctx, &prefixed).unwrap(),
            "dual-manifest pytest key must match whether caller passes bare or pytest:-prefixed package"
        );
    }

    #[test]
    fn playwright_website_skips_docs_site_build_walk_when_not_prebuilt() {
        let (dir, workspace, head1, tree1, idx1) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, None);
        let empty = BTreeSet::new();

        write(root, "target/docs-site/build/index.html", "<h1>v1</h1>");
        let ctx = make_ctx(
            root,
            &head1,
            &tree1,
            &idx1,
            &workspace,
            Some(&rust_inputs),
            &empty,
        );
        let base = SubblockSpec {
            step: "t2-suite".to_owned(),
            kind: SubblockKind::Playwright {
                package: Some("website".to_owned()),
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: Some("t2".to_owned()),
            cargo_profile: Some("test".to_owned()),
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: Some("1".to_owned()),
            docs_links_separate: Some("1".to_owned()),
            docs_site_prebuilt: None,
        };
        let prebuilt_false = base.clone().with_docs_site_prebuilt(Some(false));
        let prebuilt_true = base.clone().with_docs_site_prebuilt(Some(true));

        let k_false_v1 = compute_subblock_key(&ctx, &prebuilt_false).unwrap();
        let k_true_v1 = compute_subblock_key(&ctx, &prebuilt_true).unwrap();

        write(root, "target/docs-site/build/index.html", "<h1>v2</h1>");
        let k_false_v2 = compute_subblock_key(&ctx, &prebuilt_false).unwrap();
        let k_true_v2 = compute_subblock_key(&ctx, &prebuilt_true).unwrap();
        assert_eq!(
            k_false_v1, k_false_v2,
            "docs_site_prebuilt=false must not walk target/docs-site/build"
        );
        assert_ne!(
            k_true_v1, k_true_v2,
            "docs_site_prebuilt=true must still hash target/docs-site/build"
        );
    }

    #[test]
    fn playwright_website_not_prebuilt_hashes_docs_xtask_readmes_and_manifest() {
        let (dir, workspace, _, _, _) = make_fixture_repo();
        let root = dir.path();
        let rust_inputs = write_complete_dep_info(root, None);
        let empty = BTreeSet::new();

        write(root, "docs/guide.md", "# v1\n");
        write(root, "xtask/src/docs_site.rs", "pub fn render() {}\n");
        write(root, "xtask/tests/unit.rs", "#[test] fn t() {}\n");
        write(root, "packages/py-pkg/README.md", "# py v1\n");
        write(root, "target/docs-samples/manifest.json", r#"{"v":1}"#);
        let snap1 = commit_all(root, "seed docs site build inputs");

        let base_spec = SubblockSpec {
            step: "t2-suite".to_owned(),
            kind: SubblockKind::Playwright {
                package: Some("website".to_owned()),
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: Some("t2".to_owned()),
            cargo_profile: Some("test".to_owned()),
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: Some("1".to_owned()),
            docs_links_separate: Some("1".to_owned()),
            docs_site_prebuilt: None,
        };
        let prebuilt_false = base_spec.clone().with_docs_site_prebuilt(Some(false));
        let prebuilt_true = base_spec.with_docs_site_prebuilt(Some(true));

        let key_at = |snap: &(String, String, GitTreeIndex), spec: &SubblockSpec| {
            let mut ctx = make_ctx(
                root,
                &snap.0,
                &snap.1,
                &snap.2,
                &workspace,
                Some(&rust_inputs),
                &empty,
            );
            ctx.docs_samples_manifest_digest = None;
            compute_subblock_key(&ctx, spec).unwrap()
        };

        let k_false_v1 = key_at(&snap1, &prebuilt_false);
        let k_true_v1 = key_at(&snap1, &prebuilt_true);

        // 1. Editing `docs/` invalidates `docs_site_prebuilt=false` without perturbing `prebuilt=true`.
        write(root, "docs/guide.md", "# v2\n");
        let snap_docs = commit_all(root, "edit docs");
        let k_docs = key_at(&snap_docs, &prebuilt_false);
        assert_ne!(
            k_false_v1, k_docs,
            "docs/ edit must invalidate playwright:website when docs_site_prebuilt=false"
        );
        assert_eq!(
            k_true_v1,
            key_at(&snap_docs, &prebuilt_true),
            "docs/ edit must not perturb playwright:website when docs_site_prebuilt=true (uses built dir)"
        );

        // 2. Editing `xtask/src/` invalidates `docs_site_prebuilt=false`, while `xtask/tests/` does not.
        write(root, "xtask/tests/unit.rs", "#[test] fn t2() {}\n");
        let snap_xtest = commit_all(root, "edit xtask test");
        assert_eq!(
            k_docs,
            key_at(&snap_xtest, &prebuilt_false),
            "xtask/tests/ edit should not invalidate playwright:website when docs_site_prebuilt=false"
        );
        write(
            root,
            "xtask/src/docs_site.rs",
            "pub fn render() { let _ = 1; }\n",
        );
        let snap_xsrc = commit_all(root, "edit xtask src");
        let k_xsrc = key_at(&snap_xsrc, &prebuilt_false);
        assert_ne!(
            k_docs, k_xsrc,
            "xtask/src/ edit must invalidate playwright:website when docs_site_prebuilt=false"
        );

        // 3. Editing an owned Python package README (`Job::Docs` input) invalidates `docs_site_prebuilt=false`.
        write(root, "packages/py-pkg/README.md", "# py v2\n");
        let snap_readme = commit_all(root, "edit py README");
        let k_readme = key_at(&snap_readme, &prebuilt_false);
        assert_ne!(
            k_xsrc, k_readme,
            "owned Python SDK README.md edit must invalidate playwright:website when docs_site_prebuilt=false"
        );

        // 4. Editing `target/docs-samples/manifest.json` invalidates `docs_site_prebuilt=false`.
        write(root, "target/docs-samples/manifest.json", r#"{"v":2}"#);
        assert_ne!(
            k_readme,
            key_at(&snap_readme, &prebuilt_false),
            "target/docs-samples/manifest.json edit must invalidate playwright:website when docs_site_prebuilt=false"
        );
    }

    #[test]
    fn smoke_key_hashes_dual_manifest_python_conftest_unowned_and_v2_tag() {
        let (dir, _ws, _head, _tree, _idx) = make_fixture_repo();
        let root = dir.path();
        write(
            root,
            "pnpm-workspace.yaml",
            "packages:\n  - 'packages/*'\n  - 'adapters/dual'\n",
        );
        write(
            root,
            "adapters/dual/package.json",
            r#"{"name":"@fixture/dual","version":"0.1.0"}"#,
        );
        write(
            root,
            "pyproject.toml",
            "[tool.uv.workspace]\nmembers = [\"packages/py-pkg\", \"adapters/dual\"]\n",
        );
        write(
            root,
            "adapters/dual/pyproject.toml",
            "[project]\nname = \"fixture-dual\"\nversion = \"0.1.0\"\n",
        );
        write(root, "adapters/conftest.py", "PARENT_CONFTEST = 1\n");
        write(root, "adapters/dual/test_dual.py", "def test_a(): pass\n");
        write(
            root,
            "tests/journeys/test_j081.py",
            "def test_j081(): assert True\n",
        );
        let (h1, t1, idx1) = commit_all(root, "add dual manifest conftest and unowned journey");
        let workspace = WorkspaceMembers::read(std::ffi::OsStr::new("cargo"), root).unwrap();
        let empty = BTreeSet::new();

        let smoke_dual = SubblockSpec {
            step: "smoke-journeys".to_owned(),
            kind: SubblockKind::Smoke {
                runner: Runner::Pytest,
                selection_lines: vec!["pytest\tadapters/dual/test_dual.py".to_owned()],
                owning_members: BTreeSet::from(["adapters/dual".to_owned()]),
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: None,
            cargo_profile: None,
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        };
        let smoke_unowned = SubblockSpec {
            kind: SubblockKind::Smoke {
                runner: Runner::Pytest,
                selection_lines: vec!["pytest\t-m".to_owned()],
                owning_members: BTreeSet::from([crate::affected::UNOWNED.to_owned()]),
            },
            ..smoke_dual.clone()
        };

        let ctx1 = make_ctx(root, &h1, &t1, &idx1, &workspace, None, &empty);
        let k_dual_1 = compute_subblock_key(&ctx1, &smoke_dual).unwrap();
        let k_unowned_1 = compute_subblock_key(&ctx1, &smoke_unowned).unwrap();

        write(root, "adapters/conftest.py", "PARENT_CONFTEST = 2\n");
        let (h2, t2, idx2) = commit_all(root, "edit parent conftest");
        let ctx2 = make_ctx(root, &h2, &t2, &idx2, &workspace, None, &empty);
        assert_ne!(
            k_dual_1,
            compute_subblock_key(&ctx2, &smoke_dual).unwrap(),
            "smoke:pytest on dual-manifest member must hash ancestor conftest.py"
        );

        write(
            root,
            "tests/journeys/test_j081.py",
            "def test_j081(): assert 1 == 1\n",
        );
        let (h3, t3, idx3) = commit_all(root, "edit unowned test_j081.py");
        let ctx3 = make_ctx(root, &h3, &t3, &idx3, &workspace, None, &empty);
        assert_ne!(
            k_unowned_1,
            compute_subblock_key(&ctx3, &smoke_unowned).unwrap(),
            "smoke:pytest with :unowned must invalidate when unowned journey file changes"
        );
    }

    #[test]
    fn stress_unowned_sentinel_hashes_unowned_test_trees() {
        let (dir, workspace, _head, _tree, _idx) = make_fixture_repo();
        let root = dir.path();
        write(root, "tests/unowned_case.test.ts", "export const v = 1;\n");
        let (h1, t1, idx1) = commit_all(root, "add unowned ts test");
        let empty = BTreeSet::new();

        let stress_unowned = SubblockSpec {
            step: "stress".to_owned(),
            kind: SubblockKind::Stress {
                tier: StressTier::T2,
                runner: Runner::Vitest,
                member: crate::affected::UNOWNED.to_owned(),
                selected_tests: vec![(3, "tests/unowned_case.test.ts > case".to_owned())],
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: Some("ci".to_owned()),
            cargo_profile: Some("test".to_owned()),
            vitest_t2_tags_filter: None,
            pytest_t2_attached: true,
            mcp_conformance_t2: true,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        };
        assert_eq!(
            stress_unowned.kind.subblock_id().unwrap().as_str(),
            "stress:t2:vitest::unowned"
        );

        let ctx1 = make_ctx(root, &h1, &t1, &idx1, &workspace, None, &empty);
        let k1 = compute_subblock_key(&ctx1, &stress_unowned).unwrap();

        write(root, "tests/unowned_case.test.ts", "export const v = 2;\n");
        let (h2, t2, idx2) = commit_all(root, "edit unowned ts test");
        let ctx2 = make_ctx(root, &h2, &t2, &idx2, &workspace, None, &empty);
        let k2 = compute_subblock_key(&ctx2, &stress_unowned).unwrap();
        assert_ne!(
            k1, k2,
            "stress:t2:vitest::unowned must invalidate when an unowned test file changes"
        );
    }

    fn vitest_harness_test_spec() -> SubblockSpec {
        SubblockSpec {
            step: "t2-suite".to_owned(),
            kind: SubblockKind::Vitest {
                package: Some("sdks/typescript/a".to_owned()),
            },
            suite: SubblockSuite::T2,
            layer: Layer::Merge,
            nextest_profile: Some("t2".to_owned()),
            cargo_profile: Some("test".to_owned()),
            vitest_t2_tags_filter: None,
            pytest_t2_attached: false,
            mcp_conformance_t2: false,
            docs_samples_expected_products: None,
            docs_axe_separate: None,
            docs_links_separate: None,
            docs_site_prebuilt: None,
        }
    }

    fn seed_expanded_harness_fixture_repo() -> (
        tempfile::TempDir,
        WorkspaceMembers,
        String,
        String,
        GitTreeIndex,
    ) {
        let (dir, workspace, _head, _tree, _idx) = make_fixture_repo();
        let root = dir.path();
        write(root, "ci/pre-merge.sh", "#!/usr/bin/env bash\n# v1\n");
        write(root, "xtask/src/junit.rs", "// junit v1\n");
        write(root, "xtask/src/gate/verdict.rs", "// verdict v1\n");
        write(root, "xtask/src/gate/dag_exec.rs", "// dag executor v1\n");
        write(
            root,
            "xtask/src/gate/dag_exec/suite.rs",
            "// dag executor suite v1\n",
        );
        write(root, "xtask/src/gate/t3_sched.rs", "// t3_sched v1\n");
        let (h1, t1, idx1) = commit_all(root, "seed expanded harness inputs");
        (dir, workspace, h1, t1, idx1)
    }

    #[test]
    fn every_gate_executor_is_a_runner_input() {
        let gate = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/gate");
        let mut checked_executor_dir = false;
        for entry in std::fs::read_dir(gate).unwrap() {
            let entry = entry.unwrap();
            let file_type = entry.file_type().unwrap();
            let name = entry.file_name().into_string().unwrap();
            if name.ends_with("_exec.rs") {
                let path = format!("xtask/src/gate/{name}");
                assert!(
                    XTASK_RUNNER_INPUTS.contains(&path.as_str()),
                    "{path} must invalidate cached verdicts when its execution changes"
                );
            } else if file_type.is_dir() {
                let root_file = format!("xtask/src/gate/{name}.rs");
                if name.ends_with("_exec") || XTASK_RUNNER_INPUTS.contains(&root_file.as_str()) {
                    let path = format!("xtask/src/gate/{name}");
                    assert!(
                        XTASK_RUNNER_INPUTS.contains(&path.as_str()),
                        "{path} must invalidate cached verdicts when any child module changes"
                    );
                    if name.ends_with("_exec") {
                        checked_executor_dir = true;
                    }
                }
            }
        }
        assert!(
            checked_executor_dir,
            "expected at least one directory-split gate executor (xtask/src/gate/dag_exec)"
        );
    }

    #[test]
    fn v2_content_key_domain_ignores_unrelated_t3_sched_edits() {
        assert_eq!(CONTENT_KEY_DOMAIN, b"goodfetch-subblock-v2\n");
        let (dir, workspace, h1, t1, idx1) = seed_expanded_harness_fixture_repo();
        let root = dir.path();
        let empty = BTreeSet::new();
        let spec = vitest_harness_test_spec();

        let ctx1 = make_ctx(root, &h1, &t1, &idx1, &workspace, None, &empty);
        let d1 = compute_subblock_key_detailed(&ctx1, &spec).unwrap();
        assert!(
            !d1.pinned_to_tree,
            "vitest sub-block must not be pinned to HEAD^{{tree}}"
        );
        let k1 = d1.content_key;

        // Editing unrelated T3 scheduler module must NOT churn sub-block keys.
        write(root, "xtask/src/gate/t3_sched.rs", "// t3_sched v2\n");
        let (h2, t2, idx2) = commit_all(root, "edit unrelated t3_sched");
        let ctx2 = make_ctx(root, &h2, &t2, &idx2, &workspace, None, &empty);
        assert_eq!(
            k1,
            compute_subblock_key(&ctx2, &spec).unwrap(),
            "unrelated t3_sched edit must not change sub-block key"
        );
    }

    #[rstest]
    #[case::pre_merge_sh("ci/pre-merge.sh", "#!/usr/bin/env bash\n# v2\n")]
    #[case::junit_rs("xtask/src/junit.rs", "// junit v2\n")]
    #[case::verdict_rs("xtask/src/gate/verdict.rs", "// verdict v2\n")]
    #[case::dag_exec_rs("xtask/src/gate/dag_exec.rs", "// dag executor v2\n")]
    #[case::dag_exec_submodule("xtask/src/gate/dag_exec/suite.rs", "// dag executor suite v2\n")]
    fn v2_content_key_invalidates_independently_on_registered_harness_input(
        #[case] path: &str,
        #[case] content: &str,
    ) {
        let (dir, workspace, h1, t1, idx1) = seed_expanded_harness_fixture_repo();
        let root = dir.path();
        let empty = BTreeSet::new();
        let spec = vitest_harness_test_spec();

        let ctx1 = make_ctx(root, &h1, &t1, &idx1, &workspace, None, &empty);
        let k1 = compute_subblock_key(&ctx1, &spec).unwrap();

        write(root, path, content);
        let (head_after, tree_after, index_after) = commit_all(root, &format!("edit {path}"));
        let ctx_after = make_ctx(
            root,
            &head_after,
            &tree_after,
            &index_after,
            &workspace,
            None,
            &empty,
        );
        let key_after = compute_subblock_key(&ctx_after, &spec).unwrap();
        assert_ne!(
            k1, key_after,
            "editing registered harness input {path} independently must invalidate sub-block key"
        );
    }
}
