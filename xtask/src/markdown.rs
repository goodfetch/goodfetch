//! Sections and table cells of the Markdown documents xtask reads its rules
//! from (`TESTING.md`'s Floor and time budgets, ADR 0037's matrix). A section
//! is what lies under a heading line up to the next heading of its level or
//! above, outside fenced code; a cell is what lies between two `|`, trimmed.
//! The time budgets' and the matrix's readers walk their own lines and take
//! only the cells from here.

/// The trimmed cells of a table line: what lies between its first `|` and
/// its last; `None` for a line that does not start with `|`.
pub(crate) fn cells(line: &str) -> Option<Vec<&str>> {
    let inner = line.trim().strip_prefix('|')?;
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    Some(inner.split('|').map(str::trim).collect())
}

/// The level of a heading line (`### Floor` is 3); `None` for another line.
fn level(line: &str) -> Option<usize> {
    let hashes = line.bytes().take_while(|byte| *byte == b'#').count();
    let heading = (1..=6).contains(&hashes) && line[hashes..].starts_with(' ');
    heading.then_some(hashes)
}

/// The lines under the heading line `heading` (`### Floor`, matched whole,
/// trailing spaces aside) among `lines`, up to the next heading of its level
/// or above; `None` when no line outside fenced code is that heading.
pub(crate) fn section<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    heading: &str,
) -> Option<Vec<&'a str>> {
    let wanted = level(heading)?;
    let mut fenced = false;
    let mut found_lines = None;
    for line in lines {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        let found = if fenced { None } else { level(line) };
        match (&mut found_lines, found) {
            (None, Some(_)) if line.trim_end() == heading => found_lines = Some(Vec::new()),
            (Some(_), Some(found)) if found <= wanted => break,
            (Some(under), _) => under.push(line),
            (None, _) => {}
        }
    }
    found_lines
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCUMENT: &str = "\
# Title

## Register

Prose.

```sh
# a comment, no heading
```

### Floor

- a rule

#### Detail

- a detail

### Table

| Name | Value |
|---|---|
| `a` | 1 |
| b | |

## After
";

    #[test]
    fn a_section_ends_at_the_next_heading_of_its_level_or_above() {
        assert_eq!(
            section(DOCUMENT.lines(), "### Floor"),
            Some(vec![
                "",
                "- a rule",
                "",
                "#### Detail",
                "",
                "- a detail",
                ""
            ])
        );
    }

    #[test]
    fn a_comment_in_fenced_code_is_no_heading() {
        let register = section(DOCUMENT.lines(), "## Register").unwrap();

        assert!(register.contains(&"### Table"));
    }

    #[test]
    fn a_heading_quoted_in_prose_is_no_section() {
        assert_eq!(
            section("A reader names `## Register`.\n".lines(), "## Register"),
            None
        );
    }
}
