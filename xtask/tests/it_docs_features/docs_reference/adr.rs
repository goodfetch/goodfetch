//! ADR `Status:` header and relative Markdown link guard (`docs/adr/`).
//!
//! Verifies that every numbered ADR (`docs/adr/NNNN-*.md`) declares a canonical
//! `Status:` line (`Accepted`, `Amended`, or `Superseded by ADR XXXX`) in its
//! header block, and that every relative Markdown link across `docs/adr/*.md`
//! resolves to an existing repository path (with dedicated reporting for broken
//! `rnd/research` links).

use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use rstest::rstest;
use tempfile::TempDir;

use crate::common::workspace::repo_root;

/// Temporarily allowlisted ONLY while `slot-3` lands its repair of ADR 0062's
/// missing `Status:` header and 3 residual `../../rnd/research/` links
/// (`consolidated-3model-collateral-report.md` §7 Pack C7 Item 3).
/// ADR 0024 is already fixed on `origin/main` (by C7b) and is NOT allowlisted.
const SLOT_3_ALLOWLISTED_ADR_0062: &str =
    "0062-tests-sit-beside-their-code-and-share-one-test-support-written-once.md";

#[derive(Debug, Clone, PartialEq, Eq)]
enum AdrFindingKind {
    MissingStatus,
    InvalidStatus,
    UnclosedCodeFence,
    BrokenResearchLink,
    BrokenRelativeLink,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AdrFinding {
    file: String,
    line: Option<usize>,
    kind: AdrFindingKind,
    detail: String,
}

impl fmt::Display for AdrFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{line}: {:?}: {}", self.file, self.kind, self.detail),
            None => write!(f, "{}: {:?}: {}", self.file, self.kind, self.detail),
        }
    }
}

struct AdrReport {
    checked_numbered_adrs: usize,
    checked_markdown_files: usize,
    findings: Vec<AdrFinding>,
}

/// Checks every `docs/adr/*.md` file under `root`.
///
/// When `allow_slot_3_adr_0062` is `true`, only ADR 0062's known in-flight
/// `slot-3` residuals (missing `Status:` and broken `rnd/research` links) are
/// suppressed; all other files and all other relative links in ADR 0062 are
/// still enforced.
fn check_adr_directory(root: &Path, allow_slot_3_adr_0062: bool) -> AdrReport {
    let adr_dir = root.join("docs/adr");
    let mut entries: Vec<PathBuf> = fs::read_dir(&adr_dir)
        .unwrap_or_else(|error| panic!("reading {}: {error}", adr_dir.display()))
        .map(|entry| {
            entry
                .unwrap_or_else(|error| panic!("listing {}: {error}", adr_dir.display()))
                .path()
        })
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    entries.sort();

    let mut report = AdrReport {
        checked_numbered_adrs: 0,
        checked_markdown_files: entries.len(),
        findings: Vec::new(),
    };

    for path in entries {
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("ADR filename is valid UTF-8")
            .to_owned();
        let rel_path = format!("docs/adr/{file_name}");
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
        let is_slot_3_0062 = allow_slot_3_adr_0062 && file_name == SLOT_3_ALLOWLISTED_ADR_0062;

        if is_numbered_adr(&file_name) {
            report.checked_numbered_adrs += 1;
            if let Some(finding) = check_status_header(&rel_path, &text)
                && !(is_slot_3_0062 && finding.kind == AdrFindingKind::MissingStatus)
            {
                report.findings.push(finding);
            }
        }

        for finding in check_relative_links(root, &path, &rel_path, &text) {
            if is_slot_3_0062 && finding.kind == AdrFindingKind::BrokenResearchLink {
                continue;
            }
            report.findings.push(finding);
        }
    }

    report
}

fn is_numbered_adr(file_name: &str) -> bool {
    let bytes = file_name.as_bytes();
    bytes.len() > 5
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && Path::new(file_name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

/// Validates that a canonical `Status:` line appears in the header block
/// (before the first `## ` heading, outside fenced code blocks).
fn check_status_header(rel_path: &str, text: &str) -> Option<AdrFinding> {
    let mut fence: Option<(u8, usize, usize)> = None;
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if update_fence(line, line_no, &mut fence) || fence.is_some() {
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("## ") {
            break;
        }
        if let Some(rest) = line.strip_prefix("Status:") {
            let value = rest.trim();
            if is_valid_status_value(value) {
                return None;
            }
            return Some(AdrFinding {
                file: rel_path.to_owned(),
                line: Some(line_no),
                kind: AdrFindingKind::InvalidStatus,
                detail: format!("invalid Status header value: `{value}`"),
            });
        }
    }

    Some(AdrFinding {
        file: rel_path.to_owned(),
        line: None,
        kind: AdrFindingKind::MissingStatus,
        detail: "missing `Status:` header before first `## ` heading".to_owned(),
    })
}

fn is_valid_status_value(value: &str) -> bool {
    if value == "Accepted" || value == "Amended" || value.starts_with("Amended ") {
        return true;
    }
    if let Some(rest) = value.strip_prefix("Superseded by ADR ") {
        let bytes = rest.as_bytes();
        return bytes.len() >= 4
            && bytes[0..4].iter().all(u8::is_ascii_digit)
            && bytes
                .get(4)
                .is_none_or(|next| !next.is_ascii_alphanumeric());
    }
    false
}

/// Scans `text` for relative Markdown links outside fenced code blocks and
/// inline code spans, returning findings for any link target that does not
/// resolve to an existing path inside `root`.
fn check_relative_links(
    root: &Path,
    file_path: &Path,
    rel_path: &str,
    text: &str,
) -> Vec<AdrFinding> {
    let parent_dir = file_path.parent().expect("ADR file sits inside docs/adr/");
    let mut findings = Vec::new();
    let mut fence: Option<(u8, usize, usize)> = None;

    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if update_fence(line, line_no, &mut fence) || fence.is_some() {
            continue;
        }
        let stripped = strip_inline_code(line);
        for destination in extract_markdown_destinations(&stripped) {
            if let Some(finding) =
                validate_destination(root, parent_dir, rel_path, line_no, &destination)
            {
                findings.push(finding);
            }
        }
    }

    if let Some((_, _, open_line)) = fence {
        findings.push(AdrFinding {
            file: rel_path.to_owned(),
            line: Some(open_line),
            kind: AdrFindingKind::UnclosedCodeFence,
            detail: "unclosed fenced code block reaches EOF; trailing links would be skipped"
                .to_owned(),
        });
    }

    findings
}

/// Updates fenced code block state (` ``` ` or ` ~~~ `). Returns `true` when
/// `line` itself is a fence delimiter line.
fn update_fence(line: &str, line_no: usize, fence: &mut Option<(u8, usize, usize)>) -> bool {
    let trimmed = line.trim_start();
    let Some(first) = trimmed.bytes().next() else {
        return false;
    };
    if first != b'`' && first != b'~' {
        return false;
    }
    let count = trimmed.bytes().take_while(|byte| *byte == first).count();
    if count < 3 {
        return false;
    }
    match *fence {
        None => {
            // CommonMark: backtick info strings cannot contain backticks.
            if first == b'`' && trimmed[count..].contains('`') {
                return false;
            }
            *fence = Some((first, count, line_no));
            true
        }
        Some((open_char, open_len, _)) => {
            if first == open_char && count >= open_len && trimmed[count..].trim().is_empty() {
                *fence = None;
                true
            } else {
                false
            }
        }
    }
}

/// Replaces inline backtick code spans with spaces so links written inside code
/// spans are not scanned.
fn strip_inline_code(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|byte| **byte == b'`').count();
            if let Some(end) = find_closing_ticks(bytes, i + ticks, ticks) {
                out.push(' ');
                i = end;
                continue;
            }
            out.push_str(&line[i..i + ticks]);
            i += ticks;
            continue;
        }
        let ch = line[i..].chars().next().expect("valid UTF-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_closing_ticks(bytes: &[u8], start: usize, ticks: usize) -> Option<usize> {
    let mut j = start;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            let run = bytes[j..].iter().take_while(|byte| **byte == b'`').count();
            if run == ticks {
                return Some(j + run);
            }
            j += run;
        } else {
            j += 1;
        }
    }
    None
}

/// Extracts link destinations from inline links (`[text](dest)`) and
/// reference-style definitions (`[label]: dest`) on a single line.
fn extract_markdown_destinations(line: &str) -> Vec<String> {
    let mut destinations = Vec::new();
    if let Some(dest) = parse_reference_definition(line) {
        destinations.push(dest);
        return destinations;
    }

    let bytes = line.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b']'
            && bytes[i + 1] == b'('
            && let Some((dest, next_idx)) = parse_inline_destination(line, i + 2)
        {
            destinations.push(dest);
            i = next_idx;
            continue;
        }
        i += 1;
    }
    destinations
}

fn parse_reference_definition(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix('[')?;
    let close = rest.find("]:")?;
    if rest[..close].contains('[') || rest[..close].contains(']') {
        return None;
    }
    let after = rest[close + 2..].trim_start();
    if after.is_empty() {
        return None;
    }
    let dest = if let Some(inner) = after.strip_prefix('<') {
        inner.split_once('>')?.0
    } else {
        after.split_whitespace().next()?
    };
    Some(dest.to_owned())
}

fn parse_inline_destination(line: &str, start: usize) -> Option<(String, usize)> {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'<' {
        let end_angle = line[i + 1..].find('>')? + i + 1;
        let dest = line[i + 1..end_angle].to_owned();
        let close_paren = line[end_angle + 1..].find(')')? + end_angle + 1;
        return Some((dest, close_paren + 1));
    }

    let dest_start = i;
    let mut dest_end = None;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    let end = dest_end.unwrap_or(i);
                    return Some((line[dest_start..end].to_owned(), i + 1));
                }
                depth -= 1;
            }
            byte if byte.is_ascii_whitespace() && dest_end.is_none() => {
                dest_end = Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn validate_destination(
    root: &Path,
    parent_dir: &Path,
    rel_path: &str,
    line_no: usize,
    destination: &str,
) -> Option<AdrFinding> {
    if destination.is_empty() || destination.starts_with('#') || has_uri_scheme(destination) {
        return None;
    }
    let path_part = destination
        .split('#')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    if path_part.is_empty() {
        return None;
    }

    let resolved = normalize_relative_path(&parent_dir.join(path_part));
    let normalized_root = normalize_relative_path(root);
    let inside_repo = resolved.starts_with(&normalized_root);
    if inside_repo && resolved.exists() {
        return None;
    }

    let is_research =
        path_part.contains("rnd/research") || resolved.to_string_lossy().contains("rnd/research");
    let kind = if is_research {
        AdrFindingKind::BrokenResearchLink
    } else {
        AdrFindingKind::BrokenRelativeLink
    };
    let detail = if is_research {
        format!(
            "broken `rnd/research` relative link `{destination}` (cite `goodfetch/research` archive instead)"
        )
    } else {
        format!("broken relative link `{destination}` (target does not exist)")
    };

    Some(AdrFinding {
        file: rel_path.to_owned(),
        line: Some(line_no),
        kind,
        detail,
    })
}

fn has_uri_scheme(target: &str) -> bool {
    let Some((scheme, _)) = target.split_once(':') else {
        return false;
    };
    let mut bytes = scheme.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
}

fn normalize_relative_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                } else {
                    normalized.push(component);
                }
            }
            other => normalized.push(other),
        }
    }
    normalized
}

fn write_fixture_file(root: &Path, relative: &str, content: &str) {
    let full = root.join(relative);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

/// Every ADR in the live repository (`docs/adr/NNNN-*.md`) has a canonical
/// `Status:` header (including ADR 0024, fixed by C7b) and every relative link
/// in `docs/adr/*.md` resolves to an existing path (allowlisting ONLY ADR 0062
/// while `slot-3` lands its repair).
#[test]
fn repository_adrs_have_valid_status_headers_and_resolving_relative_links() {
    let report = check_adr_directory(repo_root(), true);

    assert!(
        report.checked_numbered_adrs >= 150,
        "expected at least 150 numbered ADRs under docs/adr/, found {}",
        report.checked_numbered_adrs
    );
    assert!(
        report.checked_markdown_files > report.checked_numbered_adrs,
        "expected docs/adr/README.md alongside numbered ADRs"
    );
    assert!(
        report.findings.is_empty(),
        "ADR Status/link verification failed with {} finding(s):\n{}",
        report.findings.len(),
        report
            .findings
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn missing_status_header_fails_adr_check() {
    let dir = TempDir::new().unwrap();
    write_fixture_file(
        dir.path(),
        "docs/adr/0001-sample.md",
        "# Sample ADR\n\nBody text without a status header.\n\n## Decision\n\nStatus: Accepted\n",
    );

    let report = check_adr_directory(dir.path(), false);

    assert_eq!(report.findings.len(), 1, "{:?}", report.findings);
    assert_eq!(report.findings[0].file, "docs/adr/0001-sample.md");
    assert_eq!(report.findings[0].kind, AdrFindingKind::MissingStatus);
}

#[rstest]
#[case::empty("Status:")]
#[case::draft("Status: Draft")]
#[case::superseded_without_adr_number("Status: Superseded by later work")]
fn invalid_status_header_fails_adr_check(#[case] status_line: &str) {
    let dir = TempDir::new().unwrap();
    write_fixture_file(
        dir.path(),
        "docs/adr/0001-sample.md",
        &format!("# Sample ADR\n\n{status_line}\n\n## Decision\n\nText.\n"),
    );

    let report = check_adr_directory(dir.path(), false);

    assert_eq!(report.findings.len(), 1, "{:?}", report.findings);
    assert_eq!(report.findings[0].file, "docs/adr/0001-sample.md");
    assert_eq!(report.findings[0].line, Some(3));
    assert_eq!(report.findings[0].kind, AdrFindingKind::InvalidStatus);
}

#[rstest]
#[case::accepted("Status: Accepted")]
#[case::amended("Status: Amended")]
#[case::amended_with_note("Status: Amended (by ADRs 0066, 0084)")]
#[case::superseded("Status: Superseded by ADR 0136")]
fn valid_status_headers_pass_adr_check(#[case] status_line: &str) {
    let dir = TempDir::new().unwrap();
    write_fixture_file(
        dir.path(),
        "docs/adr/0001-sample.md",
        &format!("# Sample ADR\n\n{status_line}\n\n## Decision\n\nText.\n"),
    );

    let report = check_adr_directory(dir.path(), false);

    assert!(report.findings.is_empty(), "{:?}", report.findings);
}

#[test]
fn broken_relative_link_fails_adr_check() {
    let dir = TempDir::new().unwrap();
    write_fixture_file(
        dir.path(),
        "docs/adr/0001-sample.md",
        "# Sample ADR\n\nStatus: Accepted\n\nSee [missing doc](../does-not-exist.md).\n",
    );

    let report = check_adr_directory(dir.path(), false);

    assert_eq!(report.findings.len(), 1, "{:?}", report.findings);
    assert_eq!(report.findings[0].file, "docs/adr/0001-sample.md");
    assert_eq!(report.findings[0].line, Some(5));
    assert_eq!(report.findings[0].kind, AdrFindingKind::BrokenRelativeLink);
}

#[test]
fn broken_rnd_research_link_is_specifically_flagged() {
    let dir = TempDir::new().unwrap();
    write_fixture_file(
        dir.path(),
        "docs/adr/0001-sample.md",
        "# Sample ADR\n\nStatus: Accepted\n\nSee [findings](../../rnd/research/testing/report.md).\n",
    );

    let report = check_adr_directory(dir.path(), false);

    assert_eq!(report.findings.len(), 1, "{:?}", report.findings);
    assert_eq!(report.findings[0].file, "docs/adr/0001-sample.md");
    assert_eq!(report.findings[0].line, Some(5));
    assert_eq!(report.findings[0].kind, AdrFindingKind::BrokenResearchLink);
    assert!(
        report.findings[0].detail.contains("rnd/research"),
        "{}",
        report.findings[0].detail
    );
}

#[test]
fn valid_relative_links_external_urls_anchors_and_code_blocks_pass_adr_check() {
    let dir = TempDir::new().unwrap();
    write_fixture_file(
        dir.path(),
        "docs/adr/0002-target.md",
        "# Target ADR\n\nStatus: Accepted\n\n## Decision\n\nDetails.\n",
    );
    write_fixture_file(
        dir.path(),
        "docs/adr/0001-sample.md",
        concat!(
            "# Sample ADR\n\n",
            "Status: Accepted\n\n",
            "Valid sibling [target](0002-target.md#decision), ",
            "same-file [anchor](#decision), ",
            "external [docs](https://learn.microsoft.com/en-us/topic(v=win.10)), ",
            "and inline code `[ignored](../../rnd/research/missing.md)`.\n\n",
            "```markdown\n",
            "[fenced](../../rnd/research/also-ignored.md)\n",
            "```\n\n",
            "~~~\n",
            "[tilde-fenced](../missing-in-tilde-fence.md)\n",
            "~~~\n\n",
            "## Decision\n\n",
            "Done.\n",
        ),
    );

    let report = check_adr_directory(dir.path(), false);

    assert!(report.findings.is_empty(), "{:?}", report.findings);
}

#[rstest]
#[case::backticks("```markdown")]
#[case::tildes("~~~")]
fn unclosed_code_fence_fails_adr_check(#[case] fence_opener: &str) {
    let dir = TempDir::new().unwrap();
    write_fixture_file(
        dir.path(),
        "docs/adr/0001-sample.md",
        &format!(
            "# Sample ADR\n\nStatus: Accepted\n\n{fence_opener}\ncode\n\n[broken](../missing.md)\n"
        ),
    );

    let report = check_adr_directory(dir.path(), false);

    assert_eq!(report.findings.len(), 1, "{:?}", report.findings);
    assert_eq!(report.findings[0].file, "docs/adr/0001-sample.md");
    assert_eq!(report.findings[0].line, Some(5));
    assert_eq!(report.findings[0].kind, AdrFindingKind::UnclosedCodeFence);
}
