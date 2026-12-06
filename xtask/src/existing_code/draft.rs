//! Offline structural and prose checks for local Markdown issue and spec
//! drafts (`xtask existing-code check --file <path> [--spec]`; spec #4542 /
//! ticket #4545).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is a repository tool on no Shared path: ADR 0140 counts regex compiles of product code"
)]

use std::path::Path;
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;

use crate::check::Finding;
use crate::wording;

use super::list;

/// Warning threshold for GitHub issue/spec draft bodies (non-fatal note).
pub(super) const BODY_WARN_CHARS: usize = 58_000;

/// Hard GitHub issue body limit (fatal error above this length).
pub(super) const BODY_MAX_CHARS: usize = 65_536;

/// Unresolved placeholder tokens rejected in draft prose and headings.
static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:SPEC_NUM|TBD|TODO)\b").expect("invariant: valid regex"));

/// Malformed comma-separated line list inside a backticked `Existing code`
/// citation, such as `path/file.rs:343, 527` or `path/file.rs:10-20,30`.
static COMMA_LINE_RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[^:\s]+:\d+(?:-\d+)?\s*,\s*\d+").expect("invariant: valid regex")
});

/// Markdown ATX heading or bold-only heading, matching `load_proofs`'s
/// acceptance-criteria section boundary detection.
static HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(#{1,6})\s+.*|\*\*[^*]+\*\*:?)\s*$").expect("invariant: valid regex")
});

const BOLD_LEVEL: usize = 7;

pub(super) struct DraftFindings {
    pub(super) notes: Vec<Finding>,
    pub(super) errors: Vec<Finding>,
}

/// Returns true when the draft's first non-empty heading line starts with
/// `Spec:` (after stripping leading Markdown `#` markers and whitespace).
pub(super) fn heading_starts_with_spec(body: &str) -> bool {
    let Some(first) = body.lines().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    let trimmed = first.trim();
    let stripped = trimmed.trim_start_matches('#').trim();
    stripped.starts_with("Spec:")
}

/// Runs all offline draft-format checks (body length cap/warning, unresolved
/// placeholders, comma-separated line ranges, `.claude/` citations, fenced code
/// blocks inside acceptance criteria, and central `wording.toml` prose terms).
pub(super) fn check(root: &Path, label: &str, body: &str) -> Result<DraftFindings> {
    let mut notes = Vec::new();
    let mut errors = Vec::new();

    check_body_length(label, body, &mut notes, &mut errors);
    check_placeholders_and_ac_fences(label, body, &mut errors);
    check_existing_code_spans(label, body, &mut errors);

    if root.join(wording::LIST).is_file() {
        errors.extend(wording::markdown(root, label, body)?);
    }

    Ok(DraftFindings { notes, errors })
}

fn check_body_length(label: &str, body: &str, notes: &mut Vec<Finding>, errors: &mut Vec<Finding>) {
    let chars = body.chars().count();
    if chars > BODY_MAX_CHARS {
        errors.push(Finding::new(
            "draft-body-too-long",
            label,
            format!(
                "body is {chars} characters, exceeding GitHub's {BODY_MAX_CHARS}-character limit"
            ),
        ));
    } else if chars > BODY_WARN_CHARS {
        notes.push(Finding::new(
            "draft-body-near-limit",
            label,
            format!(
                "warning: body is {chars} characters (approaching GitHub's {BODY_MAX_CHARS}-character limit)"
            ),
        ));
    }
}

fn check_placeholders_and_ac_fences(label: &str, body: &str, errors: &mut Vec<Finding>) {
    let mut acceptance: Option<usize> = None;
    let mut fence_char: Option<char> = None;

    for (index, line) in body.lines().enumerate() {
        let line_no = index + 1;
        let trimmed = line.trim_start();
        if let Some(open) = fence_marker(trimmed) {
            match fence_char {
                None => {
                    fence_char = Some(open);
                    if acceptance.is_some() {
                        errors.push(Finding::new(
                            "draft-ac-code-fence",
                            format!("{label}:{line_no}"),
                            "fenced code blocks are not allowed inside acceptance criteria",
                        ));
                    }
                }
                Some(current) if current == open => {
                    fence_char = None;
                }
                Some(_) => {}
            }
            continue;
        }
        if fence_char.is_some() {
            continue;
        }
        if let Some(captures) = HEADING.captures(line) {
            let level = captures.get(1).map_or(BOLD_LEVEL, |hashes| hashes.len());
            if acceptance.is_some_and(|opened| level <= opened) {
                acceptance = None;
            }
            if acceptance.is_none() && line.to_lowercase().contains("acceptance") {
                acceptance = Some(level);
            }
        }
        let prose_line = strip_inline_backticks(line);
        for found in PLACEHOLDER.find_iter(&prose_line) {
            errors.push(Finding::new(
                "draft-unresolved-placeholder",
                format!("{label}:{line_no}"),
                format!("unresolved placeholder `{}`", found.as_str()),
            ));
        }
    }
}

fn strip_inline_backticks(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_code = false;
    for ch in line.chars() {
        if ch == '`' {
            in_code = !in_code;
            out.push(' ');
        } else if in_code {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn fence_marker(trimmed_start: &str) -> Option<char> {
    if trimmed_start.starts_with("```") {
        Some('`')
    } else if trimmed_start.starts_with("~~~") {
        Some('~')
    } else {
        None
    }
}

fn check_existing_code_spans(label: &str, body: &str, errors: &mut Vec<Finding>) {
    let Some(list) = list::find(body) else {
        return;
    };
    for item in &list.items {
        for quoted in &item.quoted {
            if COMMA_LINE_RANGE.is_match(quoted) {
                errors.push(Finding::new(
                    "draft-comma-line-range",
                    format!("{label} {quoted}"),
                    "comma-separated line lists are invalid citations; cite each line or N-M range separately",
                ));
            }
            if is_host_local_claude_path(quoted) {
                errors.push(Finding::new(
                    "draft-host-local-citation",
                    format!("{label} {quoted}"),
                    "host-local `.claude/` paths must not be cited in `Existing code`",
                ));
            }
        }
    }
}

fn is_host_local_claude_path(quoted: &str) -> bool {
    let path = quoted.split('#').next().unwrap_or(quoted);
    let path = path.split(':').next().unwrap_or(path);
    path == ".claude"
        || path.starts_with(".claude/")
        || path.contains("/.claude/")
        || path.ends_with("/.claude")
}
