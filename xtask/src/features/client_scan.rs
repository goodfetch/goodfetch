//! Fast in-process static scanner for TypeScript (Vitest `tags: [...]`,
//! Playwright `covers` annotations) and Python (`pytest.mark.covers(...)`)
//! Feature declarations.
//!
//! `xtask features check` without `--listings` (Quick / T1 / T2) uses this
//! scanner so a generated Feature declared only in a TypeScript or Python test
//! is recognized without spawning Node or Python runners, while a generated
//! Feature with zero declarations across all three languages fails the check
//! instead of being silently demoted to a note.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result};

use crate::tree;

/// Top-level folders that never hold workspace tests.
const SKIPPED_PREFIXES: [&str; 2] = ["vendor/", "ci/proofs/"];

/// Every Feature ID statically declared in TypeScript (Vitest / Playwright) or
/// Python (pytest) test files under `root`.
pub(crate) fn features(root: &Path) -> Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    for relative in tree::files(root, "")? {
        if SKIPPED_PREFIXES
            .iter()
            .any(|prefix| relative.starts_with(prefix))
        {
            continue;
        }
        let Some(kind) = FileKind::of(&relative) else {
            continue;
        };
        let path = root.join(&relative);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        match kind {
            FileKind::Vitest => scan_vitest(&text, &mut found),
            FileKind::Playwright => scan_playwright(&text, &mut found),
            FileKind::Python => scan_python(&text, &mut found),
        }
    }
    Ok(found)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileKind {
    Vitest,
    Playwright,
    Python,
}

impl FileKind {
    fn of(relative: &str) -> Option<Self> {
        let name = relative.rsplit('/').next().unwrap_or(relative);
        if is_vitest_file(name) {
            Some(Self::Vitest)
        } else if is_playwright_file(name) {
            Some(Self::Playwright)
        } else if is_python_test_file(name) {
            Some(Self::Python)
        } else {
            None
        }
    }
}

fn is_vitest_file(name: &str) -> bool {
    const SUFFIXES: [&str; 5] = [
        ".test.ts",
        ".test.tsx",
        ".test.js",
        ".test.mjs",
        ".test.mts",
    ];
    SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

fn is_playwright_file(name: &str) -> bool {
    const SUFFIXES: [&str; 5] = [
        ".spec.ts",
        ".spec.tsx",
        ".spec.js",
        ".spec.mjs",
        ".spec.mts",
    ];
    SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

fn is_python_test_file(name: &str) -> bool {
    let is_py = Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("py"));
    name == "conftest.py" || (is_py && (name.starts_with("test_") || name.ends_with("_test.py")))
}

/// Scans Vitest test source (`*.test.*`) for `tags: ["kind:name", ...]` arrays
/// (strings containing `:`).
pub(crate) fn scan_vitest(source: &str, out: &mut BTreeSet<String>) {
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = skip_line(bytes, i + 2);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = skip_block_comment(bytes, i + 2);
            }
            b'"' | b'\'' => {
                let (_, next) = read_string(bytes, i);
                i = next;
            }
            b'`' => {
                i = skip_template_literal(bytes, i + 1);
            }
            b if is_ident_start(b) => {
                let start = i;
                while i < bytes.len() && is_ident_continue(bytes[i]) {
                    i += 1;
                }
                if &source[start..i] == "tags" {
                    let after_ws = skip_ts_ws(bytes, i);
                    if bytes.get(after_ws) == Some(&b':') {
                        let after_colon = skip_ts_ws(bytes, after_ws + 1);
                        if bytes.get(after_colon) == Some(&b'[') {
                            i = read_ts_string_array(bytes, after_colon + 1, out);
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
}

/// Scans Playwright test source (`*.spec.*`) for `{ type: "covers",
/// description: "kind:name" }` annotations.
pub(crate) fn scan_playwright(source: &str, out: &mut BTreeSet<String>) {
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = skip_line(bytes, i + 2);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = skip_block_comment(bytes, i + 2);
            }
            b'"' | b'\'' => {
                let (_, next) = read_string(bytes, i);
                i = next;
            }
            b'`' => {
                i = skip_template_literal(bytes, i + 1);
            }
            b'{' => {
                if let Some((feature, next)) = try_read_playwright_covers(bytes, i) {
                    out.insert(feature);
                    i = next;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
}

/// Reads string literals inside a Vitest `tags: [ ... ]` array up to the
/// matching `]`, inserting every tag containing `:` into `out`.
fn read_ts_string_array(bytes: &[u8], mut i: usize, out: &mut BTreeSet<String>) -> usize {
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => i = skip_line(bytes, i + 2),
            b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_block_comment(bytes, i + 2),
            b'"' | b'\'' => {
                let (value, next) = read_string(bytes, i);
                if depth == 1 && value.contains(':') {
                    out.insert(value);
                }
                i = next;
            }
            b'`' => i = skip_template_literal(bytes, i + 1),
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    i
}

/// If `bytes[start]` begins a flat object literal `{ ... }` containing
/// `type: "covers"` and `description: "<feature>"` (in either key order),
/// returns `(feature, index_after_closing_brace)`.
fn try_read_playwright_covers(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    debug_assert_eq!(bytes[start], b'{');
    let mut i = start + 1;
    let mut is_covers = false;
    let mut description: Option<String> = None;

    while i < bytes.len() {
        i = skip_ts_ws(bytes, i);
        match bytes.get(i).copied() {
            Some(b'}') => {
                return if is_covers {
                    description.map(|feature| (feature, i + 1))
                } else {
                    None
                };
            }
            Some(b'{') | None => return None,
            Some(b',') => {
                i += 1;
            }
            Some(b) if is_ident_start(b) => {
                let key_start = i;
                while i < bytes.len() && is_ident_continue(bytes[i]) {
                    i += 1;
                }
                let key = std::str::from_utf8(&bytes[key_start..i]).ok()?;
                i = skip_ts_ws(bytes, i);
                if bytes.get(i) != Some(&b':') {
                    return None;
                }
                i = skip_ts_ws(bytes, i + 1);
                if matches!(bytes.get(i), Some(b'"' | b'\'')) {
                    let (value, next) = read_string(bytes, i);
                    i = next;
                    if key == "type" && value == "covers" {
                        is_covers = true;
                    } else if key == "description" && value.contains(':') {
                        description = Some(value);
                    }
                } else {
                    // Non-string value: not a simple `{ type, description }` annotation.
                    return None;
                }
            }
            _ => return None,
        }
    }
    None
}

/// Scans Python test source for `pytest.mark.covers(...)` / `mark.covers(...)`
/// calls and extracts every string argument containing `:`.
pub(crate) fn scan_python(source: &str, out: &mut BTreeSet<String>) {
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => i = skip_line(bytes, i + 1),
            b'"' | b'\'' => {
                let (_, next) = read_python_string(bytes, i);
                i = next;
            }
            b'.' => {
                let after_dot = skip_py_ws(bytes, i + 1);
                let ident_start = after_dot;
                let mut j = ident_start;
                while j < bytes.len() && is_ident_continue(bytes[j]) {
                    j += 1;
                }
                if &source[ident_start..j] == "covers" {
                    let after_name = skip_py_ws(bytes, j);
                    if bytes.get(after_name) == Some(&b'(') {
                        i = read_python_covers_args(bytes, after_name + 1, out);
                        continue;
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
}

/// Reads string literal arguments inside `.covers(...)` up to the matching `)`,
/// inserting every argument containing `:` into `out`.
fn read_python_covers_args(bytes: &[u8], mut i: usize, out: &mut BTreeSet<String>) -> usize {
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        match bytes[i] {
            b'#' => i = skip_line(bytes, i + 1),
            b'"' | b'\'' => {
                let (value, next) = read_python_string(bytes, i);
                if depth == 1 && value.contains(':') {
                    out.insert(value);
                }
                i = next;
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    i
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn skip_line(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn skip_block_comment(bytes: &[u8], mut i: usize) -> usize {
    while i + 1 < bytes.len() {
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_ts_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'/' if bytes.get(i + 1) == Some(&b'/') => i = skip_line(bytes, i + 2),
            b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_block_comment(bytes, i + 2),
            _ => break,
        }
    }
    i
}

fn skip_py_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'#' => i = skip_line(bytes, i + 1),
            _ => break,
        }
    }
    i
}

fn skip_template_literal(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i = (i + 2).min(bytes.len()),
            b'`' => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn read_string(bytes: &[u8], start: usize) -> (String, usize) {
    let quote = bytes[start];
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => {
                out.push(bytes[i + 1] as char);
                i += 2;
            }
            b if b == quote => return (out, i + 1),
            b => {
                out.push(b as char);
                i += 1;
            }
        }
    }
    (out, bytes.len())
}

fn read_python_string(bytes: &[u8], start: usize) -> (String, usize) {
    let quote = bytes[start];
    if bytes.get(start + 1) == Some(&quote) && bytes.get(start + 2) == Some(&quote) {
        let mut i = start + 3;
        let mut out = String::new();
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                out.push(bytes[i + 1] as char);
                i += 2;
            } else if bytes[i] == quote
                && bytes.get(i + 1) == Some(&quote)
                && bytes.get(i + 2) == Some(&quote)
            {
                return (out, i + 3);
            } else {
                out.push(bytes[i] as char);
                i += 1;
            }
        }
        return (out, bytes.len());
    }
    read_string(bytes, start)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vitest(source: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        scan_vitest(source, &mut out);
        out
    }

    fn playwright(source: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        scan_playwright(source, &mut out);
        out
    }

    fn py(source: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        scan_python(source, &mut out);
        out
    }

    #[test]
    fn ts_scanner_reads_vitest_single_and_multiline_tags() {
        let source = r#"
            describe("suite", { tags: ["hermetic", "adapter:ai-sdk", 'story:11-1137'] }, () => {
                test("multiline", {
                    tags: [
                        "container",
                        // "integration:n8n/commented-out",
                        "integration:n8n/start-crawl",
                        /* "integration:n8n/block-commented" */
                        'error:edge_handlers_unsupported',
                    ],
                    timeout: 30_000,
                }, () => {});
            });
        "#;

        assert_eq!(
            vitest(source),
            BTreeSet::from([
                "adapter:ai-sdk".to_owned(),
                "error:edge_handlers_unsupported".to_owned(),
                "integration:n8n/start-crawl".to_owned(),
                "story:11-1137".to_owned(),
            ])
        );
    }

    #[test]
    fn ts_scanner_reads_playwright_covers_annotations_in_either_key_order() {
        let source = r#"
            test("crawls", { annotation: { type: "covers", description: "event:sample.crawled" } }, () => {});
            test("both", {
                annotation: [
                    { description: 'story:1-48', type: 'covers' },
                    { type: "note", description: "story:1-99" },
                ],
            }, () => {});
        "#;

        assert_eq!(
            playwright(source),
            BTreeSet::from(["event:sample.crawled".to_owned(), "story:1-48".to_owned(),])
        );
    }

    #[test]
    fn vitest_scanner_ignores_playwright_annotation_fixtures() {
        let source = r#"
            test("validates annotation", () => {
                const annotations = [{ type: "covers", description: "operation:sample.echo" }];
                expect(annotations).toHaveLength(1);
            });
        "#;

        assert!(vitest(source).is_empty());
    }

    #[test]
    fn python_scanner_reads_pytest_mark_covers_decorators_and_pytestmark() {
        let source = r#"
            # @pytest.mark.covers("adapter:commented")
            pytestmark = pytest.mark.covers("story:11-91")

            @pytest.mark.covers(
                "adapter:langchain",
                'story:11-1137',
                # "adapter:ignored"
            )
            def test_agent():
                doc = """@pytest.mark.covers("adapter:in-docstring")"""
                assert doc
        "#;

        assert_eq!(
            py(source),
            BTreeSet::from([
                "adapter:langchain".to_owned(),
                "story:11-1137".to_owned(),
                "story:11-91".to_owned(),
            ])
        );
    }

    #[test]
    fn file_kind_matches_only_test_files() {
        assert_eq!(
            FileKind::of("sdks/typescript/collie-client/src/edge-runtime.test.ts"),
            Some(FileKind::Vitest)
        );
        assert_eq!(
            FileKind::of("website/tests/pages.spec.ts"),
            Some(FileKind::Playwright)
        );
        assert_eq!(
            FileKind::of("sdks/typescript/collie-client/src/client-connection.ts"),
            None
        );
        assert_eq!(
            FileKind::of("adapters/foxhound/langchain/tests/unit/test_tools.py"),
            Some(FileKind::Python)
        );
        assert_eq!(
            FileKind::of("adapters/foxhound/langchain/src/tools.py"),
            None
        );
    }
}
