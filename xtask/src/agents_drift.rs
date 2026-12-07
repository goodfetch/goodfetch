//! Drift lint for repository agent instructions (`AGENTS.md` and
//! `docs/agents/*.md`; spec #4542 / ticket #4547).
//!
//! Verifies:
//! - every backticked `just <recipe>` invocation in `AGENTS.md` resolves via
//!   [`Justfile::has_recipe_or_alias`];
//! - every local Markdown link in `AGENTS.md` and `docs/agents/*.md` resolves
//!   to an existing file or directory on disk (ignoring external URLs and
//!   host-local paths such as `~/`, `/`, and `.claude/`);
//! - every referenced `.agents/skills/` link in `AGENTS.md` exists on disk,
//!   without assuming exhaustive companion-skill enumeration or modifying any
//!   skill file.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::check::Finding;
use crate::justfile::Justfile;
use crate::tree;
use crate::wording;

const AGENTS_FILE: &str = "AGENTS.md";
const AGENTS_DOCS_DIR: &str = "docs/agents";

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let justfile = Justfile::load(root)?;
    let mut findings = Vec::new();

    let agents_path = root.join(AGENTS_FILE);
    if agents_path.is_file() {
        let text = std::fs::read_to_string(&agents_path)
            .with_context(|| format!("reading {AGENTS_FILE}"))?;
        check_just_recipes(AGENTS_FILE, &text, &justfile, &mut findings);
        check_markdown_links(root, AGENTS_FILE, &text, true, &mut findings);
    }

    if root.join(AGENTS_DOCS_DIR).is_dir() {
        for rel in tree::files(root, AGENTS_DOCS_DIR)? {
            if Path::new(&rel).extension().is_none_or(|ext| ext != "md") {
                continue;
            }
            let text = std::fs::read_to_string(root.join(&rel))
                .with_context(|| format!("reading {rel}"))?;
            check_markdown_links(root, &rel, &text, false, &mut findings);
        }
    }

    findings.sort_by(|a, b| a.subject.cmp(&b.subject).then(a.kind.cmp(b.kind)));
    Ok(findings)
}

fn check_just_recipes(file: &str, text: &str, justfile: &Justfile, findings: &mut Vec<Finding>) {
    let mut fence: Option<(char, usize)> = None;
    let mut seen: BTreeSet<(usize, String)> = BTreeSet::new();

    for (index, line) in text.lines().enumerate() {
        let line_no = index + 1;
        if wording::step_fence(&mut fence, line) {
            continue;
        }
        for span in wording::code_spans(line) {
            let trimmed = span.trim();
            let Some(rest) = trimmed.strip_prefix("just ") else {
                continue;
            };
            let Some(raw_token) = rest.split_whitespace().next() else {
                continue;
            };
            if raw_token.starts_with('-')
                || raw_token.starts_with('<')
                || raw_token.starts_with('$')
                || raw_token.starts_with('{')
            {
                continue;
            }
            let recipe = raw_token
                .trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
            if recipe.is_empty() {
                continue;
            }
            if !justfile.has_recipe_or_alias(recipe) && seen.insert((line_no, recipe.to_owned())) {
                findings.push(Finding::new(
                    "agents-drift-unknown-recipe",
                    format!("{file}:{line_no}"),
                    format!("`just {recipe}` is not a recipe or alias in `justfile`"),
                ));
            }
        }
    }
}

fn check_markdown_links(
    root: &Path,
    rel_file: &str,
    text: &str,
    classify_skills: bool,
    findings: &mut Vec<Finding>,
) {
    let mut fence: Option<(char, usize)> = None;
    let base_dir = Path::new(rel_file)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    let mut seen: BTreeSet<(usize, String)> = BTreeSet::new();

    for (index, line) in text.lines().enumerate() {
        let line_no = index + 1;
        if wording::step_fence(&mut fence, line) {
            continue;
        }
        for raw_target in markdown_link_targets(line) {
            let target = normalize_link_target(&raw_target);
            if target.is_empty() || is_ignored_link_target(target) {
                continue;
            }
            let path_only = strip_fragment_and_query(target);
            if path_only.is_empty() {
                continue;
            }
            let resolved = normalize_relative(&root.join(base_dir).join(path_only));
            if !resolved.exists() && seen.insert((line_no, target.to_owned())) {
                let is_skill = classify_skills && is_skill_target(base_dir, path_only);
                let (kind, message) = if is_skill {
                    (
                        "agents-drift-missing-skill",
                        format!("referenced skill document `{target}` does not exist on disk"),
                    )
                } else {
                    (
                        "agents-drift-broken-link",
                        format!(
                            "local Markdown link `{target}` does not resolve to an existing file or directory"
                        ),
                    )
                };
                findings.push(Finding::new(kind, format!("{rel_file}:{line_no}"), message));
            }
        }
    }
}

fn is_skill_target(base_dir: &Path, path_only: &str) -> bool {
    let joined = normalize_relative(&base_dir.join(path_only));
    joined.starts_with(Path::new(".agents").join("skills"))
}

/// Extracts Markdown link targets `[label](target)` from `line`, ignoring
/// bracket-paren sequences that sit inside inline backtick code spans
/// (including multi-backtick spans).
fn markdown_link_targets(line: &str) -> Vec<String> {
    let blanked = wording::blank_code_spans(line);
    let bytes = blanked.as_bytes();
    let mut targets = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'[' {
            i += 1;
            continue;
        }
        let Some(close_bracket) = bytes[i + 1..]
            .iter()
            .position(|&b| b == b']')
            .map(|offset| i + 1 + offset)
        else {
            i += 1;
            continue;
        };
        if bytes.get(close_bracket + 1) != Some(&b'(') {
            i = close_bracket + 1;
            continue;
        }
        // Scan target until matching `)` (supporting balanced parens inside URLs).
        let target_start = close_bracket + 2;
        let mut k = target_start;
        let mut depth = 1usize;
        while k < bytes.len() {
            match bytes[k] {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        targets.push(blanked[target_start..k].to_owned());
                        i = k + 1;
                        break;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        if depth != 0 {
            i = target_start;
        }
    }
    targets
}

fn normalize_link_target(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('<')
        && let Some((inner, _)) = rest.split_once('>')
    {
        return inner.trim();
    }
    trimmed.split_whitespace().next().unwrap_or("")
}

fn is_ignored_link_target(target: &str) -> bool {
    target.starts_with('#')
        || target.starts_with("http://")
        || target.starts_with("https://")
        || target.starts_with("mailto:")
        || target.starts_with("file://")
        || target.starts_with("conversation://")
        || target.starts_with("~/")
        || target.starts_with('/')
        || target == ".claude"
        || target.starts_with(".claude/")
        || target.contains("/.claude/")
}

fn strip_fragment_and_query(target: &str) -> &str {
    let no_frag = target.split('#').next().unwrap_or(target);
    no_frag.split('?').next().unwrap_or(no_frag)
}

fn normalize_relative(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_markdown_links_and_skips_inline_code_examples() {
        let line = "See [`STYLE.md`](STYLE.md) and `[Spec: x](missing.md)` and ``[Double](also-missing.md)`` and [Checks](docs/testing/checks-by-role.md#top).";
        assert_eq!(
            markdown_link_targets(line),
            vec!["STYLE.md", "docs/testing/checks-by-role.md#top"]
        );
    }

    #[test]
    fn classifies_skill_targets_by_path_components() {
        assert!(is_skill_target(
            Path::new(""),
            ".agents/skills/ruff/SKILL.md"
        ));
        assert!(is_skill_target(
            Path::new(""),
            "./.agents/skills/ruff/SKILL.md"
        ));
        assert!(is_skill_target(
            Path::new("docs/agents"),
            "../../.agents/skills/ruff/SKILL.md"
        ));
        assert!(is_skill_target(Path::new(""), ".agents/skills"));
        assert!(!is_skill_target(
            Path::new(""),
            ".agents/skills-extra/ruff/SKILL.md"
        ));
        assert!(!is_skill_target(Path::new(""), "docs/agents/domain.md"));
    }

    #[test]
    fn four_backtick_outer_fence_and_double_backtick_inline_spans_do_not_false_positive() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("justfile"), "lint:\n    @true\n").unwrap();
        std::fs::write(dir.path().join("STYLE.md"), "# Style\n").unwrap();
        std::fs::write(
            dir.path().join("AGENTS.md"),
            concat!(
                "# Repo\n\n",
                "````markdown\n",
                "```sh\n",
                "just fake-recipe\n",
                "```\n",
                "See [InsideOuter](missing.md) and `just still-inside`.\n",
                "````\n\n",
                "Use ``[Quoted](not-a-link.md)`` and `` `just quoted-inner` `` and [Style](STYLE.md) with ``just lint``.\n",
            ),
        )
        .unwrap();

        let findings = check(dir.path()).unwrap();
        let summary: Vec<(&str, &str)> = findings
            .iter()
            .map(|finding| (finding.kind, finding.subject.as_str()))
            .collect();
        assert_eq!(summary, Vec::<(&str, &str)>::new());
    }

    #[test]
    fn ignores_external_and_host_local_link_targets() {
        assert!(is_ignored_link_target("https://example.com"));
        assert!(is_ignored_link_target("~/.agents/AGENTS.md"));
        assert!(is_ignored_link_target(
            ".claude/handoff/owner-standing-rules.md"
        ));
        assert!(is_ignored_link_target("/etc/hosts"));
        assert!(is_ignored_link_target("#fragment"));
        assert!(!is_ignored_link_target("docs/agents/issue-tracker.md"));
        assert!(!is_ignored_link_target(".agents/skills/ruff/SKILL.md"));
    }
}
