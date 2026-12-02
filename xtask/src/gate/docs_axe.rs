//! Content-keyed signed docs-site Playwright accessibility sweep ledger
//! (ADR 0135, ADR 0073; spec `#4339` / `#4340`, owner decision `P9`).
//!
//! Splits the deterministic Docusaurus build out of Playwright setup into its
//! own gate step (`docs-site-build`) and keys the 32-shard Playwright `axe`
//! sweep (`docs-site-axe`) by a SHA-256 content key covering:
//! 1. every file in the deterministic built docs-site tree
//!    (`target/docs-site/build/`), and
//! 2. every accessibility audit input (Playwright/Chromium/`axe-core`/
//!    `@axe-core/playwright` versions, `AXE_TAGS`, active axe exception
//!    definitions, and the docs-site accessibility test harness and helpers).
//!
//! Every entry in `docs-axe.tsv` is HMAC-SHA256 signed with the host's gate
//! key, bound to the host fingerprint, and expires after [`MAX_AGE`]. Recording
//! fails closed unless Playwright's JUnit XML positively proves all 32 shards
//! (16 light + 16 dark) ran and passed with zero missing, failed, errored, or
//! skipped shards, `--observe-t2`/waived mode is off, and no docs-site
//! accessibility test is quarantined. Forced full gates (`GOODFETCH_GATE_FULL=1`),
//! `T3` (`Form::All`), and Release-suite runs always bypass cached verdicts.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use sha2::{Digest as _, Sha256};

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

/// Workspace files that pin Playwright, Chromium, `axe-core`, and
/// `@axe-core/playwright` versions, axe tags, or the docs-site accessibility
/// harness and helper modules.
const AUDIT_INPUT_FILES: [&str; 10] = [
    "pnpm-workspace.yaml",
    "test-support/typescript/package.json",
    "ci/visual/image.toml",
    "node_modules/playwright-core/browsers.json",
    "crates/collie/src/pins.json",
    "test-support/typescript/src/accessibility.ts",
    "test-support/typescript/src/playwright.ts",
    "website/tests/pages.spec.ts",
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

/// Result of querying the signed content-keyed docs-site accessibility ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LookupResult {
    Hit(SiteEntry),
    Miss { reason: String },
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

    Ok(format!("{:x}", digest.finalize()))
}

fn collect_files(base: &Path, directory: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for entry in std::fs::read_dir(directory)
        .with_context(|| format!("reading directory {}", directory.display()))?
    {
        let entry = entry.with_context(|| format!("reading entry in {}", directory.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading file type of {}", path.display()))?;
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
        let id = entry.test.to_string();
        id.contains("website/tests/pages.spec.ts")
            && (id.contains("passes axe")
                || id.contains("in the light theme")
                || id.contains("in the dark theme")
                || id.contains("accessibility"))
    }))
}

/// Positively proves from Playwright JUnit XML files that all 32 docs-site
/// accessibility shards (16 light + 16 dark) executed and passed with zero
/// missing, failed, errored, or skipped shards.
pub(crate) fn verify_junit_all_shards(junit_paths: &[PathBuf]) -> Result<()> {
    ensure!(
        !junit_paths.is_empty(),
        "docs-site accessibility recording requires Playwright JUnit XML proving all 32 shards passed"
    );

    let mut expected: BTreeSet<String> = BTreeSet::new();
    for theme in THEMES {
        for shard in 1..=AXE_SHARDS {
            expected.insert(expected_shard_suffix(theme, shard));
        }
    }

    let mut passed_shards: BTreeSet<String> = BTreeSet::new();
    let mut bad_shards: Vec<String> = Vec::new();
    let mut non_shard_failures: Vec<String> = Vec::new();

    for path in junit_paths {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading Playwright JUnit XML {}", path.display()))?;
        let cases = junit::test_cases("playwright", &text)
            .with_context(|| format!("parsing Playwright JUnit XML {}", path.display()))?;
        for case in cases {
            if let Some(suffix) = match_axe_shard(&case.test) {
                match case.ending {
                    Ending::Passed => {
                        passed_shards.insert(suffix.to_owned());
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
    Ok(())
}

fn expected_shard_suffix(theme: &str, shard: usize) -> String {
    format!("in the {theme} theme › every page of next passes axe (shard {shard}/{AXE_SHARDS})")
}

fn match_axe_shard(test_id: &str) -> Option<&str> {
    let (file, rest) = test_id.split_once(" › ")?;
    let normalized = file.replace('\\', "/");
    if normalized != "website/tests/pages.spec.ts" && normalized != "pages.spec.ts" {
        return None;
    }
    for theme in THEMES {
        let prefix = format!("in the {theme} theme › every page of next passes axe (shard ");
        if rest.starts_with(&prefix) && rest.ends_with(&format!("/{AXE_SHARDS})")) {
            return Some(rest);
        }
    }
    None
}

/// Parses `docs-axe.tsv`, requiring every non-empty line to carry a valid
/// HMAC-SHA256 MAC under `key`. Any unsigned, tampered, foreign-signed, or
/// malformed line fails closed.
pub(crate) fn parse_ledger(text: &str, key: &Key) -> Result<Vec<SiteEntry>> {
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
                entries.push(SiteEntry {
                    content_key: (*content_key).to_owned(),
                    host: (*host).to_owned(),
                    origin: (*origin).to_owned(),
                    tree: (*tree).to_owned(),
                    at,
                    by,
                });
            }
            _ => bail!(
                "line {} of {LEDGER_FILE} has unrecognized format: {payload:?}",
                number + 1
            ),
        }
    }
    Ok(entries)
}

/// Renders one signed line for `docs-axe.tsv`.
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

/// Reads and verifies all entries from `records/docs-axe.tsv`. Returns an empty
/// vector when the file does not exist yet; fails closed on any tamper or I/O
/// error.
pub(crate) fn read_ledger(records: &Path, key: &Key) -> Result<Vec<SiteEntry>> {
    let path = ledger_file(records);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    parse_ledger(&text, key).with_context(|| format!("reading {}", path.display()))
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
    let _ = read_ledger(records, key)?;
    std::fs::create_dir_all(records).with_context(|| format!("creating {}", records.display()))?;
    let line = render_site_line(entry, key);
    output::append(&ledger_file(records), &line)
}

/// Looks up a valid, unexpired, same-host signed site accessibility entry for
/// `content_key`, honoring [`CachePolicy`] fail-closed bypass rules.
pub(crate) fn lookup_site_entry(
    records: &Path,
    key: &Key,
    content_key: &str,
    host: &str,
    now: u64,
    policy: CachePolicy,
) -> Result<LookupResult> {
    if let Some(reason) = policy.reuse_bypass_reason() {
        return Ok(LookupResult::Miss {
            reason: reason.to_owned(),
        });
    }
    let path = ledger_file(records);
    if !path.exists() {
        return Ok(LookupResult::Miss {
            reason: "no signed docs-site accessibility ledger entry exists yet".to_owned(),
        });
    }
    let entries = read_ledger(records, key)?;
    let mut saw_other_host = false;
    let mut saw_expired = false;
    for entry in entries.into_iter().rev() {
        if entry.content_key != content_key {
            continue;
        }
        if entry.host != host {
            saw_other_host = true;
            continue;
        }
        if past_max_age(now, entry.at) {
            saw_expired = true;
            continue;
        }
        return Ok(LookupResult::Hit(entry));
    }
    let reason = if saw_expired {
        "matching signed docs-site accessibility entry expired past MAX_AGE".to_owned()
    } else if saw_other_host {
        "matching signed docs-site accessibility entry belongs to another host fingerprint"
            .to_owned()
    } else {
        "no signed docs-site accessibility entry matches this content key".to_owned()
    };
    Ok(LookupResult::Miss { reason })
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
            "node_modules/playwright-core/browsers.json",
            r#"{"browsers":[{"name":"chromium","revision":"1200"}]}"#,
        );
        write(
            root,
            "crates/collie/src/pins.json",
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
    ) -> String {
        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="website/tests/pages.spec.ts">"#,
        );
        for theme in THEMES {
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
                "node_modules/playwright-core/browsers.json",
                r#"{"browsers":[{"name":"chromium","revision":"1201"}]}"#,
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
    fn junit_proof_accepts_32_passing_shards_and_rejects_missing_failed_or_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let all_pass = dir.path().join("pass.xml");
        std::fs::write(&all_pass, junit_for_shards(None, None, None)).unwrap();
        verify_junit_all_shards(&[all_pass]).unwrap();

        let missing = dir.path().join("missing.xml");
        std::fs::write(&missing, junit_for_shards(None, None, Some(("dark", 16)))).unwrap();
        let err = verify_junit_all_shards(&[missing]).unwrap_err().to_string();
        assert!(err.contains("31/32"), "unexpected error: {err}");
        assert!(err.contains("shard 16/16"), "unexpected error: {err}");

        let failed = dir.path().join("failed.xml");
        std::fs::write(&failed, junit_for_shards(None, Some(("light", 3)), None)).unwrap();
        let err = verify_junit_all_shards(&[failed]).unwrap_err().to_string();
        assert!(
            err.contains("(shard 3/16) (failed)"),
            "unexpected error: {err}"
        );

        let skipped = dir.path().join("skipped.xml");
        std::fs::write(&skipped, junit_for_shards(Some(("dark", 7)), None, None)).unwrap();
        let err = verify_junit_all_shards(&[skipped]).unwrap_err().to_string();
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

    #[test]
    fn signed_ledger_reuses_valid_entry_and_rejects_tamper_foreign_host_and_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let records = dir.path().join("records");
        let key = test_key();
        let content_key = "a".repeat(64);
        let entry = SiteEntry {
            content_key: content_key.clone(),
            host: "host-a".to_owned(),
            origin: "1111111111111111111111111111111111111111".to_owned(),
            tree: "2222222222222222222222222222222222222222".to_owned(),
            at: NOW,
            by: Layer::Merge,
        };
        append_site_entry(&records, &entry, &key).unwrap();

        // Hit on same host within MAX_AGE.
        let hit = lookup_site_entry(
            &records,
            &key,
            &content_key,
            "host-a",
            NOW + 60,
            default_t2_policy(),
        )
        .unwrap();
        assert_eq!(hit, LookupResult::Hit(entry.clone()));
        verify_signed_entry(&records, &key, &entry, NOW + 60).unwrap();

        // Miss on different host fingerprint.
        let other_host = lookup_site_entry(
            &records,
            &key,
            &content_key,
            "host-b",
            NOW + 60,
            default_t2_policy(),
        )
        .unwrap();
        assert!(matches!(other_host, LookupResult::Miss { .. }));

        // Miss and verify rejection after MAX_AGE expiration.
        let expired = lookup_site_entry(
            &records,
            &key,
            &content_key,
            "host-a",
            NOW + MAX_AGE + 1,
            default_t2_policy(),
        )
        .unwrap();
        assert!(matches!(expired, LookupResult::Miss { .. }));
        assert!(verify_signed_entry(&records, &key, &entry, NOW + MAX_AGE + 1).is_err());

        // Foreign key rejects the ledger fail-closed.
        assert!(
            lookup_site_entry(
                &records,
                &foreign_key(),
                &content_key,
                "host-a",
                NOW + 60,
                default_t2_policy()
            )
            .is_err()
        );
        assert!(verify_signed_entry(&records, &foreign_key(), &entry, NOW + 60).is_err());

        // Tampered ledger line fails closed.
        let path = ledger_file(&records);
        let tampered = std::fs::read_to_string(&path)
            .unwrap()
            .replace("host-a", "host-tampered");
        std::fs::write(&path, tampered).unwrap();
        assert!(
            lookup_site_entry(
                &records,
                &key,
                &content_key,
                "host-tampered",
                NOW + 60,
                default_t2_policy()
            )
            .is_err()
        );
        assert!(verify_signed_entry(&records, &key, &entry, NOW + 60).is_err());
    }

    #[test]
    fn bypass_policies_always_skip_cached_accessibility_verdicts() {
        let dir = tempfile::tempdir().unwrap();
        let records = dir.path().join("records");
        let key = test_key();
        let content_key = "a".repeat(64);
        let entry = SiteEntry {
            content_key: content_key.clone(),
            host: "host-a".to_owned(),
            origin: "1111111111111111111111111111111111111111".to_owned(),
            tree: "2222222222222222222222222222222222222222".to_owned(),
            at: NOW,
            by: Layer::Merge,
        };
        append_site_entry(&records, &entry, &key).unwrap();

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
            let res = lookup_site_entry(&records, &key, &content_key, "host-a", NOW + 60, bypassed)
                .unwrap();
            assert!(
                matches!(res, LookupResult::Miss { .. }),
                "policy {bypassed:?} must bypass cached accessibility verdict"
            );
        }
    }
}
