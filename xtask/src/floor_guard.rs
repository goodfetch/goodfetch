//! The floor guard (ADR 0140; `ci/quality-register.toml` and `TESTING.md`,
//! Quality register): what a change does to the bar, from the merge base to
//! its head. It fails on a new suppression outside the Floor's forms, a stub
//! or an empty catch, a skipped or deleted test, a weakened register row and
//! an edit to the gate's own files, unless a
//! `Quality-change: <file or row>: <reason>` trailer of the change names it.
//! Adapted from `constraint-driven-development`'s floor guard: tightening is
//! silent, loosening is loud, and a guard that could not run exits 2, never 0.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

mod diff;
/// Diff-level Floor move and unified deleted-test/move detection.
pub(crate) mod moves;
/// Quality register and Floor text-section readers for `xtask floor-guard`.
pub(crate) mod register;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;
use std::str::FromStr as _;

use anyhow::{Context as _, Result, anyhow, ensure};
use serde::Deserialize;

use crate::check::{self, Finding};
use crate::known_failures;
use crate::quarantine;
use crate::register::{MANIFEST, TESTING_FILE};
use register::{PROTECTED_FILES_MANIFEST, ProtectedFiles};

/// The copy-check baseline file governed by a merge-base non-growth ratchet
/// (removals/decrements silent; additions/increments require a `Quality-change`
/// trailer).
const COPIES_BASELINE: &str = "ci/copies.json";

/// The structural debt-ratchets manifest governed by a merge-base non-growth
/// ratchet (`[DOC-03]` / `OD-21`: lowering a crate ceiling or removing a zeroed
/// crate is silent; adding a crate or raising a ceiling requires a
/// `Quality-change: ci/debt-ratchets.toml: <reason>` trailer; deleting or
/// corrupting the manifest fails unconditionally).
const DEBT_RATCHETS_MANIFEST: &str = "ci/debt-ratchets.toml";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CopiesBaseline {
    version: u32,
    fingerprints: BTreeMap<String, u64>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DebtRatchetsBaseline {
    version: u32,
    #[serde(default)]
    blanket_disallowed_expects: BTreeMap<String, usize>,
    #[serde(default)]
    size_header_files: BTreeMap<String, usize>,
    #[serde(default)]
    non_module_cfg_test_items: BTreeMap<String, usize>,
}

impl DebtRatchetsBaseline {
    fn sections(&self) -> [(&'static str, &BTreeMap<String, usize>); 3] {
        [
            (
                "blanket_disallowed_expects",
                &self.blanket_disallowed_expects,
            ),
            ("size_header_files", &self.size_header_files),
            ("non_module_cfg_test_items", &self.non_module_cfg_test_items),
        ]
    }
}

struct RatchetDiff {
    added: Vec<Finding>,
    invalid: Vec<Finding>,
}

fn check_copies_diff(base: Option<&str>, head: Option<&str>) -> RatchetDiff {
    let mut ratchet = RatchetDiff {
        added: Vec::new(),
        invalid: Vec::new(),
    };
    let Some(head_text) = head else {
        if base.is_some() {
            ratchet.invalid.push(Finding::new(
                "copies-baseline-invalid",
                COPIES_BASELINE,
                format!("{COPIES_BASELINE} was removed; shrink it rather than deleting it"),
            ));
        }
        return ratchet;
    };
    let head_parsed: CopiesBaseline = match serde_json::from_str(head_text) {
        Ok(parsed) => parsed,
        Err(err) => {
            ratchet.invalid.push(Finding::new(
                "copies-baseline-invalid",
                COPIES_BASELINE,
                format!("invalid JSON in {COPIES_BASELINE}: {err}"),
            ));
            return ratchet;
        }
    };
    if head_parsed.version != 1 {
        ratchet.invalid.push(Finding::new(
            "copies-baseline-invalid",
            COPIES_BASELINE,
            format!(
                "unsupported {COPIES_BASELINE} version {} (expected 1)",
                head_parsed.version
            ),
        ));
        return ratchet;
    }
    let base_fingerprints = match base {
        Some(base_text) => match serde_json::from_str::<CopiesBaseline>(base_text) {
            Ok(parsed) => parsed.fingerprints,
            Err(_) => BTreeMap::new(),
        },
        None => BTreeMap::new(),
    };
    let grown: Vec<String> = head_parsed
        .fingerprints
        .iter()
        .filter_map(|(fp, &head_count)| {
            let base_count = base_fingerprints.get(fp).copied().unwrap_or(0);
            (head_count > base_count).then(|| format!("{fp} ({base_count} -> {head_count})"))
        })
        .collect();
    if !grown.is_empty() {
        ratchet.added.push(Finding::new(
            "copies-baseline-grown",
            COPIES_BASELINE,
            format!(
                "{} copy baseline entry(s) added or increased ({}); pure shrinks are silent, while growth requires a `Quality-change: {COPIES_BASELINE}: <reason>` trailer",
                grown.len(),
                grown.join(", ")
            ),
        ));
    }
    ratchet
}

fn parse_and_validate_debt_ratchets(
    head_text: &str,
) -> std::result::Result<DebtRatchetsBaseline, Finding> {
    let invalid =
        |detail: String| Finding::new("debt-ratchets-invalid", DEBT_RATCHETS_MANIFEST, detail);
    let parsed: DebtRatchetsBaseline = toml::from_str(head_text)
        .map_err(|err| invalid(format!("invalid TOML in {DEBT_RATCHETS_MANIFEST}: {err}")))?;
    if parsed.version != 1 {
        return Err(invalid(format!(
            "unsupported {DEBT_RATCHETS_MANIFEST} version {} (expected 1)",
            parsed.version
        )));
    }
    let doc = toml_edit::DocumentMut::from_str(head_text)
        .map_err(|err| invalid(format!("invalid TOML in {DEBT_RATCHETS_MANIFEST}: {err}")))?;
    for (section, table) in parsed.sections() {
        if let Some(toml_table) = doc.get(section).and_then(toml_edit::Item::as_table_like) {
            let mut prev_key: Option<&str> = None;
            for (key, _) in toml_table.iter() {
                if key.is_empty() || key.trim() != key {
                    return Err(invalid(format!(
                        "crate key `{key}` in `[{section}]` must be non-empty and trimmed"
                    )));
                }
                if let Some(prev) = prev_key
                    && prev >= key
                {
                    return Err(invalid(format!(
                        "crate keys in `[{section}]` must be strictly sorted: `{prev}` appears before `{key}`"
                    )));
                }
                prev_key = Some(key);
            }
        }
        if let Some((crate_name, _)) = table.iter().find(|(_, ceiling)| **ceiling == 0) {
            return Err(invalid(format!(
                "zero ceiling `{crate_name} = 0` is forbidden in `[{section}]`: omit crates with 0 debt"
            )));
        }
    }
    Ok(parsed)
}

fn check_debt_ratchets_diff(base: Option<&str>, head: Option<&str>) -> RatchetDiff {
    let mut ratchet = RatchetDiff {
        added: Vec::new(),
        invalid: Vec::new(),
    };
    let Some(head_text) = head else {
        if base.is_some() {
            ratchet.invalid.push(Finding::new(
                "debt-ratchets-invalid",
                DEBT_RATCHETS_MANIFEST,
                format!("{DEBT_RATCHETS_MANIFEST} was removed; shrink it rather than deleting it"),
            ));
        }
        return ratchet;
    };
    let head_parsed = match parse_and_validate_debt_ratchets(head_text) {
        Ok(parsed) => parsed,
        Err(finding) => {
            ratchet.invalid.push(finding);
            return ratchet;
        }
    };
    let base_parsed = base
        .and_then(|base_text| toml::from_str::<DebtRatchetsBaseline>(base_text).ok())
        .unwrap_or_default();
    let mut grown = Vec::new();
    for ((section, head_table), (_, base_table)) in head_parsed
        .sections()
        .into_iter()
        .zip(base_parsed.sections())
    {
        for (crate_name, &head_count) in head_table {
            let base_count = base_table.get(crate_name).copied().unwrap_or(0);
            if head_count > base_count {
                grown.push(format!(
                    "{section}.{crate_name} ({base_count} -> {head_count})"
                ));
            }
        }
    }
    if !grown.is_empty() {
        ratchet.added.push(Finding::new(
            "debt-ratchets-grown",
            DEBT_RATCHETS_MANIFEST,
            format!(
                "{} debt ratchet ceiling(s) added or raised ({}); pure shrinks are silent, while additions or loosenings require a `Quality-change: {DEBT_RATCHETS_MANIFEST}: <reason>` trailer",
                grown.len(),
                grown.join(", ")
            ),
        ));
    }
    ratchet
}

/// Prefix for a `Quality-change: manifest:<path>: <reason>` trailer naming a
/// typed TOML bulk-deletion manifest committed at `head`.
const MANIFEST_TRAILER_PREFIX: &str = "manifest:";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkDeletionManifest {
    version: u32,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "optional human-readable rationale in typed bulk-deletion manifests"
    )]
    reason: Option<String>,
    deleted: Vec<String>,
}

/// Parses a bulk-deletion manifest committed at `head`, returning every listed
/// deleted test ID or module prefix. Fails closed on invalid schema or empty
/// list.
fn parse_bulk_deletion_manifest(path: &str, toml_text: &str) -> Result<Vec<String>> {
    let manifest: BulkDeletionManifest = toml::from_str(toml_text)
        .with_context(|| format!("parsing bulk-deletion manifest `{path}`"))?;
    ensure!(
        manifest.version == 1,
        "bulk-deletion manifest `{path}` has unsupported version {}",
        manifest.version
    );
    ensure!(
        !manifest.deleted.is_empty(),
        "bulk-deletion manifest `{path}` lists no deleted tests"
    );
    for entry in &manifest.deleted {
        ensure!(
            !entry.is_empty() && entry.trim() == entry,
            "bulk-deletion manifest `{path}` contains an empty or padded entry `{entry}`"
        );
    }
    Ok(manifest.deleted)
}

/// Whether `pattern` is an allowed module/suite/directory prefix that matches
/// a `deleted-test` subject (never bare `*` or `/`).
fn deleted_test_prefix_matches(pattern: &str, subject: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix("::*") {
        !prefix.is_empty()
            && subject
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with("::"))
    } else if let Some(prefix) = pattern.strip_suffix("::") {
        !prefix.is_empty() && subject.starts_with(pattern)
    } else if let Some(prefix) = pattern.strip_suffix(" > *") {
        !prefix.is_empty()
            && subject
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(" > "))
    } else if let Some(prefix) = pattern.strip_suffix("/*") {
        !prefix.is_empty()
            && subject
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    } else if let Some(prefix) = pattern.strip_suffix('/') {
        !prefix.is_empty() && subject.starts_with(pattern)
    } else {
        false
    }
}

/// Runs `git <args>` in `root` and answers its standard output, a byte that
/// is no UTF-8 replaced: a diff may show a file of any encoding.
fn git(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&crate::git::bytes(root, args)?).into_owned())
}

/// A file at a commit, or `None` when the commit has no such file.
fn file_at(root: &Path, commit: &str, path: &str) -> Result<Option<String>> {
    let object = format!("{commit}:{path}");
    if !crate::git::succeeds(root, &["cat-file", "-e", &object])? {
        return Ok(None);
    }
    git(root, &["show", &object]).map(Some)
}

/// What the `Quality-change` trailers of a change name, and a finding for
/// each trailer that names nothing. `xtask stress select` judges the tests
/// its listings show deleted by them too.
pub(crate) struct Trailers {
    /// What each trailer names when its subject holds no `: `: its text
    /// before the first one.
    named: BTreeSet<String>,
    /// Each trailer whole, `<subject>: <reason>`: a subject may itself hold
    /// `: `, as a Vitest or Playwright test's ID does, so a trailer also
    /// names the subject its text starts with, whole, before a `: ` and a
    /// reason.
    texts: Vec<String>,
    /// Test IDs or module prefixes expanded from `manifest:<path>` trailers
    /// (scoped to `deleted-test` findings only).
    manifest_deleted: BTreeSet<String>,
    invalid: Vec<Finding>,
}

impl Trailers {
    /// The trailers of every commit in `range` (`<base>..<head>`), resolving
    /// any `manifest:<path>` bulk-deletion manifests at `HEAD`.
    pub(crate) fn read(root: &Path, range: &str) -> Result<Self> {
        Self::read_at(root, range, "HEAD")
    }

    /// The trailers of every commit in `range` (`<base>..<head>`), resolving
    /// any `manifest:<path>` bulk-deletion manifests at `head`.
    pub(crate) fn read_at(root: &Path, range: &str, head: &str) -> Result<Self> {
        let log = git(
            root,
            &[
                "log",
                "--format=%(trailers:key=Quality-change,valueonly,unfold)",
                range,
                "--",
            ],
        )?;
        let mut named = BTreeSet::new();
        let mut texts = Vec::new();
        let mut manifest_deleted = BTreeSet::new();
        let mut invalid = Vec::new();
        for trailer in log.lines().map(str::trim).filter(|line| !line.is_empty()) {
            match trailer.split_once(": ") {
                Some((name, reason)) if !name.is_empty() && !reason.trim().is_empty() => {
                    let trimmed_name = name.trim();
                    if let Some(manifest_path) = trimmed_name.strip_prefix(MANIFEST_TRAILER_PREFIX)
                    {
                        let manifest_path = manifest_path.trim();
                        if manifest_path.is_empty() {
                            invalid.push(Finding::new(
                                "invalid-trailer",
                                trailer,
                                "a bulk-deletion manifest trailer is `Quality-change: manifest:<path>: <reason>`",
                            ));
                            continue;
                        }
                        match file_at(root, head, manifest_path)? {
                            Some(contents) => match parse_bulk_deletion_manifest(
                                manifest_path,
                                &contents,
                            ) {
                                Ok(entries) => {
                                    manifest_deleted.extend(entries);
                                }
                                Err(err) => invalid.push(Finding::new(
                                    "invalid-trailer",
                                    trailer,
                                    format!("{err:#}"),
                                )),
                            },
                            None => invalid.push(Finding::new(
                                "invalid-trailer",
                                trailer,
                                format!("bulk-deletion manifest `{manifest_path}` does not exist at {head}"),
                            )),
                        }
                    } else {
                        named.insert(trimmed_name.to_owned());
                        texts.push(trailer.to_owned());
                    }
                }
                _ => invalid.push(Finding::new(
                    "invalid-trailer",
                    trailer,
                    "the trailer is `Quality-change: <file or row>: <reason>`",
                )),
            }
        }
        Ok(Self {
            named,
            texts,
            manifest_deleted,
            invalid,
        })
    }

    /// Whether a trailer names `subject` directly.
    fn names(&self, subject: &str) -> bool {
        self.named.contains(subject)
            || self.texts.iter().any(|text| {
                text.strip_prefix(subject)
                    .and_then(|rest| rest.strip_prefix(": "))
                    .is_some_and(|reason| !reason.trim().is_empty())
            })
    }

    /// Whether a trailer (exact subject, module/suite prefix, or bulk-deletion
    /// manifest entry) accepts `finding`. Prefix patterns and bulk-deletion
    /// manifests are scoped strictly to `deleted-test` findings so gate files
    /// and suppressions can never be wildcard-bypassed.
    fn accepts(&self, finding: &Finding) -> bool {
        if self.names(&finding.subject) {
            return true;
        }
        if finding.kind != "deleted-test" {
            return false;
        }
        if self.manifest_deleted.contains(&finding.subject) {
            return true;
        }
        self.named
            .iter()
            .chain(self.manifest_deleted.iter())
            .any(|pattern| deleted_test_prefix_matches(pattern, &finding.subject))
    }

    /// Splits `flagged` into a `quality-change` note for each finding whose
    /// subject a trailer names, and the findings none names.
    pub(crate) fn judge(&self, flagged: Vec<Finding>) -> (Vec<Finding>, Vec<Finding>) {
        let (accepted, refused): (Vec<Finding>, Vec<Finding>) = flagged
            .into_iter()
            .partition(|finding| self.accepts(finding));
        let accepted = accepted
            .into_iter()
            .map(|finding| {
                Finding::new(
                    "quality-change",
                    finding.subject,
                    format!("a trailer accepts: {}", finding.kind),
                )
            })
            .collect();
        (accepted, refused)
    }
}

/// Validates `head`'s typed protected-files manifest fail-closed and loads the
/// merge base's protected-files list (falling back to the legacy `TESTING.md`
/// Floor bullet only for transition merge bases predating
/// `ci/protected-files.toml`).
fn load_protected_files(
    root: &Path,
    merge_base: &str,
    head: &str,
    base_sections: Option<&register::TestingSections>,
) -> Result<Option<ProtectedFiles>> {
    let head_protected_text = file_at(root, head, PROTECTED_FILES_MANIFEST)?
        .ok_or_else(|| anyhow!("{head} has no {PROTECTED_FILES_MANIFEST}"))?;
    let _head_protected = ProtectedFiles::parse(&head_protected_text)
        .with_context(|| format!("reading {head}'s {PROTECTED_FILES_MANIFEST}"))?;
    match file_at(root, merge_base, PROTECTED_FILES_MANIFEST)? {
        Some(toml_text) => Ok(Some(ProtectedFiles::parse(&toml_text).with_context(
            || format!("reading {merge_base}'s {PROTECTED_FILES_MANIFEST}"),
        )?)),
        None => match base_sections {
            Some(sections) => Ok(Some(sections.legacy_gate_files().with_context(|| {
                format!("reading {merge_base}'s legacy gate-files bullet in {TESTING_FILE}")
            })?)),
            None => Ok(None),
        },
    }
}

pub(crate) fn run(root: &Path, base: &str, head: &str) -> Result<ExitCode> {
    let merge_base = git(root, &["merge-base", base, head])?.trim().to_owned();
    let head_testing = file_at(root, head, TESTING_FILE)?
        .ok_or_else(|| anyhow!("{head} has no {TESTING_FILE}"))?;
    let head_sections = register::read_testing_sections(&head_testing)
        .with_context(|| format!("reading {head}'s {TESTING_FILE} register sections"))?
        .ok_or_else(|| anyhow!("{head}'s {TESTING_FILE} has no Quality register"))?;
    let base_sections = match file_at(root, &merge_base, TESTING_FILE)? {
        Some(testing) => register::read_testing_sections(&testing)
            .with_context(|| format!("reading {merge_base}'s {TESTING_FILE} register sections"))?,
        None => None,
    };
    let base_protected = load_protected_files(root, &merge_base, head, base_sections.as_ref())?;

    let head_manifest_text =
        file_at(root, head, MANIFEST)?.ok_or_else(|| anyhow!("{head} has no {MANIFEST}"))?;
    let head_manifest = register::read_manifest(&head_manifest_text)
        .with_context(|| format!("reading {head}'s {MANIFEST}"))?;
    let base_manifest = match file_at(root, &merge_base, MANIFEST)? {
        Some(toml_text) => Some(
            register::read_manifest(&toml_text)
                .with_context(|| format!("reading {merge_base}'s {MANIFEST}"))?,
        ),
        None => None,
    };

    let unified = git(
        root,
        &[
            "-c",
            "core.quotePath=false",
            "diff",
            "--unified=0",
            "--no-renames",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &merge_base,
            head,
            "--",
        ],
    )?;
    let files = diff::parse(&unified);

    let mut lowered = moves::findings(&files, |path, at_head| {
        file_at(root, if at_head { head } else { &merge_base }, path)
    })?;
    if let Some(base_protected) = &base_protected {
        lowered.extend(
            files
                .iter()
                .filter(|file| {
                    file.existed
                        && file.path != DEBT_RATCHETS_MANIFEST
                        && base_protected.is_gate_file(&file.path)
                })
                .map(|file| {
                    Finding::new(
                        "gate-file-edited",
                        file.path.as_str(),
                        "this is one of the gate's own files; a `Quality-change` trailer naming it records why",
                    )
                }),
        );
    }
    if let Some(base_sections) = &base_sections {
        lowered.extend(register::text_section_findings(
            base_sections,
            &head_sections,
        ));
    }
    if let Some(base_manifest) = &base_manifest {
        lowered.extend(register::manifest_findings(base_manifest, &head_manifest));
    }

    let base_known = file_at(root, &merge_base, known_failures::MANIFEST)?;
    let head_known = file_at(root, head, known_failures::MANIFEST)?;
    let ratchet = known_failures::check_diff(base_known.as_deref(), head_known.as_deref());
    lowered.extend(ratchet.added);

    let base_quarantine = file_at(root, &merge_base, quarantine::LIST)?;
    let head_quarantine = file_at(root, head, quarantine::LIST)?;
    let quarantine_ratchet =
        quarantine::check_diff(base_quarantine.as_deref(), head_quarantine.as_deref());
    lowered.extend(quarantine_ratchet.added);

    let base_copies = file_at(root, &merge_base, COPIES_BASELINE)?;
    let head_copies = file_at(root, head, COPIES_BASELINE)?;
    let copies_ratchet = check_copies_diff(base_copies.as_deref(), head_copies.as_deref());
    lowered.extend(copies_ratchet.added);

    let base_debt = file_at(root, &merge_base, DEBT_RATCHETS_MANIFEST)?;
    let head_debt = file_at(root, head, DEBT_RATCHETS_MANIFEST)?;
    let debt_ratchet = check_debt_ratchets_diff(base_debt.as_deref(), head_debt.as_deref());
    lowered.extend(debt_ratchet.added);

    let trailers = Trailers::read_at(root, &format!("{merge_base}..{head}"), head)?;
    let (accepted, refused) = trailers.judge(lowered);
    let mut findings = trailers.invalid;
    findings.extend(ratchet.invalid);
    findings.extend(quarantine_ratchet.invalid);
    findings.extend(copies_ratchet.invalid);
    findings.extend(debt_ratchet.invalid);
    findings.extend(refused);
    check::note(&accepted);
    Ok(check::report(&findings))
}
