//! Content-keyed signed docs-site Playwright accessibility sweep ledger
//! (ADR 0135, ADR 0073; spec `#4339` / `#4340` / `#4341`, owner decision `P9`).
//!
//! Splits the deterministic Docusaurus build out of Playwright setup into its
//! own gate step (`docs-site-build`) and keys Playwright `axe` accessibility
//! sweeps (`docs-site-axe`) at both whole-site (`site`) and per-page (`page`)
//! granularity over `target/docs-site/build/` and all accessibility audit
//! inputs (Playwright/Chromium/`axe-core`/`@axe-core/playwright` versions,
//! `AXE_TAGS`, active axe exception definitions, and the docs-site
//! accessibility test harness and helpers).
//!
//! Every entry in `docs-axe.tsv` is HMAC-SHA256 signed with the host's gate
//! key, bound to the host fingerprint, and expires after [`MAX_AGE`]. Recording
//! fails closed unless Playwright's JUnit XML positively proves every targeted
//! page passed `axe` in both `light` and `dark` themes (plus all 32 shards on
//! full sweeps) with zero failed or skipped shards, `--observe-t2`/waived mode
//! is off, and no docs-site accessibility test is quarantined. Forced full
//! gates (`GOODFETCH_GATE_FULL=1`), `T3` (`Form::All`), and Release-suite runs
//! always bypass cached verdicts.
//!
//! Size: single cohesive owner for the signed `docs-axe.tsv` ledger format,
//! fail-closed cache policy, dual-theme JUnit proof verification, incremental
//! sweep planning, and full-sitemap coverage verification (with HTML/CSS/JS
//! asset digestion split out to `docs_axe_deps`).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use sha2::{Digest as _, Sha256};

use super::docs_axe_deps;
pub(crate) use super::docs_axe_deps::{PageAuditKey, canonical_page_id, is_valid_page_id};
use super::plan::{Layer, past_max_age};
use super::runs::{Key, signed_line};
use super::steps::Form;
use crate::junit::{self, Ending};
use crate::output;
use crate::quarantine;
use crate::runners::Runner;

/// Number of `axe` shards per theme in `website/tests/pages.spec.ts`.
pub(crate) const AXE_SHARDS: usize = 16;

/// Color themes audited by `website/tests/pages.spec.ts`.
pub(crate) const THEMES: [&str; 2] = ["light", "dark"];

/// Default built docs-site output directory relative to the workspace root.
pub(crate) const DEFAULT_BUILD_DIR: &str = "target/docs-site/build";

/// Prefix used when serializing a content key into the optional 7th field of
/// `<head>.tsv` records for `Step::DocsSiteAxe`.
pub(crate) const CONTENT_KEY_PREFIX: &str = "content:";

/// Shared signed content-keyed ledger file inside the gate records directory.
const LEDGER_FILE: &str = "docs-axe.tsv";

/// HMAC-SHA256 signing domain for `docs-axe.tsv` lines.
const LEDGER_DOMAIN: &str = "docs-axe-v1";

/// Domain separator for whole-site content key hashing.
const CONTENT_KEY_DOMAIN: &[u8] = b"goodfetch-docs-axe-site-v1\n";

/// Kind tag for whole-site accessibility entries in `docs-axe.tsv`.
const SITE_KIND: &str = "site";

/// Kind tag for per-page accessibility entries in `docs-axe.tsv` (`N4`, `#4341`).
const PAGE_KIND: &str = "page";

/// Structured stdout marker emitted by `website/tests/pages.spec.ts` into
/// Playwright's JUnit `<system-out>` after each page passes `axe` in a theme:
/// `goodfetch-docs-axe-pass\t<light|dark>\t<canonical_page_id>`.
pub(crate) const PAGE_PASS_MARKER: &str = "goodfetch-docs-axe-pass";

/// Workspace files that pin Playwright, Chromium, `axe-core`, and
/// `@axe-core/playwright` versions, axe tags, or the docs-site accessibility
/// harness and helper modules.
const AUDIT_INPUT_FILES: [&str; 11] = [
    "pnpm-workspace.yaml",
    "test-support/typescript/package.json",
    "ci/visual/image.toml",
    concat!(crate::products::collie_folder!(), "/src/pins.json"),
    "test-support/typescript/src/accessibility.ts",
    "test-support/typescript/src/playwright.ts",
    "website/tests/pages.spec.ts",
    "website/tests/pages-axe.spec.ts",
    "website/tests/sitemap-sweep.ts",
    "website/tests/site.ts",
    "playwright.config.ts",
];

/// Candidate paths for active axe exception definitions. Every path is hashed
/// (its bytes when present, `"absent"` when missing) so adding, modifying, or
/// removing an exception definition always changes the content key.
const AXE_EXCEPTION_FILES: [&str; 5] = [
    "axe-exceptions.toml",
    "ci/axe-exceptions.toml",
    "website/axe-exceptions.toml",
    "test-support/typescript/src/axe-exceptions.ts",
    "test-support/typescript/src/axe-exceptions.json",
];

/// Lockfile package names whose resolved entries in `pnpm-lock.yaml` govern
/// Playwright, Chromium, `axe-core`, or `@axe-core/playwright`.
const LOCKFILE_AUDIT_PACKAGES: [&str; 5] = [
    "playwright",
    "playwright-core",
    "@playwright/test",
    "axe-core",
    "@axe-core/playwright",
];

/// A single signed whole-site accessibility pass recorded in `docs-axe.tsv`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SiteEntry {
    pub(crate) content_key: String,
    pub(crate) host: String,
    pub(crate) origin: String,
    pub(crate) tree: String,
    pub(crate) at: u64,
    pub(crate) by: Layer,
}

/// A single signed per-page accessibility pass (covering both `light` and
/// `dark` themes) recorded in `docs-axe.tsv` (`N4`, `#4341`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageEntry {
    pub(crate) page_id: String,
    pub(crate) audit_key: String,
    pub(crate) host: String,
    pub(crate) origin: String,
    pub(crate) tree: String,
    pub(crate) at: u64,
    pub(crate) by: Layer,
}

/// A signed entry in `docs-axe.tsv` (`site` whole-site or `page` per-page).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LedgerEntry {
    Site(SiteEntry),
    Page(PageEntry),
}

/// Planned per-page accessibility sweep over `build_dir/sitemap.xml` (`N4`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageSweepPlan {
    pub(crate) content_key: String,
    pub(crate) seed: u32,
    pub(crate) page_keys: BTreeMap<String, PageAuditKey>,
    pub(crate) reused: BTreeMap<String, PageEntry>,
    pub(crate) missing: Vec<PageAuditKey>,
    pub(crate) site_hit: Option<SiteEntry>,
    pub(crate) reason: String,
}

impl PageSweepPlan {
    /// Whether every `next` page is covered by valid, unexpired, same-host
    /// signed ledger entries and Playwright execution can be skipped.
    pub(crate) fn is_full_hit(&self) -> bool {
        self.missing.is_empty()
    }

    /// Returns `(origin, tree, at, by, coverage_mode)` when [`Self::is_full_hit`]
    /// holds, using the oldest `at` among reused pages so the recorded verdict
    /// expires no later than its oldest reused page entry.
    pub(crate) fn full_hit_metadata(&self) -> Option<(&str, &str, u64, Layer, &'static str)> {
        if !self.is_full_hit() {
            return None;
        }
        if let Some(site) = &self.site_hit {
            return Some((&site.origin, &site.tree, site.at, site.by, "site"));
        }
        let oldest = self.reused.values().min_by_key(|entry| entry.at)?;
        let latest = self.reused.values().max_by_key(|entry| entry.at)?;
        Some((&latest.origin, &latest.tree, oldest.at, latest.by, "pages"))
    }
}

/// Whether the current run is a standard merge gate, forced full gate
/// (`GOODFETCH_GATE_FULL=1`), or `T3` full run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GateRunMode {
    Standard,
    ForcedFull,
    T3,
}

/// Whether failures are strictly blocking or relaxed under `--observe-t2` /
/// waived mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnforcementMode {
    Strict,
    ObserveT2,
    Waived,
}

/// Whether any docs-site accessibility test is listed in `quarantine.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuarantineState {
    Clean,
    Quarantined,
}

/// Policy flags governing whether a content-keyed accessibility pass may be
/// reused or recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CachePolicy {
    pub(crate) run_mode: GateRunMode,
    pub(crate) form: Form,
    pub(crate) layer: Layer,
    pub(crate) enforcement: EnforcementMode,
    pub(crate) quarantine: QuarantineState,
}

impl CachePolicy {
    /// Builds a [`CachePolicy`] from CLI boolean flags.
    pub(crate) const fn from_flags(
        form: Form,
        layer: Layer,
        (full, t3_mode): (bool, bool),
        (observe_t2, waived): (bool, bool),
        quarantined: bool,
    ) -> Self {
        let run_mode = if full {
            GateRunMode::ForcedFull
        } else if t3_mode {
            GateRunMode::T3
        } else {
            GateRunMode::Standard
        };
        let enforcement = if observe_t2 {
            EnforcementMode::ObserveT2
        } else if waived {
            EnforcementMode::Waived
        } else {
            EnforcementMode::Strict
        };
        let quarantine = if quarantined {
            QuarantineState::Quarantined
        } else {
            QuarantineState::Clean
        };
        Self {
            run_mode,
            form,
            layer,
            enforcement,
            quarantine,
        }
    }

    /// Returns the reason cache reuse must be bypassed, or `None` when reuse
    /// is permitted.
    pub(crate) const fn reuse_bypass_reason(self) -> Option<&'static str> {
        if matches!(self.run_mode, GateRunMode::ForcedFull) {
            return Some("GOODFETCH_GATE_FULL=1 forces a fresh accessibility sweep");
        }
        if matches!(self.form, Form::All) || matches!(self.run_mode, GateRunMode::T3) {
            return Some("T3 full runs always bypass cached accessibility verdicts");
        }
        if matches!(self.layer, Layer::Release) {
            return Some("Release-suite runs always bypass cached accessibility verdicts");
        }
        if !matches!(self.enforcement, EnforcementMode::Strict) {
            return Some("--observe-t2 / waived mode never reuses cached accessibility verdicts");
        }
        if matches!(self.quarantine, QuarantineState::Quarantined) {
            return Some(
                "a docs-site accessibility test is quarantined, so cached verdicts are bypassed",
            );
        }
        None
    }

    /// Fails closed when recording a reusable green entry is forbidden.
    pub(crate) fn check_recordable(self) -> Result<()> {
        ensure!(
            matches!(self.enforcement, EnforcementMode::Strict),
            "refusing to record a reusable docs-site accessibility pass while --observe-t2 / waived mode is active"
        );
        ensure!(
            matches!(self.quarantine, QuarantineState::Clean),
            "refusing to record a reusable docs-site accessibility pass while a docs-site accessibility test is quarantined"
        );
        Ok(())
    }
}

/// Path to the shared signed docs-site accessibility ledger inside `records`.
pub(crate) fn ledger_file(records: &Path) -> PathBuf {
    records.join(LEDGER_FILE)
}

/// Whether `key` is a canonical 64-character lowercase hexadecimal SHA-256.
pub(crate) fn is_valid_content_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Derives Playwright's `--shuffle=<seed>` value deterministically from the
/// content key (first 4 bytes as big-endian `u32`, always within Playwright's
/// accepted safe integer range and independent of `HEAD^{tree}`).
pub(crate) fn sweep_seed(content_key: &str) -> Result<u32> {
    ensure!(
        is_valid_content_key(content_key),
        "invalid docs-site accessibility content key: {content_key:?}"
    );
    let prefix = content_key
        .get(..8)
        .context("content key shorter than 8 hex digits")?;
    u32::from_str_radix(prefix, 16)
        .with_context(|| format!("parsing sweep seed from content key {content_key:?}"))
}

/// Computes the deterministic SHA-256 whole-site content key from the built
/// docs-site output tree (`build_dir`) and all accessibility audit inputs
/// under `root`.
pub(crate) fn compute_content_key(root: &Path, build_dir: &Path) -> Result<String> {
    let sitemap = build_dir.join("sitemap.xml");
    ensure!(
        sitemap.is_file(),
        "built docs site is missing `{}`: run `just docs-site-build` first",
        sitemap.display()
    );

    let mut digest = Sha256::new();
    digest.update(CONTENT_KEY_DOMAIN);

    // 1. Deterministic walk of every file in the built docs-site output tree.
    let mut files = Vec::new();
    collect_files(build_dir, build_dir, &mut files)?;
    files.sort_by(|(left, _), (right, _)| left.cmp(right));
    for (relative, full_path) in files {
        let bytes = std::fs::read(&full_path)
            .with_context(|| format!("reading built docs file {}", full_path.display()))?;
        digest.update(b"site-file\0");
        digest.update(relative.as_bytes());
        digest.update(b"\0");
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(&bytes);
    }

    hash_audit_config(root, &mut digest)?;

    Ok(format!("{:x}", digest.finalize()))
}

/// Computes the canonical SHA-256 digest of all accessibility audit inputs
/// under `root` (Playwright/Chromium/`axe-core`/`@axe-core/playwright`
/// versions, `AXE_TAGS`, active axe exceptions, and the accessibility test
/// harness and helper modules).
pub(crate) fn compute_audit_config_digest(root: &Path) -> Result<[u8; 32]> {
    let mut digest = Sha256::new();
    digest.update(b"goodfetch-docs-axe-config-v1\n");
    hash_audit_config(root, &mut digest)?;
    Ok(digest.finalize().into())
}

/// Computes canonical per-page SHA-256 audit keys for every `next` page in
/// `build_dir/sitemap.xml` (`N4`, `#4341`).
pub(crate) fn compute_page_keys(
    root: &Path,
    build_dir: &Path,
) -> Result<BTreeMap<String, PageAuditKey>> {
    let config_digest = compute_audit_config_digest(root)?;
    docs_axe_deps::compute_page_keys(root, build_dir, &config_digest)
}

fn hash_audit_config(root: &Path, digest: &mut Sha256) -> Result<()> {
    // 2. Accessibility audit inputs (versions, AXE_TAGS, harness, helpers) and
    //    active axe exception files.
    for relative in AUDIT_INPUT_FILES.into_iter().chain(AXE_EXCEPTION_FILES) {
        let full_path = root.join(relative);
        digest.update(b"audit-input\0");
        digest.update(relative.as_bytes());
        digest.update(b"\0");
        match std::fs::read(&full_path) {
            Ok(bytes) => {
                digest.update(b"present\0");
                digest.update((bytes.len() as u64).to_le_bytes());
                digest.update(&bytes);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                digest.update(b"absent\0");
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("reading audit input {}", full_path.display()));
            }
        }
    }

    // 2b. Resolved `playwright-core/browsers.json` under pnpm's non-hoisted
    //     `.pnpm` store (falling back to a hoisted `node_modules/playwright-core/browsers.json`).
    hash_playwright_browsers_json(root, digest)?;

    // 3. Resolved Playwright / axe-core / @axe-core/playwright entries from
    //    `pnpm-lock.yaml` (scoped to those packages so unrelated npm package
    //    changes do not spuriously invalidate docs-site accessibility passes).
    let lockfile = root.join("pnpm-lock.yaml");
    digest.update(b"lockfile-audit-packages\0");
    match std::fs::read_to_string(&lockfile) {
        Ok(text) => {
            digest.update(b"present\0");
            let slice = extract_lockfile_audit_entries(&text);
            digest.update((slice.len() as u64).to_le_bytes());
            digest.update(slice.as_bytes());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            digest.update(b"absent\0");
        }
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", lockfile.display()));
        }
    }
    Ok(())
}

pub(super) fn hash_playwright_browsers_json(root: &Path, digest: &mut Sha256) -> Result<()> {
    digest.update(b"audit-input\0playwright-core/browsers.json\0");
    let mut candidates = Vec::new();
    let pnpm_dir = root.join("node_modules/.pnpm");
    if pnpm_dir.is_dir() {
        for entry in std::fs::read_dir(&pnpm_dir)
            .with_context(|| format!("reading {}", pnpm_dir.display()))?
        {
            let entry =
                entry.with_context(|| format!("reading entry in {}", pnpm_dir.display()))?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with("playwright-core@") {
                let candidate = entry
                    .path()
                    .join("node_modules/playwright-core/browsers.json");
                if candidate.is_file() {
                    candidates.push((name, candidate));
                }
            }
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    if !candidates.is_empty() {
        digest.update(b"present\0");
        digest.update((candidates.len() as u64).to_le_bytes());
        for (name, path) in candidates {
            let bytes = std::fs::read(&path)
                .with_context(|| format!("reading audit input {}", path.display()))?;
            digest.update(name.as_bytes());
            digest.update(b"\0");
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(&bytes);
        }
        return Ok(());
    }
    let hoisted = root.join("node_modules/playwright-core/browsers.json");
    match std::fs::read(&hoisted) {
        Ok(bytes) => {
            digest.update(b"present\0");
            digest.update(1u64.to_le_bytes());
            digest.update(b"hoisted\0");
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(&bytes);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            digest.update(b"absent\0");
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading audit input {}", hoisted.display()));
        }
    }
    Ok(())
}

fn collect_files(base: &Path, directory: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let canonical_base = std::fs::canonicalize(base)
        .with_context(|| format!("canonicalizing {}", base.display()))?;
    for entry in std::fs::read_dir(directory)
        .with_context(|| format!("reading directory {}", directory.display()))?
    {
        let entry = entry.with_context(|| format!("reading entry in {}", directory.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading file type of {}", path.display()))?;
        if file_type.is_symlink() {
            let canonical_target = std::fs::canonicalize(&path).with_context(|| {
                format!(
                    "resolving symlink {} in built docs site {}",
                    path.display(),
                    base.display()
                )
            })?;
            ensure!(
                canonical_target.starts_with(&canonical_base),
                "built docs site symlink {} escapes {}",
                path.display(),
                base.display()
            );
            continue;
        }
        if file_type.is_dir() {
            collect_files(base, &path, out)?;
        } else if file_type.is_file() {
            let relative = path
                .strip_prefix(base)
                .with_context(|| format!("stripping {} from {}", base.display(), path.display()))?;
            let normalized = relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push((normalized, path));
        }
    }
    Ok(())
}

/// Extracts every YAML entry block from `pnpm-lock.yaml` whose key names one
/// of [`LOCKFILE_AUDIT_PACKAGES`], returning them in deterministic sorted
/// order.
fn extract_lockfile_audit_entries(lockfile: &str) -> String {
    let mut blocks = Vec::new();
    let lines: Vec<&str> = lockfile.lines().collect();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if indent > 0 && trimmed.ends_with(':') && is_audit_lockfile_key(trimmed) {
            let mut block = String::new();
            block.push_str(line);
            block.push('\n');
            index += 1;
            while index < lines.len() {
                let next = lines[index];
                let next_trimmed = next.trim_start();
                let next_indent = next.len() - next_trimmed.len();
                if !next_trimmed.is_empty() && next_indent <= indent {
                    break;
                }
                block.push_str(next);
                block.push('\n');
                index += 1;
            }
            blocks.push(block);
        } else {
            index += 1;
        }
    }
    blocks.sort();
    blocks.concat()
}

fn is_audit_lockfile_key(trimmed_key_line: &str) -> bool {
    let key = trimmed_key_line
        .trim_end_matches(':')
        .trim_matches('\'')
        .trim_matches('"');
    LOCKFILE_AUDIT_PACKAGES.iter().any(|package| {
        key == *package
            || key
                .strip_prefix(package)
                .is_some_and(|rest| rest.starts_with('@'))
    })
}

/// Returns whether any docs-site accessibility test is listed in the active
/// `quarantine.toml` manifest.
pub(crate) fn has_quarantined_docs_axe(root: &Path) -> Result<bool> {
    let path = root.join(quarantine::LIST);
    if !path.exists() {
        return Ok(false);
    }
    let entries = quarantine::read(root)?;
    Ok(entries.iter().any(|entry| {
        if entry.runner != Runner::Playwright {
            return false;
        }
        let id = entry.test.to_string().replace('\\', "/");
        let file = id.split_once(" › ").map_or(id.as_str(), |(file, _)| file);
        let is_axe_spec = matches!(
            file,
            "website/tests/pages-axe.spec.ts"
                | "pages-axe.spec.ts"
                | "website/tests/pages.spec.ts"
                | "pages.spec.ts"
        ) || file.ends_with("/pages-axe.spec.ts")
            || file.ends_with("/pages.spec.ts");
        is_axe_spec
            && (id.contains("passes axe")
                || id.contains("in the light theme")
                || id.contains("in the dark theme")
                || id.contains("accessibility"))
    }))
}

fn expected_shard_suffix(theme: &str, shard: usize) -> String {
    format!("in the {theme} theme › every page of next passes axe (shard {shard}/{AXE_SHARDS})")
}

fn match_axe_shard_with_theme(test_id: &str) -> Option<(&'static str, &str)> {
    let (file, rest) = test_id.split_once(" › ")?;
    let normalized = file.replace('\\', "/");
    if !matches!(
        normalized.as_str(),
        "website/tests/pages-axe.spec.ts"
            | "pages-axe.spec.ts"
            | "website/tests/pages.spec.ts"
            | "pages.spec.ts"
    ) {
        return None;
    }
    let suffix = format!("/{AXE_SHARDS})");
    for theme in THEMES {
        let prefix = format!("in the {theme} theme › every page of next passes axe (shard ");
        if let Some(middle) = rest
            .strip_prefix(&prefix)
            .and_then(|tail| tail.strip_suffix(&suffix))
            && let Ok(shard) = middle.parse::<usize>()
            && (1..=AXE_SHARDS).contains(&shard)
        {
            return Some((theme, rest));
        }
    }
    None
}

/// Positively proves from Playwright JUnit XML files that every page in
/// `expected_page_ids` executed and passed `axe` in **both** `light` and `dark`
/// themes, with zero failed/skipped shards and zero non-shard failures. When
/// `require_all_32_shards` is true, also requires all 32 shards (16 light + 16
/// dark) to be present and passing.
pub(crate) fn verify_junit_pages(
    junit_paths: &[PathBuf],
    expected_page_ids: &BTreeSet<String>,
    require_all_32_shards: bool,
) -> Result<()> {
    ensure!(
        !junit_paths.is_empty(),
        "docs-site accessibility recording requires Playwright JUnit XML proving audited pages passed in both light and dark themes"
    );
    ensure!(
        !expected_page_ids.is_empty(),
        "refusing to verify per-page accessibility JUnit XML with an empty target page set"
    );

    let mut passed_shards: BTreeSet<String> = BTreeSet::new();
    let mut bad_shards: Vec<String> = Vec::new();
    let mut non_shard_failures: Vec<String> = Vec::new();
    let mut passed_light: BTreeSet<String> = BTreeSet::new();
    let mut passed_dark: BTreeSet<String> = BTreeSet::new();

    for path in junit_paths {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading Playwright JUnit XML {}", path.display()))?;
        let cases = junit::test_cases("playwright", &text)
            .with_context(|| format!("parsing Playwright JUnit XML {}", path.display()))?;
        for case in cases {
            if let Some((shard_theme, suffix)) = match_axe_shard_with_theme(&case.test) {
                match case.ending {
                    Ending::Passed => {
                        passed_shards.insert(suffix.to_owned());
                        for line in case.stdout.lines() {
                            let fields: Vec<&str> = line.trim().split('\t').collect();
                            if let [marker, theme, page_id] = fields.as_slice()
                                && *marker == PAGE_PASS_MARKER
                                && *theme == shard_theme
                                && is_valid_page_id(page_id)
                            {
                                if *theme == "light" {
                                    passed_light.insert((*page_id).to_owned());
                                } else if *theme == "dark" {
                                    passed_dark.insert((*page_id).to_owned());
                                }
                            }
                        }
                    }
                    Ending::Failed => {
                        bad_shards.push(format!("{suffix} (failed)"));
                    }
                    Ending::Skipped => {
                        bad_shards.push(format!("{suffix} (skipped)"));
                    }
                }
            } else if case.ending == Ending::Failed {
                non_shard_failures.push(case.test);
            }
        }
    }

    ensure!(
        non_shard_failures.is_empty(),
        "Playwright JUnit XML contains failing test(s): {}",
        non_shard_failures.join(", ")
    );
    ensure!(
        bad_shards.is_empty(),
        "docs-site accessibility sweep had failed or skipped shard(s): {}",
        bad_shards.join(", ")
    );

    if require_all_32_shards {
        let mut expected: BTreeSet<String> = BTreeSet::new();
        for theme in THEMES {
            for shard in 1..=AXE_SHARDS {
                expected.insert(expected_shard_suffix(theme, shard));
            }
        }
        let missing: Vec<&str> = expected
            .difference(&passed_shards)
            .map(String::as_str)
            .collect();
        ensure!(
            missing.is_empty(),
            "Playwright JUnit XML proved only {}/{} docs-site accessibility shards; missing: {}",
            passed_shards.len(),
            expected.len(),
            missing.join(", ")
        );
    }

    let mut missing_pages: Vec<String> = Vec::new();
    for page_id in expected_page_ids {
        let has_light = passed_light.contains(page_id);
        let has_dark = passed_dark.contains(page_id);
        match (has_light, has_dark) {
            (true, true) => {}
            (true, false) => missing_pages.push(format!("{page_id} (missing dark theme pass)")),
            (false, true) => missing_pages.push(format!("{page_id} (missing light theme pass)")),
            (false, false) => {
                missing_pages.push(format!("{page_id} (missing light and dark theme passes)"));
            }
        }
    }
    ensure!(
        missing_pages.is_empty(),
        "Playwright JUnit XML lacked dual-theme (light + dark) proof for {} page(s): {}",
        missing_pages.len(),
        missing_pages.join(", ")
    );
    Ok(())
}

/// Parses every signed entry (`site` and `page`) in `docs-axe.tsv`, requiring
/// every non-empty line to carry a valid HMAC-SHA256 MAC under `key`. Any
/// unsigned, tampered, foreign-signed, or malformed line fails closed.
pub(crate) fn parse_ledger_entries(text: &str, key: &Key) -> Result<Vec<LedgerEntry>> {
    let mut entries = Vec::new();
    for (number, signed) in text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
    {
        let payload = match signed.rsplit_once('\t') {
            Some((payload, mac)) if key.signed(LEDGER_DOMAIN, payload, mac) => payload,
            _ => bail!(
                "line {} of {LEDGER_FILE} is not signed by this host's gate key",
                number + 1
            ),
        };
        let fields: Vec<&str> = payload.split('\t').collect();
        match fields.as_slice() {
            [kind, content_key, host, origin, tree, at, by] if *kind == SITE_KIND => {
                ensure!(
                    is_valid_content_key(content_key),
                    "line {} of {LEDGER_FILE} has an invalid content key {content_key:?}",
                    number + 1
                );
                let at = at.parse().with_context(|| {
                    format!(
                        "line {} of {LEDGER_FILE} has invalid timestamp {at:?}",
                        number + 1
                    )
                })?;
                let by = Layer::from_name(by).with_context(|| {
                    format!(
                        "line {} of {LEDGER_FILE} names unknown layer {by:?}",
                        number + 1
                    )
                })?;
                entries.push(LedgerEntry::Site(SiteEntry {
                    content_key: (*content_key).to_owned(),
                    host: (*host).to_owned(),
                    origin: (*origin).to_owned(),
                    tree: (*tree).to_owned(),
                    at,
                    by,
                }));
            }
            [kind, page_id, audit_key, host, origin, tree, at, by] if *kind == PAGE_KIND => {
                ensure!(
                    is_valid_page_id(page_id),
                    "line {} of {LEDGER_FILE} has an invalid page id {page_id:?}",
                    number + 1
                );
                ensure!(
                    is_valid_content_key(audit_key),
                    "line {} of {LEDGER_FILE} has an invalid page audit key {audit_key:?}",
                    number + 1
                );
                let at = at.parse().with_context(|| {
                    format!(
                        "line {} of {LEDGER_FILE} has invalid timestamp {at:?}",
                        number + 1
                    )
                })?;
                let by = Layer::from_name(by).with_context(|| {
                    format!(
                        "line {} of {LEDGER_FILE} names unknown layer {by:?}",
                        number + 1
                    )
                })?;
                entries.push(LedgerEntry::Page(PageEntry {
                    page_id: (*page_id).to_owned(),
                    audit_key: (*audit_key).to_owned(),
                    host: (*host).to_owned(),
                    origin: (*origin).to_owned(),
                    tree: (*tree).to_owned(),
                    at,
                    by,
                }));
            }
            _ => bail!(
                "line {} of {LEDGER_FILE} has unrecognized format: {payload:?}",
                number + 1
            ),
        }
    }
    Ok(entries)
}

/// Renders one signed `site` line for `docs-axe.tsv`.
pub(crate) fn render_site_line(entry: &SiteEntry, key: &Key) -> String {
    let mut payload = String::new();
    let _ = write!(
        payload,
        "{SITE_KIND}\t{}\t{}\t{}\t{}\t{}\t{}",
        entry.content_key,
        entry.host,
        entry.origin,
        entry.tree,
        entry.at,
        entry.by.name()
    );
    signed_line(LEDGER_DOMAIN, &payload, key)
}

/// Renders one signed `page` line for `docs-axe.tsv`.
pub(crate) fn render_page_line(entry: &PageEntry, key: &Key) -> String {
    let mut payload = String::new();
    let _ = write!(
        payload,
        "{PAGE_KIND}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        entry.page_id,
        entry.audit_key,
        entry.host,
        entry.origin,
        entry.tree,
        entry.at,
        entry.by.name()
    );
    signed_line(LEDGER_DOMAIN, &payload, key)
}

/// Reads and verifies all (`site` and `page`) entries from
/// `records/docs-axe.tsv`. Returns an empty vector when the file does not exist
/// yet; fails closed on any tamper or I/O error.
pub(crate) fn read_ledger_entries(records: &Path, key: &Key) -> Result<Vec<LedgerEntry>> {
    let path = ledger_file(records);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    parse_ledger_entries(&text, key).with_context(|| format!("reading {}", path.display()))
}

/// Reads and verifies all whole-site entries from `records/docs-axe.tsv`.
pub(crate) fn read_ledger(records: &Path, key: &Key) -> Result<Vec<SiteEntry>> {
    Ok(read_ledger_entries(records, key)?
        .into_iter()
        .filter_map(|entry| match entry {
            LedgerEntry::Site(site) => Some(site),
            LedgerEntry::Page(_) => None,
        })
        .collect())
}

/// Inputs for the shared fresh docs-site accessibility sweep recorder
/// (`record_sweep`), used by both `xtask gate docs-axe record` and
/// `xtask gate record --step docs-site-axe --status pass`.
pub(crate) struct SweepRecordInput<'a> {
    pub(crate) root: &'a Path,
    pub(crate) records: &'a Path,
    pub(crate) build_dir: &'a Path,
    pub(crate) key: &'a Key,
    pub(crate) host: &'a str,
    pub(crate) origin: &'a str,
    pub(crate) tree: &'a str,
    pub(crate) at: u64,
    pub(crate) by: Layer,
    pub(crate) expected_content_key: Option<&'a str>,
    pub(crate) pages_file: Option<&'a Path>,
    pub(crate) junit: &'a [PathBuf],
}

/// Summary returned by [`record_sweep`].
pub(crate) struct RecordedSweep {
    pub(crate) content_key: String,
    pub(crate) page_keys: BTreeMap<String, PageAuditKey>,
    pub(crate) recorded_pages: usize,
    pub(crate) full_sweep: bool,
}

/// Verifies Playwright JUnit dual-theme page proofs for a fresh docs-site
/// accessibility sweep and appends the corresponding signed entries to
/// `docs-axe.tsv`.
pub(crate) fn record_sweep(input: &SweepRecordInput<'_>) -> Result<RecordedSweep> {
    let content_key = compute_content_key(input.root, input.build_dir)?;
    if let Some(given) = input.expected_content_key {
        ensure!(
            given == content_key,
            "given docs-site-axe content key {given} does not match computed key {content_key}"
        );
    }
    let page_keys = compute_page_keys(input.root, input.build_dir)?;
    let (target_ids, require_all_32_shards) = if let Some(pages_file) = input.pages_file {
        let ids = read_pages_file(pages_file)?;
        for id in &ids {
            ensure!(
                page_keys.contains_key(id),
                "targeted docs-site axe page {id} is not present in built `next` sitemap"
            );
        }
        // When `--pages-file` is passed, `website/tests/pages.spec.ts` runs
        // `Math.min(16, N)` shards per theme, so sites with < 16 `next` pages
        // emit `2 * N` shards rather than 32.
        (ids, false)
    } else {
        (page_keys.keys().cloned().collect::<BTreeSet<_>>(), true)
    };
    let full_sweep = require_all_32_shards || target_ids.len() == page_keys.len();
    verify_junit_pages(input.junit, &target_ids, require_all_32_shards)?;

    let page_entries: Vec<PageEntry> = target_ids
        .iter()
        .map(|page_id| PageEntry {
            page_id: page_id.clone(),
            audit_key: page_keys[page_id].audit_key.clone(),
            host: input.host.to_owned(),
            origin: input.origin.to_owned(),
            tree: input.tree.to_owned(),
            at: input.at,
            by: input.by,
        })
        .collect();
    append_page_entries(input.records, &page_entries, input.key)?;
    if full_sweep {
        let entry = SiteEntry {
            content_key: content_key.clone(),
            host: input.host.to_owned(),
            origin: input.origin.to_owned(),
            tree: input.tree.to_owned(),
            at: input.at,
            by: input.by,
        };
        append_site_entry(input.records, &entry, input.key)?;
    }
    Ok(RecordedSweep {
        content_key,
        page_keys,
        recorded_pages: page_entries.len(),
        full_sweep,
    })
}

/// Appends one HMAC-SHA256 signed site entry to `records/docs-axe.tsv` after
/// verifying the existing ledger (if any) is intact and validly signed.
pub(crate) fn append_site_entry(records: &Path, entry: &SiteEntry, key: &Key) -> Result<()> {
    ensure!(
        is_valid_content_key(&entry.content_key),
        "refusing to write invalid docs-site accessibility content key: {:?}",
        entry.content_key
    );
    // Validate existing ledger before appending so a tampered ledger is never
    // silently extended.
    let _ = read_ledger_entries(records, key)?;
    std::fs::create_dir_all(records).with_context(|| format!("creating {}", records.display()))?;
    let line = render_site_line(entry, key);
    output::append(&ledger_file(records), &line)
}

/// Appends HMAC-SHA256 signed per-page entries to `records/docs-axe.tsv` after
/// verifying the existing ledger (if any) is intact and validly signed.
pub(crate) fn append_page_entries(records: &Path, entries: &[PageEntry], key: &Key) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    for entry in entries {
        ensure!(
            is_valid_page_id(&entry.page_id),
            "refusing to write invalid docs-site page id: {:?}",
            entry.page_id
        );
        ensure!(
            is_valid_content_key(&entry.audit_key),
            "refusing to write invalid docs-site page audit key: {:?}",
            entry.audit_key
        );
    }
    let _ = read_ledger_entries(records, key)?;
    std::fs::create_dir_all(records).with_context(|| format!("creating {}", records.display()))?;
    let mut rendered = String::new();
    for entry in entries {
        rendered.push_str(&render_page_line(entry, key));
    }
    output::append(&ledger_file(records), &rendered)
}

/// Verifies that `records/docs-axe.tsv` holds a valid, unexpired, same-host
/// HMAC-SHA256 signed entry matching the exact fields recorded in `<head>.tsv`.
pub(crate) fn verify_signed_entry(
    records: &Path,
    key: &Key,
    expected: &SiteEntry,
    now: u64,
) -> Result<()> {
    ensure!(
        is_valid_content_key(&expected.content_key),
        "invalid docs-site accessibility content key {:?}",
        expected.content_key
    );
    ensure!(
        !past_max_age(now, expected.at),
        "docs-site accessibility content-keyed verdict from {} is expired (past MAX_AGE)",
        expected.origin
    );
    let path = ledger_file(records);
    ensure!(
        path.exists(),
        "signed docs-site accessibility ledger {} is missing",
        path.display()
    );
    let entries = read_ledger(records, key)?;
    if entries.iter().any(|entry| entry == expected) {
        return Ok(());
    }
    bail!(
        "signed docs-site accessibility ledger {} holds no matching entry for content key {} on host {} from {}",
        path.display(),
        expected.content_key,
        expected.host,
        expected.origin
    )
}

/// Verified full-sitemap coverage summary returned by
/// [`verify_full_sitemap_coverage`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SitemapCoverage {
    /// Distinct origin commits whose signed ledger entries cover the built
    /// `next` sitemap.
    pub(crate) origins: BTreeSet<String>,
    /// Oldest `at` timestamp among all covering entries (determines expiry).
    pub(crate) oldest_at: u64,
}

/// Plans an incremental per-page accessibility sweep over `build_dir` against
/// `records/docs-axe.tsv`, honoring [`CachePolicy`] bypass rules (`N4`, `#4341`).
pub(crate) fn plan_page_sweep(
    root: &Path,
    build_dir: &Path,
    records: &Path,
    key: &Key,
    host: &str,
    now: u64,
    policy: CachePolicy,
) -> Result<PageSweepPlan> {
    let content_key = compute_content_key(root, build_dir)?;
    let seed = sweep_seed(&content_key)?;
    let page_keys = compute_page_keys(root, build_dir)?;

    if let Some(reason) = policy.reuse_bypass_reason() {
        return Ok(PageSweepPlan {
            content_key,
            seed,
            missing: page_keys.values().cloned().collect(),
            page_keys,
            reused: BTreeMap::new(),
            site_hit: None,
            reason: reason.to_owned(),
        });
    }

    let entries = read_ledger_entries(records, key)?;
    let mut site_hit: Option<SiteEntry> = None;
    let mut valid_pages: BTreeMap<(&str, &str), PageEntry> = BTreeMap::new();
    let mut saw_other_host = false;
    let mut saw_expired = false;

    for entry in entries.iter().rev() {
        match entry {
            LedgerEntry::Site(site) if site.content_key == content_key => {
                if site.host != host {
                    saw_other_host = true;
                } else if past_max_age(now, site.at) {
                    saw_expired = true;
                } else if site_hit.is_none() {
                    site_hit = Some(site.clone());
                }
            }
            LedgerEntry::Page(page) => {
                if let Some(expected) = page_keys.get(&page.page_id)
                    && expected.audit_key == page.audit_key
                {
                    if page.host != host {
                        saw_other_host = true;
                    } else if past_max_age(now, page.at) {
                        saw_expired = true;
                    } else {
                        valid_pages
                            .entry((page.page_id.as_str(), page.audit_key.as_str()))
                            .or_insert_with(|| page.clone());
                    }
                }
            }
            LedgerEntry::Site(_) => {}
        }
    }

    let mut reused = BTreeMap::new();
    let mut missing = Vec::new();
    for (page_id, pk) in &page_keys {
        if let Some(entry) = valid_pages.get(&(page_id.as_str(), pk.audit_key.as_str())) {
            reused.insert(page_id.clone(), entry.clone());
        } else if let Some(site) = &site_hit {
            reused.insert(
                page_id.clone(),
                PageEntry {
                    page_id: page_id.clone(),
                    audit_key: pk.audit_key.clone(),
                    host: site.host.clone(),
                    origin: site.origin.clone(),
                    tree: site.tree.clone(),
                    at: site.at,
                    by: site.by,
                },
            );
        } else {
            missing.push(pk.clone());
        }
    }

    let reason = describe_sweep_outcome(
        page_keys.len(),
        reused.len(),
        missing.len(),
        site_hit.is_some(),
        saw_expired,
        saw_other_host,
    );

    Ok(PageSweepPlan {
        content_key,
        seed,
        page_keys,
        reused,
        missing,
        site_hit,
        reason,
    })
}

fn describe_sweep_outcome(
    total: usize,
    reused: usize,
    missing: usize,
    site_hit: bool,
    saw_expired: bool,
    saw_other_host: bool,
) -> String {
    if missing == 0 && site_hit {
        "reused signed content-keyed accessibility pass".to_owned()
    } else if missing == 0 {
        format!("reused signed per-page accessibility passes for all {total} next page(s)")
    } else if reused > 0 {
        format!(
            "{missing} of {total} next page(s) require fresh accessibility audit ({reused} reused)"
        )
    } else if saw_expired {
        "matching signed docs-site accessibility entry expired past MAX_AGE".to_owned()
    } else if saw_other_host {
        "matching signed docs-site accessibility entry belongs to another host fingerprint"
            .to_owned()
    } else {
        "no signed docs-site accessibility entry matches this built docs site".to_owned()
    }
}

/// Verifies that every `next` page in `page_keys` is covered by a valid,
/// unexpired, same-host HMAC-SHA256 signed ledger entry in `records/docs-axe.tsv`.
/// When `require_origin_head` is `Some(head)` (e.g. `Form::All` / `T3`), every
/// covering entry must originate on `head` itself rather than reusing an earlier
/// commit.
pub(crate) fn verify_full_sitemap_coverage(
    records: &Path,
    key: &Key,
    page_keys: &BTreeMap<String, PageAuditKey>,
    expected_site_key: &str,
    host: &str,
    now: u64,
    require_origin_head: Option<&str>,
) -> Result<SitemapCoverage> {
    ensure!(
        !page_keys.is_empty(),
        "built docs sitemap lists zero `next` pages"
    );
    let path = ledger_file(records);
    ensure!(
        path.exists(),
        "signed docs-site accessibility ledger {} is missing",
        path.display()
    );
    let entries = read_ledger_entries(records, key)?;

    let mut matching_site: Option<&SiteEntry> = None;
    let mut matching_pages: BTreeMap<(&str, &str), &PageEntry> = BTreeMap::new();
    let mut page_diag: BTreeMap<&str, &'static str> = BTreeMap::new();

    for entry in entries.iter().rev() {
        match entry {
            LedgerEntry::Site(site) if site.content_key == expected_site_key => {
                if site.host == host
                    && !past_max_age(now, site.at)
                    && require_origin_head.is_none_or(|head| site.origin == head)
                    && matching_site.is_none()
                {
                    matching_site = Some(site);
                }
            }
            LedgerEntry::Page(page) => {
                if let Some(expected) = page_keys.get(&page.page_id)
                    && expected.audit_key == page.audit_key
                {
                    if page.host != host {
                        page_diag
                            .entry(page.page_id.as_str())
                            .or_insert("host fingerprint mismatch");
                    } else if past_max_age(now, page.at) {
                        page_diag
                            .entry(page.page_id.as_str())
                            .or_insert("expired past MAX_AGE");
                    } else if require_origin_head.is_some_and(|head| page.origin != head) {
                        page_diag
                            .entry(page.page_id.as_str())
                            .or_insert("reuses an earlier commit in a T3 full gate");
                    } else {
                        matching_pages
                            .entry((page.page_id.as_str(), page.audit_key.as_str()))
                            .or_insert(page);
                    }
                }
            }
            LedgerEntry::Site(_) => {}
        }
    }

    let mut origins = BTreeSet::new();
    let mut oldest_at = u64::MAX;
    let mut uncovered = Vec::new();
    for (page_id, pk) in page_keys {
        if let Some(page) = matching_pages.get(&(page_id.as_str(), pk.audit_key.as_str())) {
            origins.insert(page.origin.clone());
            oldest_at = oldest_at.min(page.at);
        } else if let Some(site) = matching_site {
            origins.insert(site.origin.clone());
            oldest_at = oldest_at.min(site.at);
        } else {
            let detail = page_diag
                .get(page_id.as_str())
                .copied()
                .unwrap_or("missing signed per-page entry");
            uncovered.push(format!("{page_id} ({detail})"));
        }
    }

    ensure!(
        uncovered.is_empty(),
        "signed docs-site accessibility ledger {} does not cover {}/{} `next` page(s): {}",
        path.display(),
        uncovered.len(),
        page_keys.len(),
        uncovered.join(", ")
    );
    Ok(SitemapCoverage { origins, oldest_at })
}

/// Writes a JSON array of sitemap paths (for `GOODFETCH_DOCS_AXE_PAGES_FILE`).
pub(crate) fn write_pages_file(path: &Path, pages: &[PageAuditKey]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    let paths: Vec<&str> = pages
        .iter()
        .map(|page| page.sitemap_path.as_str())
        .collect();
    let json = serde_json::to_string_pretty(&paths)
        .context("serializing target docs-site axe pages list")?;
    std::fs::write(path, json).with_context(|| format!("writing {}", path.display()))
}

/// Reads a JSON array of sitemap paths written for `GOODFETCH_DOCS_AXE_PAGES_FILE`
/// and converts each entry to its canonical page identifier.
pub(crate) fn read_pages_file(path: &Path) -> Result<BTreeSet<String>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading target docs-site axe pages file {}", path.display()))?;
    let paths: Vec<String> = serde_json::from_str(&text)
        .with_context(|| format!("parsing target docs-site axe pages file {}", path.display()))?;
    let mut page_ids = BTreeSet::new();
    for sitemap_path in paths {
        let id = canonical_page_id(&sitemap_path);
        ensure!(
            is_valid_page_id(&id),
            "invalid page path {sitemap_path:?} in {}",
            path.display()
        );
        page_ids.insert(id);
    }
    Ok(page_ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::plan::MAX_AGE;

    const TEST_KEY: &[u8] = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const FOREIGN_KEY: &[u8] = b"fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    const NOW: u64 = 1_800_000_000;

    fn test_key() -> Key {
        Key::new(TEST_KEY.to_vec())
    }

    fn foreign_key() -> Key {
        Key::new(FOREIGN_KEY.to_vec())
    }

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    fn fixture_site() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let build = root.join(DEFAULT_BUILD_DIR);
        write(
            &build,
            "sitemap.xml",
            r#"<?xml version="1.0"?><urlset><url><loc>https://goodfetch.dev/docs/collie/install</loc></url></urlset>"#,
        );
        write(
            &build,
            "collie/install.html",
            "<html><body><h1>Install</h1></body></html>",
        );
        write(
            root,
            "pnpm-workspace.yaml",
            "catalog:\n  playwright: 1.64.1\n  \"@playwright/test\": 1.64.1\n",
        );
        write(
            root,
            "test-support/typescript/package.json",
            r#"{"dependencies":{"@axe-core/playwright":"4.14.0"}}"#,
        );
        write(
            root,
            "ci/visual/image.toml",
            "repository = \"mcr.microsoft.com/playwright\"\ntag = \"v1.64.1\"\n",
        );
        write(
            root,
            "node_modules/.pnpm/playwright-core@1.64.1/node_modules/playwright-core/browsers.json",
            r#"{"browsers":[{"name":"chromium","revision":"1200"}]}"#,
        );
        write(
            root,
            concat!(crate::products::collie_folder!(), "/src/pins.json"),
            r#"{"chromium":"135.0.0.0"}"#,
        );
        write(
            root,
            "test-support/typescript/src/accessibility.ts",
            "export const AXE_TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa', 'best-practice'];\n",
        );
        write(
            root,
            "test-support/typescript/src/playwright.ts",
            "export { AXE_TAGS } from './accessibility.ts';\n",
        );
        write(
            root,
            "website/tests/pages.spec.ts",
            "const AXE_SHARDS = 16;\n",
        );
        write(
            root,
            "website/tests/site.ts",
            "export const base = '/docs/';\n",
        );
        write(root, "playwright.config.ts", "export default {};\n");
        write(
            root,
            "pnpm-lock.yaml",
            "packages:\n  'axe-core@4.10.3':\n    resolution: {integrity: sha512-aaa}\n  '@axe-core/playwright@4.14.0':\n    resolution: {integrity: sha512-bbb}\n  'playwright@1.64.1':\n    resolution: {integrity: sha512-ccc}\n  'zod@3.24.0':\n    resolution: {integrity: sha512-zzz}\n",
        );
        (dir, build)
    }

    fn junit_for_shards(
        skip_shard: Option<(&str, usize)>,
        fail_shard: Option<(&str, usize)>,
        omit_shard: Option<(&str, usize)>,
        light_pages: &[&str],
        dark_pages: &[&str],
    ) -> String {
        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="website/tests/pages.spec.ts">"#,
        );
        for theme in THEMES {
            let pages = if theme == "light" {
                light_pages
            } else {
                dark_pages
            };
            for shard in 1..=AXE_SHARDS {
                if omit_shard == Some((theme, shard)) {
                    continue;
                }
                let name = expected_shard_suffix(theme, shard);
                if fail_shard == Some((theme, shard)) {
                    let _ = write!(
                        xml,
                        r#"<testcase classname="website/tests/pages.spec.ts" name="{name}" time="1.0"><failure message="axe violation">violation</failure></testcase>"#
                    );
                } else if skip_shard == Some((theme, shard)) {
                    let _ = write!(
                        xml,
                        r#"<testcase classname="website/tests/pages.spec.ts" name="{name}" time="0.0"><skipped/></testcase>"#
                    );
                } else if shard == 1 && !pages.is_empty() {
                    let mut out = String::new();
                    for page in pages {
                        let _ = writeln!(out, "{PAGE_PASS_MARKER}\t{theme}\t{page}");
                    }
                    let _ = write!(
                        xml,
                        r#"<testcase classname="website/tests/pages.spec.ts" name="{name}" time="1.0"><system-out>{out}</system-out></testcase>"#
                    );
                } else {
                    let _ = write!(
                        xml,
                        r#"<testcase classname="website/tests/pages.spec.ts" name="{name}" time="1.0"/>"#
                    );
                }
            }
        }
        xml.push_str("</testsuite></testsuites>");
        xml
    }

    fn default_t2_policy() -> CachePolicy {
        CachePolicy::from_flags(
            Form::T2,
            Layer::Merge,
            (false, false),
            (false, false),
            false,
        )
    }

    #[test]
    fn content_key_is_deterministic_and_invalidates_on_every_audit_input() {
        let (dir, build) = fixture_site();
        let root = dir.path();
        let baseline = compute_content_key(root, &build).unwrap();
        assert!(is_valid_content_key(&baseline));
        assert_eq!(baseline, compute_content_key(root, &build).unwrap());

        // Changing an unrelated package in pnpm-lock.yaml keeps the key stable.
        write(
            root,
            "pnpm-lock.yaml",
            "packages:\n  'axe-core@4.10.3':\n    resolution: {integrity: sha512-aaa}\n  '@axe-core/playwright@4.14.0':\n    resolution: {integrity: sha512-bbb}\n  'playwright@1.64.1':\n    resolution: {integrity: sha512-ccc}\n  'zod@3.25.0':\n    resolution: {integrity: sha512-updated}\n",
        );
        assert_eq!(baseline, compute_content_key(root, &build).unwrap());

        // Each security/audit-relevant mutation must change the content key.
        let mutations: &[(&str, &str)] = &[
            (
                "target/docs-site/build/collie/install.html",
                "<html><body><h1>Install updated</h1></body></html>",
            ),
            (
                "test-support/typescript/src/accessibility.ts",
                "export const AXE_TAGS = ['wcag22aa'];\n",
            ),
            (
                "axe-exceptions.toml",
                "[[exception]]\nrule = 'color-contrast'\n",
            ),
            (
                "pnpm-workspace.yaml",
                "catalog:\n  playwright: 1.65.0\n  \"@playwright/test\": 1.65.0\n",
            ),
            (
                "node_modules/.pnpm/playwright-core@1.64.1/node_modules/playwright-core/browsers.json",
                r#"{"browsers":[{"name":"chromium","revision":"1201"}]}"#,
            ),
            (
                concat!(crate::products::collie_folder!(), "/src/pins.json"),
                r#"{"chromium":"136.0.0.0"}"#,
            ),
            (
                "test-support/typescript/package.json",
                r#"{"dependencies":{"@axe-core/playwright":"4.15.0"}}"#,
            ),
            (
                "pnpm-lock.yaml",
                "packages:\n  'axe-core@4.11.0':\n    resolution: {integrity: sha512-new}\n  '@axe-core/playwright@4.14.0':\n    resolution: {integrity: sha512-bbb}\n  'playwright@1.64.1':\n    resolution: {integrity: sha512-ccc}\n",
            ),
            (
                "website/tests/pages.spec.ts",
                "const AXE_SHARDS = 16; // harness edit\n",
            ),
            (
                "website/tests/site.ts",
                "export const base = '/docs/'; // helper edit\n",
            ),
            ("playwright.config.ts", "export default { workers: 4 };\n"),
        ];

        for (file, contents) in mutations {
            let (fresh_dir, fresh_build) = fixture_site();
            let before = compute_content_key(fresh_dir.path(), &fresh_build).unwrap();
            write(fresh_dir.path(), file, contents);
            let after = compute_content_key(fresh_dir.path(), &fresh_build).unwrap();
            assert_ne!(
                before, after,
                "mutating {file} must change the docs-site accessibility content key"
            );
        }
    }

    #[test]
    fn sweep_seed_derives_deterministically_from_content_key() {
        let key_a = "1234abcd00000000000000000000000000000000000000000000000000000000";
        let key_b = "deadbeef00000000000000000000000000000000000000000000000000000000";
        assert_eq!(sweep_seed(key_a).unwrap(), 0x1234_abcd);
        assert_eq!(sweep_seed(key_a).unwrap(), sweep_seed(key_a).unwrap());
        assert_ne!(sweep_seed(key_a).unwrap(), sweep_seed(key_b).unwrap());
        assert!(sweep_seed("not-a-key").is_err());
    }

    #[test]
    fn junit_proof_accepts_dual_theme_passes_and_rejects_missing_single_theme_failed_or_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let expected: BTreeSet<String> = ["/collie/install".to_owned()].into_iter().collect();

        let all_pass = dir.path().join("pass.xml");
        std::fs::write(
            &all_pass,
            junit_for_shards(None, None, None, &["/collie/install"], &["/collie/install"]),
        )
        .unwrap();
        verify_junit_pages(&[all_pass], &expected, true).unwrap();

        let light_only = dir.path().join("light-only.xml");
        std::fs::write(
            &light_only,
            junit_for_shards(None, None, None, &["/collie/install"], &[]),
        )
        .unwrap();
        let err = verify_junit_pages(&[light_only], &expected, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing dark theme pass"), "unexpected: {err}");

        let dark_only = dir.path().join("dark-only.xml");
        std::fs::write(
            &dark_only,
            junit_for_shards(None, None, None, &[], &["/collie/install"]),
        )
        .unwrap();
        let err = verify_junit_pages(&[dark_only], &expected, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("missing light theme pass"),
            "unexpected: {err}"
        );

        let missing = dir.path().join("missing.xml");
        std::fs::write(
            &missing,
            junit_for_shards(
                None,
                None,
                Some(("dark", 16)),
                &["/collie/install"],
                &["/collie/install"],
            ),
        )
        .unwrap();
        let err = verify_junit_pages(&[missing], &expected, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("31/32"), "unexpected error: {err}");
        assert!(err.contains("shard 16/16"), "unexpected error: {err}");

        let failed = dir.path().join("failed.xml");
        std::fs::write(
            &failed,
            junit_for_shards(
                None,
                Some(("light", 3)),
                None,
                &["/collie/install"],
                &["/collie/install"],
            ),
        )
        .unwrap();
        let err = verify_junit_pages(&[failed], &expected, true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("(shard 3/16) (failed)"),
            "unexpected error: {err}"
        );

        let skipped = dir.path().join("skipped.xml");
        std::fs::write(
            &skipped,
            junit_for_shards(
                Some(("dark", 7)),
                None,
                None,
                &["/collie/install"],
                &["/collie/install"],
            ),
        )
        .unwrap();
        let err = verify_junit_pages(&[skipped], &expected, true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("(shard 7/16) (skipped)"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn quarantine_guard_detects_quarantined_docs_site_axe_shard() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_quarantined_docs_axe(dir.path()).unwrap());

        write(
            dir.path(),
            quarantine::LIST,
            r#"
[[test]]
runner = "playwright"
id = "website/tests/pages.spec.ts › in the dark theme › every page of next passes axe (shard 4/16)"
issue = 999
date = 2026-12-01
"#,
        );
        assert!(has_quarantined_docs_axe(dir.path()).unwrap());
    }

    fn seed_page_ledger(
        root: &Path,
        build: &Path,
        records: &Path,
        key: &Key,
    ) -> (String, BTreeMap<String, PageAuditKey>) {
        let content_key = compute_content_key(root, build).unwrap();
        let page_keys = compute_page_keys(root, build).unwrap();
        let page_entry = PageEntry {
            page_id: "/collie/install".to_owned(),
            audit_key: page_keys["/collie/install"].audit_key.clone(),
            host: "host-a".to_owned(),
            origin: "1111111111111111111111111111111111111111".to_owned(),
            tree: "2222222222222222222222222222222222222222".to_owned(),
            at: NOW,
            by: Layer::Merge,
        };
        append_page_entries(records, std::slice::from_ref(&page_entry), key).unwrap();
        (content_key, page_keys)
    }

    #[test]
    fn signed_per_page_ledger_reuses_valid_entry_and_rejects_foreign_host_and_expiry() {
        let (dir, build) = fixture_site();
        let root = dir.path();
        let records = root.join("records");
        let key = test_key();
        let (content_key, page_keys) = seed_page_ledger(root, &build, &records, &key);

        let hit = plan_page_sweep(
            root,
            &build,
            &records,
            &key,
            "host-a",
            NOW + 60,
            default_t2_policy(),
        )
        .unwrap();
        assert!(hit.is_full_hit());
        assert_eq!(hit.reused.len(), 1);
        verify_full_sitemap_coverage(
            &records,
            &key,
            &page_keys,
            &content_key,
            "host-a",
            NOW + 60,
            None,
        )
        .unwrap();

        let other_host = plan_page_sweep(
            root,
            &build,
            &records,
            &key,
            "host-b",
            NOW + 60,
            default_t2_policy(),
        )
        .unwrap();
        assert!(!other_host.is_full_hit());
        assert!(
            verify_full_sitemap_coverage(
                &records,
                &key,
                &page_keys,
                &content_key,
                "host-b",
                NOW + 60,
                None
            )
            .is_err()
        );

        let expired = plan_page_sweep(
            root,
            &build,
            &records,
            &key,
            "host-a",
            NOW + MAX_AGE + 1,
            default_t2_policy(),
        )
        .unwrap();
        assert!(!expired.is_full_hit());
        assert!(
            verify_full_sitemap_coverage(
                &records,
                &key,
                &page_keys,
                &content_key,
                "host-a",
                NOW + MAX_AGE + 1,
                None
            )
            .is_err()
        );

        assert!(
            plan_page_sweep(
                root,
                &build,
                &records,
                &foreign_key(),
                "host-a",
                NOW + 60,
                default_t2_policy()
            )
            .is_err()
        );
        assert!(
            verify_full_sitemap_coverage(
                &records,
                &foreign_key(),
                &page_keys,
                &content_key,
                "host-a",
                NOW + 60,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn tampered_per_page_ledger_fails_closed() {
        let (dir, build) = fixture_site();
        let root = dir.path();
        let records = root.join("records");
        let key = test_key();
        let content_key = compute_content_key(root, &build).unwrap();
        let page_keys = compute_page_keys(root, &build).unwrap();
        let page_entry = PageEntry {
            page_id: "/collie/install".to_owned(),
            audit_key: page_keys["/collie/install"].audit_key.clone(),
            host: "host-a".to_owned(),
            origin: "1111111111111111111111111111111111111111".to_owned(),
            tree: "2222222222222222222222222222222222222222".to_owned(),
            at: NOW,
            by: Layer::Merge,
        };
        append_page_entries(&records, std::slice::from_ref(&page_entry), &key).unwrap();

        let path = ledger_file(&records);
        let tampered = std::fs::read_to_string(&path)
            .unwrap()
            .replace("host-a", "host-tampered");
        std::fs::write(&path, tampered).unwrap();
        assert!(
            plan_page_sweep(
                root,
                &build,
                &records,
                &key,
                "host-tampered",
                NOW + 60,
                default_t2_policy()
            )
            .is_err()
        );
        assert!(
            verify_full_sitemap_coverage(
                &records,
                &key,
                &page_keys,
                &content_key,
                "host-a",
                NOW + 60,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn bypass_policies_always_skip_cached_accessibility_verdicts() {
        let (dir, build) = fixture_site();
        let root = dir.path();
        let records = root.join("records");
        let key = test_key();
        let page_keys = compute_page_keys(root, &build).unwrap();
        let page_entry = PageEntry {
            page_id: "/collie/install".to_owned(),
            audit_key: page_keys["/collie/install"].audit_key.clone(),
            host: "host-a".to_owned(),
            origin: "1111111111111111111111111111111111111111".to_owned(),
            tree: "2222222222222222222222222222222222222222".to_owned(),
            at: NOW,
            by: Layer::Merge,
        };
        append_page_entries(&records, std::slice::from_ref(&page_entry), &key).unwrap();

        for bypassed in [
            CachePolicy::from_flags(Form::T2, Layer::Merge, (true, false), (false, false), false),
            CachePolicy::from_flags(
                Form::All,
                Layer::Merge,
                (false, false),
                (false, false),
                false,
            ),
            CachePolicy::from_flags(Form::T2, Layer::Merge, (false, true), (false, false), false),
            CachePolicy::from_flags(
                Form::T2,
                Layer::Release,
                (false, false),
                (false, false),
                false,
            ),
            CachePolicy::from_flags(Form::T2, Layer::Merge, (false, false), (true, false), false),
            CachePolicy::from_flags(Form::T2, Layer::Merge, (false, false), (false, true), false),
            CachePolicy::from_flags(Form::T2, Layer::Merge, (false, false), (false, false), true),
        ] {
            let plan = plan_page_sweep(root, &build, &records, &key, "host-a", NOW + 60, bypassed)
                .unwrap();
            assert!(
                !plan.is_full_hit() && plan.reused.is_empty(),
                "policy {bypassed:?} must bypass cached accessibility verdict"
            );
        }
    }
}
