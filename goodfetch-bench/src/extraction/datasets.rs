//! SPDX OSI license allowlist verification, fail-closed pre-ingestion `WCXB`
//! gating, `WebMainBench` (`Apache-2.0`) corpus loading, and Proving ground
//! `answer.paragraphs` multi-paragraph gold scoring (#4673).
//!
//! Size: one concern — extraction dataset license verification, dataset
//! loaders (`WebMainBench`, Proving ground `article.localhost` paragraphs,
//! SPDX-gated optional `WCXB`), and multi-paragraph dataset oracle evaluation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use goodfetch_test_support::{ArticleAnswers, CorpusBlock, CorpusBlockKind, ROUTES};
use serde::{Deserialize, Serialize};

use crate::extraction::{ExtractionCorpusPage, PageQualityScore, score_page};
use crate::proving_ground::ProvingGroundHandle;
use crate::schema::MicroError;

/// Canonical workspace ADR 0018 license allowlist (`license-allowlist.toml`),
/// embedded so dataset SPDX checks never drift from the repository source of truth.
const WORKSPACE_LICENSE_ALLOWLIST_TOML: &str = include_str!("../../../license-allowlist.toml");

/// Host serving the deterministic Proving ground article site (`answer.paragraphs`).
pub const ARTICLE_HOST: &str = "article.localhost";

/// Canonical dataset identifier for `WebMainBench` (`Apache-2.0`).
pub const WEBMAINBENCH_DATASET_ID: &str = "webmainbench";

/// Canonical dataset identifier for optional `WCXB` ingestion checks.
pub const WCXB_DATASET_ID: &str = "wcxb";

/// Canonical dataset identifier for the Proving ground 5-template corpus.
pub const PROVING_GROUND_CORPUS_DATASET_ID: &str = "proving-ground-corpus";

/// Canonical dataset identifier for the Proving ground `article.localhost` paragraph gold.
pub const PROVING_GROUND_ARTICLES_DATASET_ID: &str = "proving-ground-articles";

/// Minimum per-paragraph token recall required to count a gold paragraph as covered.
pub const MIN_PARAGRAPH_TOKEN_RECALL: f64 = 0.50;

/// Minimum fraction of gold paragraphs covered for multi-paragraph oracle acceptance.
pub const MIN_ARTICLE_PARAGRAPH_COVERAGE: f64 = 0.50;

/// Approved OSI license manifest accompanying every ingested extraction dataset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetLicenseManifest {
    /// Stable dataset identifier (`webmainbench`, `proving-ground-articles`, ...).
    pub dataset_id: String,
    /// SPDX license expression (must satisfy the unconditional ADR 0018 OSI allowlist).
    pub spdx_license: String,
    /// Authoritative upstream or local Proving ground source URI.
    pub source_url: String,
    /// Pinned release version, snapshot tag, or commit hash.
    pub version: String,
    /// Optional SHA-256 hex digest of the dataset archive or JSONL file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Optional provenance or audit notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// Typed reason an extraction dataset failed the pre-ingestion SPDX license gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LicenseExclusionReason {
    /// Required `license.toml` / `license.json` manifest was missing or unreadable.
    MissingManifest,
    /// SPDX license expression was empty, malformed, `NONE`, or `NOASSERTION`.
    InvalidSpdxExpression,
    /// License carries a non-commercial (`NC`) restriction, violating OSI compliance.
    NonCommercial,
    /// License is not on the unconditional ADR 0018 OSI commercial allowlist.
    NotOnOsiAllowlist,
}

/// Auditable record emitted whenever an optional dataset (such as `WCXB`) is
/// skipped prior to download or vendoring by the fail-closed SPDX gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetExclusionNote {
    /// Identifier of the excluded dataset (for example `"wcxb"`).
    pub dataset_id: String,
    /// Raw SPDX license string observed before exclusion (`None` when manifest missing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_spdx: Option<String>,
    /// Typed classification of why the dataset was excluded.
    pub reason: LicenseExclusionReason,
    /// Human-readable exclusion note recorded in JSON and Markdown reports.
    pub detail: String,
    /// Always `false` when the pre-ingestion gate skips a dataset prior to download/vendoring.
    pub download_attempted: bool,
}

/// Result of the pre-ingestion SPDX license gate for optional `WCXB` evaluation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SpdxGateDecision {
    /// Dataset carries a verified commercial-compatible OSI license from `license-allowlist.toml`.
    Approved(DatasetLicenseManifest),
    /// Dataset was skipped prior to download or vendoring with an explicit recorded exclusion note.
    Excluded(DatasetExclusionNote),
}

/// Input to [`gate_optional_wcxb_ingestion`], inspected strictly before any
/// download, vendoring, or payload file read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WcxbCandidate {
    /// Already-loaded license metadata stub inspected prior to downloading any dataset archive.
    Manifest(DatasetLicenseManifest),
    /// Path to a local `license.toml` / `license.json` manifest file or directory containing one.
    Path(PathBuf),
}

#[derive(Deserialize)]
struct WorkspaceAllowlistFile {
    license: Vec<WorkspaceAllowlistEntry>,
}

#[derive(Deserialize)]
struct WorkspaceAllowlistEntry {
    id: String,
    #[serde(default)]
    only: Option<toml::Value>,
}

/// Returns the set of unconditional approved OSI SPDX license identifiers
/// parsed directly from the repository's `license-allowlist.toml` (ADR 0018).
///
/// Entries scoped with `only = ...` (for example `compiled-filter-lists` or
/// single-package npm/Python exceptions) are excluded so extraction datasets
/// may only use unconditionally approved permissive OSI licenses.
#[must_use]
pub fn approved_osi_dataset_licenses() -> BTreeSet<String> {
    let parsed: WorkspaceAllowlistFile = toml::from_str(WORKSPACE_LICENSE_ALLOWLIST_TOML)
        .expect("invariant: embedded license-allowlist.toml must parse as valid TOML");
    parsed
        .license
        .into_iter()
        .filter(|entry| entry.only.is_none())
        .map(|entry| entry.id)
        .collect()
}

/// Returns the built-in OSI license manifest for Goodfetch's own seed-derived,
/// copyright-free Proving ground extraction datasets (`CC0-1.0`).
#[must_use]
pub fn proving_ground_dataset_manifest(dataset_id: &str) -> DatasetLicenseManifest {
    DatasetLicenseManifest {
        dataset_id: dataset_id.to_owned(),
        spdx_license: "CC0-1.0".to_owned(),
        source_url: format!("proving-ground://{dataset_id}"),
        version: "seed-derived".to_owned(),
        sha256: None,
        notes: Some(
            "Deterministic copyright-free synthetic corpus generated locally by Goodfetch Proving ground."
                .to_owned(),
        ),
    }
}

/// Verifies an SPDX license expression against the repository's unconditional
/// OSI commercial allowlist (`license-allowlist.toml`).
///
/// Supports compound `OR` / `AND` expressions and balanced parentheses:
/// - `A AND B` requires every conjunct to be approved.
/// - `A OR B` succeeds if at least one disjunct is approved.
/// - Any non-commercial (`-NC`, `NC-`, `NonCommercial`) identifier is classified
///   as [`LicenseExclusionReason::NonCommercial`].
/// - Empty strings, `NONE`, `NOASSERTION`, or unbalanced parentheses fail closed
///   with [`LicenseExclusionReason::InvalidSpdxExpression`].
///
/// # Errors
///
/// Returns `(LicenseExclusionReason, String)` explaining why the expression is rejected.
pub fn verify_spdx_expression_osi_commercial(
    spdx: &str,
) -> Result<(), (LicenseExclusionReason, String)> {
    let trimmed = spdx.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("NONE")
        || trimmed.eq_ignore_ascii_case("NOASSERTION")
    {
        return Err((
            LicenseExclusionReason::InvalidSpdxExpression,
            format!("SPDX expression `{trimmed}` is empty or unasserted"),
        ));
    }
    let allowlist = approved_osi_dataset_licenses();
    evaluate_spdx_or(trimmed, &allowlist)
}

fn evaluate_spdx_or(
    expr: &str,
    allowlist: &BTreeSet<String>,
) -> Result<(), (LicenseExclusionReason, String)> {
    let expr = strip_outer_parens(expr)?;
    let branches = split_top_level_operator(expr, "OR")?;
    let mut first_nc: Option<String> = None;
    let mut first_err: Option<(LicenseExclusionReason, String)> = None;
    for branch in branches {
        match evaluate_spdx_and(branch, allowlist) {
            Ok(()) => return Ok(()),
            Err((reason, msg)) => {
                if reason == LicenseExclusionReason::NonCommercial && first_nc.is_none() {
                    first_nc = Some(msg.clone());
                }
                if first_err.is_none() {
                    first_err = Some((reason, msg));
                }
            }
        }
    }
    if let Some(nc_msg) = first_nc {
        return Err((LicenseExclusionReason::NonCommercial, nc_msg));
    }
    Err(first_err.unwrap_or_else(|| {
        (
            LicenseExclusionReason::InvalidSpdxExpression,
            format!("empty SPDX expression `{expr}`"),
        )
    }))
}

fn evaluate_spdx_and(
    expr: &str,
    allowlist: &BTreeSet<String>,
) -> Result<(), (LicenseExclusionReason, String)> {
    let expr = strip_outer_parens(expr)?;
    let terms = split_top_level_operator(expr, "AND")?;
    for term in terms {
        let term = strip_outer_parens(term)?;
        if term.is_empty() {
            return Err((
                LicenseExclusionReason::InvalidSpdxExpression,
                format!("empty term in SPDX expression `{expr}`"),
            ));
        }
        // Handle nested OR inside parentheses after stripping.
        if contains_top_level_operator(term, "OR")? {
            evaluate_spdx_or(term, allowlist)?;
            continue;
        }
        if is_non_commercial_identifier(term) {
            return Err((
                LicenseExclusionReason::NonCommercial,
                format!("SPDX license `{term}` carries a non-commercial (NC) restriction"),
            ));
        }
        if term.eq_ignore_ascii_case("NONE") || term.eq_ignore_ascii_case("NOASSERTION") {
            return Err((
                LicenseExclusionReason::InvalidSpdxExpression,
                format!("SPDX term `{term}` is unasserted"),
            ));
        }
        if !allowlist.contains(term) {
            return Err((
                LicenseExclusionReason::NotOnOsiAllowlist,
                format!(
                    "SPDX license `{term}` is not in Goodfetch's approved OSI license allowlist (`license-allowlist.toml`)"
                ),
            ));
        }
    }
    Ok(())
}

fn strip_outer_parens(raw: &str) -> Result<&str, (LicenseExclusionReason, String)> {
    let mut s = raw.trim();
    loop {
        if !s.starts_with('(') {
            break;
        }
        let mut depth = 0i32;
        let mut wraps_entire = false;
        for (idx, ch) in s.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth < 0 {
                        return Err((
                            LicenseExclusionReason::InvalidSpdxExpression,
                            format!("unbalanced parentheses in SPDX expression `{raw}`"),
                        ));
                    }
                    if depth == 0 {
                        wraps_entire = idx + ch.len_utf8() == s.len();
                        break;
                    }
                }
                _ => {}
            }
        }
        if depth != 0 {
            return Err((
                LicenseExclusionReason::InvalidSpdxExpression,
                format!("unbalanced parentheses in SPDX expression `{raw}`"),
            ));
        }
        if wraps_entire {
            s = s[1..s.len() - 1].trim();
        } else {
            break;
        }
    }
    Ok(s)
}

fn contains_top_level_operator(
    expr: &str,
    operator: &str,
) -> Result<bool, (LicenseExclusionReason, String)> {
    Ok(split_top_level_operator(expr, operator)?.len() > 1)
}

fn split_top_level_operator<'a>(
    expr: &'a str,
    operator: &str,
) -> Result<Vec<&'a str>, (LicenseExclusionReason, String)> {
    let mut parts = Vec::new();
    let bytes = expr.as_bytes();
    let op_bytes = operator.as_bytes();
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth < 0 {
                    return Err((
                        LicenseExclusionReason::InvalidSpdxExpression,
                        format!("unbalanced parentheses in SPDX expression `{expr}`"),
                    ));
                }
                i += 1;
            }
            _ => {
                if depth == 0
                    && i + op_bytes.len() <= bytes.len()
                    && bytes[i..i + op_bytes.len()].eq_ignore_ascii_case(op_bytes)
                    && i > 0
                    && bytes[i - 1].is_ascii_whitespace()
                    && i + op_bytes.len() < bytes.len()
                    && bytes[i + op_bytes.len()].is_ascii_whitespace()
                {
                    parts.push(expr[start..i].trim());
                    i += op_bytes.len();
                    start = i;
                } else {
                    i += 1;
                }
            }
        }
    }
    if depth != 0 {
        return Err((
            LicenseExclusionReason::InvalidSpdxExpression,
            format!("unbalanced parentheses in SPDX expression `{expr}`"),
        ));
    }
    parts.push(expr[start..].trim());
    Ok(parts)
}

fn is_non_commercial_identifier(term: &str) -> bool {
    let upper = term.to_ascii_uppercase();
    upper.contains("NONCOMMERCIAL")
        || upper.contains("NON-COMMERCIAL")
        || upper
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|segment| segment == "NC")
}

/// Validates a [`DatasetLicenseManifest`] against the unconditional ADR 0018
/// OSI license allowlist, failing closed with a structured [`DatasetExclusionNote`].
///
/// # Errors
///
/// Returns [`DatasetExclusionNote`] when `dataset_id` is empty or `spdx_license`
/// is non-OSI, non-commercial (`NC`), or invalid.
pub fn verify_dataset_license_manifest(
    manifest: &DatasetLicenseManifest,
) -> Result<(), DatasetExclusionNote> {
    if manifest.dataset_id.trim().is_empty() {
        return Err(DatasetExclusionNote {
            dataset_id: "unknown".to_owned(),
            declared_spdx: Some(manifest.spdx_license.clone()),
            reason: LicenseExclusionReason::InvalidSpdxExpression,
            detail: "dataset license manifest must declare a non-empty `dataset_id`".to_owned(),
            download_attempted: false,
        });
    }
    verify_spdx_expression_osi_commercial(&manifest.spdx_license).map_err(|(reason, detail)| {
        DatasetExclusionNote {
            dataset_id: manifest.dataset_id.clone(),
            declared_spdx: Some(manifest.spdx_license.clone()),
            reason,
            detail,
            download_attempted: false,
        }
    })
}

/// Loads a [`DatasetLicenseManifest`] from a manifest file (`license.toml` /
/// `license.json`) or a dataset directory containing one.
///
/// # Errors
///
/// Returns [`MicroError`] if no manifest exists or parsing fails.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous dataset license manifest inspection runs before any ingestion or download"
)]
pub fn load_dataset_license_manifest(path: &Path) -> Result<DatasetLicenseManifest, MicroError> {
    let manifest_path = resolve_license_manifest_path(path).ok_or_else(|| {
        MicroError::InvalidArgument(format!(
            "extraction dataset `{}` is missing required OSI license manifest (`license.toml` or `license.json`)",
            path.display()
        ))
    })?;
    let raw = std::fs::read_to_string(&manifest_path).map_err(|source| MicroError::Io {
        context: format!(
            "reading dataset license manifest `{}`",
            manifest_path.display()
        ),
        source,
    })?;
    let is_json = manifest_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
    if is_json {
        serde_json::from_str(&raw).map_err(|source| MicroError::Json {
            context: format!(
                "parsing dataset license manifest `{}`",
                manifest_path.display()
            ),
            source,
        })
    } else {
        toml::from_str(&raw).map_err(|err| {
            MicroError::InvalidArgument(format!(
                "parsing TOML dataset license manifest `{}`: {err}",
                manifest_path.display()
            ))
        })
    }
}

pub(crate) fn resolve_license_manifest_path(path: &Path) -> Option<PathBuf> {
    if path.is_dir() {
        for name in ["license.toml", "license.json"] {
            let candidate = path.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        return None;
    }
    if path.is_file() {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if file_name.eq_ignore_ascii_case("license.toml")
            || file_name.eq_ignore_ascii_case("license.json")
            || path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("toml"))
        {
            return Some(path.to_path_buf());
        }
        if let Some(parent) = path.parent() {
            for name in ["license.toml", "license.json"] {
                let sibling = parent.join(name);
                if sibling.is_file() {
                    return Some(sibling);
                }
            }
        }
    }
    None
}

/// Runs the explicit pre-ingestion SPDX license verification gate for optional
/// `WCXB` dataset ingestion **before** any download, vendoring, or payload read.
///
/// - If `WCXB` carries a non-OSI or non-commercial (`NC`) license, or lacks a
///   valid manifest, returns [`SpdxGateDecision::Excluded`] with a recorded
///   [`DatasetExclusionNote`] (`download_attempted = false`) so scoring proceeds
///   cleanly on `WebMainBench` (`Apache-2.0`) and Proving ground `answer.paragraphs`.
/// - Only if `WCXB` carries an unconditionally approved OSI license from
///   `license-allowlist.toml` does this return [`SpdxGateDecision::Approved`].
#[must_use]
pub fn gate_optional_wcxb_ingestion(candidate: &WcxbCandidate) -> SpdxGateDecision {
    let manifest = match candidate {
        WcxbCandidate::Manifest(m) => m.clone(),
        WcxbCandidate::Path(path) => match load_dataset_license_manifest(path) {
            Ok(m) => m,
            Err(err) => {
                return SpdxGateDecision::Excluded(DatasetExclusionNote {
                    dataset_id: WCXB_DATASET_ID.to_owned(),
                    declared_spdx: None,
                    reason: LicenseExclusionReason::MissingManifest,
                    detail: format!(
                        "skipped optional WCXB before download or vendoring: {err}; scoring continues with WebMainBench and Proving ground paragraph gold"
                    ),
                    download_attempted: false,
                });
            }
        },
    };

    match verify_dataset_license_manifest(&manifest) {
        Ok(()) => SpdxGateDecision::Approved(manifest),
        Err(mut note) => {
            if note.dataset_id.trim().is_empty() || note.dataset_id == "unknown" {
                WCXB_DATASET_ID.clone_into(&mut note.dataset_id);
            }
            note.detail = format!(
                "skipped optional `{}` before download or vendoring: {}; scoring continues cleanly with WebMainBench (Apache-2.0) and Proving ground paragraph gold",
                note.dataset_id, note.detail
            );
            note.download_attempted = false;
            SpdxGateDecision::Excluded(note)
        }
    }
}

#[derive(Deserialize)]
struct WebMainBenchRow {
    #[serde(default)]
    track_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    title: Option<String>,
    html: String,
    #[serde(default)]
    groundtruth_content: Option<String>,
    #[serde(default)]
    main_content: Option<String>,
    #[serde(default)]
    paragraphs: Vec<String>,
    #[serde(default)]
    boilerplate: Vec<String>,
    #[serde(default)]
    template: Option<String>,
    #[serde(default)]
    meta: Option<WebMainBenchMeta>,
}

#[derive(Deserialize)]
struct WebMainBenchMeta {
    #[serde(default)]
    level: Option<String>,
}

/// Loads a `WebMainBench` (`Apache-2.0`) multi-paragraph extraction dataset from
/// a directory or `.jsonl` file, enforcing an explicit approved OSI
/// [`DatasetLicenseManifest`] **before** reading any HTML or ground-truth data.
///
/// Accepts either:
/// - A directory containing `license.toml` (or `license.json`) plus one or more
///   `*.jsonl` files, or
/// - A `.jsonl` file with a sibling `license.toml` (or `license.json`).
///
/// # Errors
///
/// Fails closed with [`MicroError`] if the license manifest is missing, carries a
/// non-OSI or non-commercial (`NC`) SPDX expression, or if any JSONL page entry
/// is malformed or lacks ground-truth paragraphs.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous WebMainBench corpus loading runs outside any Tokio runtime"
)]
pub fn load_webmainbench_corpus(
    path: &Path,
) -> Result<(DatasetLicenseManifest, Vec<ExtractionCorpusPage>), MicroError> {
    if !path.exists() {
        return Err(MicroError::InvalidArgument(format!(
            "WebMainBench path `{}` does not exist",
            path.display()
        )));
    }

    let manifest = load_dataset_license_manifest(path)?;
    if let Err(exclusion) = verify_dataset_license_manifest(&manifest) {
        return Err(MicroError::InvalidArgument(format!(
            "refusing to ingest extraction dataset `{}`: {}",
            exclusion.dataset_id, exclusion.detail
        )));
    }

    let jsonl_files = collect_webmainbench_jsonl_files(path)?;
    if jsonl_files.is_empty() {
        return Err(MicroError::InvalidArgument(format!(
            "WebMainBench directory `{}` contains no `*.jsonl` dataset files",
            path.display()
        )));
    }

    let mut pages = Vec::new();
    for file in jsonl_files {
        let raw = std::fs::read_to_string(&file).map_err(|source| MicroError::Io {
            context: format!("reading WebMainBench JSONL `{}`", file.display()),
            source,
        })?;
        for (line_idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let row: WebMainBenchRow =
                serde_json::from_str(trimmed).map_err(|source| MicroError::Json {
                    context: format!(
                        "parsing WebMainBench JSONL `{}` line {}",
                        file.display(),
                        line_idx + 1
                    ),
                    source,
                })?;
            let page = convert_webmainbench_row(&manifest.dataset_id, row, &file, line_idx + 1)?;
            pages.push(page);
        }
    }

    if pages.is_empty() {
        return Err(MicroError::InvalidArgument(format!(
            "WebMainBench dataset `{}` contains zero pages",
            path.display()
        )));
    }

    Ok((manifest, pages))
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous directory scan for WebMainBench JSONL files"
)]
fn collect_webmainbench_jsonl_files(path: &Path) -> Result<Vec<PathBuf>, MicroError> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files = Vec::new();
    let entries = std::fs::read_dir(path).map_err(|source| MicroError::Io {
        context: format!("listing WebMainBench directory `{}`", path.display()),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| MicroError::Io {
            context: format!("iterating WebMainBench directory `{}`", path.display()),
            source,
        })?;
        let child = entry.path();
        if child.is_file()
            && child
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        {
            files.push(child);
        }
    }
    files.sort();
    Ok(files)
}

fn convert_webmainbench_row(
    dataset_id: &str,
    row: WebMainBenchRow,
    file: &Path,
    line_num: usize,
) -> Result<ExtractionCorpusPage, MicroError> {
    let blocks = if !row.paragraphs.is_empty() {
        row.paragraphs
            .into_iter()
            .map(|p| strip_markdown_targets(&p))
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .map(|text| CorpusBlock {
                kind: CorpusBlockKind::Paragraph,
                text,
            })
            .collect::<Vec<_>>()
    } else if let Some(content) = row
        .groundtruth_content
        .as_deref()
        .or(row.main_content.as_deref())
    {
        split_markdown_paragraphs(content)
    } else {
        Vec::new()
    };

    if blocks.is_empty() {
        return Err(MicroError::InvalidArgument(format!(
            "WebMainBench `{}` line {line_num} has empty ground-truth paragraphs",
            file.display()
        )));
    }

    let level = row
        .template
        .or_else(|| row.meta.and_then(|m| m.level))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "default".to_owned());
    let template = if level.starts_with("webmainbench:") {
        level
    } else {
        format!("webmainbench:{level}")
    };

    let path_id = row
        .path
        .or(row.track_id)
        .or(row.id)
        .or(row.url)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("/webmainbench/line-{line_num}"));

    Ok(ExtractionCorpusPage {
        path: path_id,
        template,
        title: row.title.unwrap_or_default(),
        html: row.html,
        blocks,
        boilerplate: row.boilerplate,
        dataset: dataset_id.to_owned(),
    })
}

/// Converts `WebMainBench` Markdown ground truth into plain-text paragraph blocks,
/// preserving visible link/image text while dropping target URLs and heading markers.
#[must_use]
pub fn split_markdown_paragraphs(markdown: &str) -> Vec<CorpusBlock> {
    let cleaned = strip_markdown_targets(markdown);
    let mut paragraphs = Vec::new();
    let mut current = Vec::new();
    for line in cleaned.lines() {
        let trimmed = line.trim().trim_start_matches('#').trim();
        if trimmed.is_empty() {
            if !current.is_empty() {
                paragraphs.push(CorpusBlock {
                    kind: CorpusBlockKind::Paragraph,
                    text: current.join(" "),
                });
                current.clear();
            }
        } else {
            current.push(trimmed.to_owned());
        }
    }
    if !current.is_empty() {
        paragraphs.push(CorpusBlock {
            kind: CorpusBlockKind::Paragraph,
            text: current.join(" "),
        });
    }
    paragraphs
}

/// Strips Markdown link/image URL targets (`[label](url)` -> `label`,
/// `![alt](url)` -> `alt`) so word-level precision/recall evaluates visible prose.
fn strip_markdown_targets(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        let is_image = chars[i] == '!' && i + 1 < chars.len() && chars[i + 1] == '[';
        let is_link = chars[i] == '[';
        if is_image || is_link {
            let label_start = if is_image { i + 2 } else { i + 1 };
            if let Some(close_bracket) = find_char_from(&chars, label_start, ']')
                && close_bracket + 1 < chars.len()
                && chars[close_bracket + 1] == '('
                && let Some(close_paren) = find_char_from(&chars, close_bracket + 2, ')')
            {
                for &ch in &chars[label_start..close_bracket] {
                    out.push(ch);
                }
                i = close_paren + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn find_char_from(chars: &[char], start: usize, needle: char) -> Option<usize> {
    (start..chars.len()).find(|&idx| chars[idx] == needle)
}

/// Loads the Proving ground `article.localhost` multi-paragraph gold pages
/// backed by `/article-answers/<pages>` (`ArticleAnswer::paragraphs`).
///
/// # Errors
///
/// Returns [`MicroError`] if the Proving ground fails to serve answers or HTML.
pub fn load_proving_ground_article_corpus(
    pg: &ProvingGroundHandle,
    pages: u64,
) -> Result<Vec<ExtractionCorpusPage>, MicroError> {
    let answers_path = format!("{}/{pages}", ROUTES.article_answers);
    let answers: ArticleAnswers = pg.get_json(&answers_path)?;
    if answers.pages.is_empty() {
        return Err(MicroError::WorkerFailed {
            brick: "extraction".to_owned(),
            detail: format!("proving-ground `{answers_path}` returned zero article pages"),
        });
    }
    let paths: Vec<String> = answers.pages.iter().map(|p| p.path.clone()).collect();
    let htmls = pg.fetch_html_batch(ARTICLE_HOST, &paths)?;
    let boilerplate = answers.boilerplate;
    let corpus = answers
        .pages
        .into_iter()
        .zip(htmls)
        .map(|(answer, html)| {
            let blocks = crate::extraction::article_reference_blocks(&answer);
            ExtractionCorpusPage {
                path: answer.path,
                template: "proving-ground:article".to_owned(),
                title: answer.title,
                html,
                blocks,
                boilerplate: boilerplate.clone(),
                dataset: PROVING_GROUND_ARTICLES_DATASET_ID.to_owned(),
            }
        })
        .collect();
    Ok(corpus)
}

/// Scores an extracted plain-text candidate against a `WebMainBench` or local
/// multi-paragraph [`ExtractionCorpusPage`].
#[must_use]
pub fn score_webmainbench_page(
    predicted_text: &str,
    page: &ExtractionCorpusPage,
) -> PageQualityScore {
    score_page(predicted_text, &page.blocks)
}

/// Per-page verdict produced by [`verify_multi_paragraph_dataset`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MultiParagraphPageVerdict {
    /// Page path or `track_id`.
    pub path: String,
    /// Dataset origin (`webmainbench`, `proving-ground-articles`, ...).
    pub dataset: String,
    /// Deterministic token precision, recall, F1, ROUGE-LSum, and paragraph coverage.
    pub score: PageQualityScore,
    /// Whether this page passed the multi-paragraph extraction oracle.
    pub passed: bool,
    /// Failure explanation when `passed == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

/// Aggregated Level 1 / Level 3 multi-paragraph extraction oracle verdict over
/// a gold dataset (`WebMainBench` `Apache-2.0` and/or Proving ground `answer.paragraphs`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MultiParagraphOracleReport {
    /// Dataset identifier(s) evaluated.
    pub dataset_id: String,
    /// Total gold pages expected.
    pub expected_pages: usize,
    /// Pages passing the multi-paragraph extraction oracle.
    pub verified_pages: usize,
    /// Deterministic micro-averaged token precision across all pages.
    pub micro_precision: f64,
    /// Deterministic micro-averaged token recall across all pages.
    pub micro_recall: f64,
    /// Deterministic micro-averaged token F1 across all pages.
    pub micro_f1: f64,
    /// Mean per-page token F1 across all pages.
    pub macro_f1: f64,
    /// Mean per-page ROUGE-LSum across all pages.
    pub macro_rouge_lsum: f64,
    /// Mean per-page paragraph coverage across all pages.
    pub mean_paragraph_coverage: f64,
    /// Individual page scores and pass/fail verdicts.
    pub pages: Vec<MultiParagraphPageVerdict>,
    /// True only when `expected_pages > 0` and every gold page passes the oracle.
    pub ok: bool,
}

/// Evaluates extracted Main content for every page in `pages` against multi-paragraph
/// gold truth (`WebMainBench` and/or Proving ground `answer.paragraphs`), failing on
/// missing pages, partial title-only extractions, single-paragraph truncations, or
/// leaked boilerplate markers.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "page counts and token sums fit cleanly within f64 mantissa"
)]
pub fn verify_multi_paragraph_dataset(
    dataset_id: &str,
    pages: &[ExtractionCorpusPage],
    extracted_by_path: &BTreeMap<String, String>,
) -> MultiParagraphOracleReport {
    let mut verdicts = Vec::with_capacity(pages.len());
    let mut verified_pages = 0usize;
    let mut matched_total = 0u64;
    let mut pred_total = 0u64;
    let mut gold_total = 0u64;
    let mut f1_sum = 0.0_f64;
    let mut rouge_sum = 0.0_f64;
    let mut cov_sum = 0.0_f64;

    for page in pages {
        let Some(candidate) = extracted_by_path.get(&page.path) else {
            let empty_score = score_page("", &page.blocks);
            gold_total = gold_total.saturating_add(empty_score.gold_tokens);
            verdicts.push(MultiParagraphPageVerdict {
                path: page.path.clone(),
                dataset: page.dataset.clone(),
                score: empty_score,
                passed: false,
                failure_reason: Some(format!("{}: missing extracted Main content", page.path)),
            });
            continue;
        };

        let score = score_page(candidate, &page.blocks);
        matched_total = matched_total.saturating_add(score.matched_tokens);
        pred_total = pred_total.saturating_add(score.pred_tokens);
        gold_total = gold_total.saturating_add(score.gold_tokens);
        f1_sum += score.f1;
        rouge_sum += score.rouge_lsum;
        cov_sum += score.paragraph_coverage;

        let leaked = page
            .boilerplate
            .iter()
            .find(|marker| !marker.is_empty() && candidate.contains(marker.as_str()));

        let (passed, failure_reason) = if let Some(marker) = leaked {
            (
                false,
                Some(format!(
                    "{}: leaked boilerplate marker `{marker}`",
                    page.path
                )),
            )
        } else if !score.meets_article_oracle() {
            (
                false,
                Some(format!(
                    "{}: failed multi-paragraph oracle (precision={:.4}, recall={:.4}, f1={:.4}, paragraphs={}/{})",
                    page.path,
                    score.precision,
                    score.recall,
                    score.f1,
                    score.covered_paragraphs,
                    score.gold_paragraphs
                )),
            )
        } else {
            verified_pages += 1;
            (true, None)
        };

        verdicts.push(MultiParagraphPageVerdict {
            path: page.path.clone(),
            dataset: page.dataset.clone(),
            score,
            passed,
            failure_reason,
        });
    }

    let (micro_precision, micro_recall, micro_f1) =
        crate::extraction::precision_recall_f1(matched_total, pred_total, gold_total);
    let denom = pages.len().max(1) as f64;
    let ok = !pages.is_empty() && verified_pages == pages.len();

    MultiParagraphOracleReport {
        dataset_id: dataset_id.to_owned(),
        expected_pages: pages.len(),
        verified_pages,
        micro_precision,
        micro_recall,
        micro_f1,
        macro_f1: f1_sum / denom,
        macro_rouge_lsum: rouge_sum / denom,
        mean_paragraph_coverage: cov_sum / denom,
        pages: verdicts,
        ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approved_osi_allowlist_contains_apache_and_mit_and_excludes_copyleft_and_nc() {
        let allowlist = approved_osi_dataset_licenses();
        assert!(allowlist.contains("Apache-2.0"));
        assert!(allowlist.contains("MIT"));
        assert!(allowlist.contains("BSD-3-Clause"));
        assert!(allowlist.contains("CC0-1.0"));
        assert!(!allowlist.contains("AGPL-3.0-only"));
        assert!(!allowlist.contains("GPL-3.0-only"));
        assert!(!allowlist.contains("CC-BY-NC-4.0"));
        assert!(!allowlist.contains("CC-BY-SA-4.0"));
    }

    #[test]
    fn spdx_verifier_handles_osi_expressions_nc_and_disallowed_licenses() {
        assert!(verify_spdx_expression_osi_commercial("Apache-2.0").is_ok());
        assert!(verify_spdx_expression_osi_commercial("MIT OR Apache-2.0").is_ok());
        assert!(verify_spdx_expression_osi_commercial("(MIT AND BSD-3-Clause)").is_ok());
        assert!(verify_spdx_expression_osi_commercial("CC-BY-NC-4.0 OR Apache-2.0").is_ok());

        let (reason, _) = verify_spdx_expression_osi_commercial("CC-BY-NC-4.0")
            .expect_err("CC-BY-NC-4.0 must be rejected");
        assert_eq!(reason, LicenseExclusionReason::NonCommercial);

        let (reason, _) = verify_spdx_expression_osi_commercial("CC-BY-NC-SA-4.0")
            .expect_err("CC-BY-NC-SA-4.0 must be rejected");
        assert_eq!(reason, LicenseExclusionReason::NonCommercial);

        let (reason, _) = verify_spdx_expression_osi_commercial("Apache-2.0 AND CC-BY-NC-4.0")
            .expect_err("AND with NC must be rejected");
        assert_eq!(reason, LicenseExclusionReason::NonCommercial);

        let (reason, _) = verify_spdx_expression_osi_commercial("AGPL-3.0-only")
            .expect_err("AGPL must be rejected");
        assert_eq!(reason, LicenseExclusionReason::NotOnOsiAllowlist);

        let (reason, _) = verify_spdx_expression_osi_commercial("NOASSERTION")
            .expect_err("NOASSERTION must fail closed");
        assert_eq!(reason, LicenseExclusionReason::InvalidSpdxExpression);

        let (reason, _) = verify_spdx_expression_osi_commercial("(Apache-2.0")
            .expect_err("unbalanced parens must fail closed");
        assert_eq!(reason, LicenseExclusionReason::InvalidSpdxExpression);
    }

    #[test]
    fn wcxb_gate_excludes_non_commercial_and_non_osi_without_download() {
        let nc_manifest = DatasetLicenseManifest {
            dataset_id: WCXB_DATASET_ID.to_owned(),
            spdx_license: "CC-BY-NC-4.0".to_owned(),
            source_url: "https://example.invalid/wcxb".to_owned(),
            version: "2026-05".to_owned(),
            sha256: None,
            notes: None,
        };
        let decision = gate_optional_wcxb_ingestion(&WcxbCandidate::Manifest(nc_manifest));
        match decision {
            SpdxGateDecision::Excluded(note) => {
                assert_eq!(note.dataset_id, "wcxb");
                assert_eq!(note.declared_spdx.as_deref(), Some("CC-BY-NC-4.0"));
                assert_eq!(note.reason, LicenseExclusionReason::NonCommercial);
                assert!(!note.download_attempted);
                assert!(note.detail.contains("WebMainBench"));
            }
            SpdxGateDecision::Approved(_) => panic!("NC WCXB must never be approved"),
        }

        let osi_manifest = DatasetLicenseManifest {
            dataset_id: WCXB_DATASET_ID.to_owned(),
            spdx_license: "Apache-2.0".to_owned(),
            source_url: "https://example.invalid/wcxb-osi".to_owned(),
            version: "2026-05".to_owned(),
            sha256: None,
            notes: None,
        };
        assert!(matches!(
            gate_optional_wcxb_ingestion(&WcxbCandidate::Manifest(osi_manifest)),
            SpdxGateDecision::Approved(_)
        ));
    }

    #[test]
    fn markdown_paragraph_splitter_strips_link_and_image_targets() {
        let blocks = split_markdown_paragraphs(
            "# Heading Title\n\nFirst [anchored](https://example.test/a) paragraph.\n\nSecond ![diagram](https://example.test/img.png) paragraph.",
        );
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].text, "Heading Title");
        assert_eq!(blocks[1].text, "First anchored paragraph.");
        assert_eq!(blocks[2].text, "Second diagram paragraph.");
    }
}
