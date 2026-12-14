//! Post-processing passes on `datamodel-code-generator`'s `models.py` output:
//!
//! 1. Rewrites model-typed fields whose default is a bare dict (`transform:
//!    Annotated[FieldTransform | None, ...] = {"kind": "text"}`) into a
//!    `Field(default_factory=lambda: FieldTransform.model_validate({...}))`
//!    factory so every instance gets its own and pyright/mypy accept it; fields
//!    whose type is no model of the file, such as `dict[str, str]`, keep their
//!    dict.
//! 2. Ensures every Experimental `RootModel` class carries a class docstring
//!    and every `TypeAliasType` referenced only by Experimental classes carries
//!    an attribute docstring with [`super::super::EXPERIMENTAL`] so Griffe
//!    reads the Experimental marker on each (ADR 0030).
//!
//! The caller formats the rewritten file with ruff again.

use std::fmt::Write as _;

/// What [`rewrite`] does to a generator's output, part of each output's
/// recipe so a change here makes the committed files stale.
pub(crate) const REWRITE: &str = "model-defaults: Field(default_factory=lambda: Model.model_validate({...})); experimental-root-models: class docstring; experimental-type-aliases: attribute docstring";

/// `models` with each model-typed field's dict default constructed through
/// a factory, every Experimental `RootModel` class carrying a class docstring
/// with [`super::super::EXPERIMENTAL`], and every `TypeAliasType` referenced
/// only by Experimental classes carrying an attribute docstring with
/// [`super::super::EXPERIMENTAL`] so Griffe reads the mark on each; `None`
/// when nothing changed.
pub(crate) fn rewrite(models: &str) -> Option<String> {
    let mut current = models.to_owned();
    let mut changed = false;
    if let Some(rewritten) = rewrite_dict_defaults(&current) {
        current = rewritten;
        changed = true;
    }
    if let Some(rewritten) = mark_experimental_root_models(&current) {
        current = rewritten;
        changed = true;
    }
    if let Some(rewritten) = mark_experimental_type_aliases(&current) {
        current = rewritten;
        changed = true;
    }
    changed.then_some(current)
}

fn rewrite_dict_defaults(models: &str) -> Option<String> {
    let lines: Vec<&str> = models.split_inclusive('\n').collect();
    let mut out = String::with_capacity(models.len());
    let mut changed = false;
    let mut at = 0;
    while at < lines.len() {
        let end = statement_end(&lines, at);
        let statement: String = lines[at..end].concat();
        match rewritten(&statement, models) {
            Some(new) => {
                out.push_str(&new);
                changed = true;
            }
            None => out.push_str(&statement),
        }
        at = end;
    }
    changed.then_some(out)
}

/// Copies [`super::super::EXPERIMENTAL`] onto the class docstring of every
/// `RootModel[...]` class whose `root` attribute carries it.
/// `datamodel-code-generator` places a `RootModel`'s JSON Schema description
/// on its `root` field rather than the class itself, so without a class
/// docstring Griffe would see the class as stable when the class is removed
/// or its `RootModel[...]` base changes (ADR 0030, issue 3607).
fn mark_experimental_root_models(models: &str) -> Option<String> {
    let lines: Vec<&str> = models.split_inclusive('\n').collect();
    let mut out = String::with_capacity(models.len());
    let mut changed = false;
    let mut i = 0;
    while i < lines.len() {
        if !lines[i].starts_with("class ") {
            out.push_str(lines[i]);
            i += 1;
            continue;
        }
        let header_start = i;
        let mut depth = 0_i32;
        let mut header_end = i;
        while header_end < lines.len() {
            for ch in lines[header_end].chars() {
                match ch {
                    '(' | '[' => depth += 1,
                    ')' | ']' => depth -= 1,
                    _ => {}
                }
            }
            if depth <= 0 && lines[header_end].trim_end().ends_with(':') {
                break;
            }
            header_end += 1;
        }
        if header_end >= lines.len() {
            for line in &lines[header_start..] {
                out.push_str(line);
            }
            break;
        }
        let body_start = header_end + 1;
        let mut body_end = body_start;
        while body_end < lines.len() {
            let line = lines[body_end];
            if !line.trim().is_empty() && !line.starts_with(' ') && !line.starts_with('\t') {
                break;
            }
            body_end += 1;
        }
        let header_text: String = lines[header_start..=header_end].concat();
        let is_root_model = header_text.contains("RootModel[");
        let first_body = lines[body_start..body_end]
            .iter()
            .find(|line| !line.trim().is_empty());
        let has_class_docstring =
            first_body.is_some_and(|line| line.trim_start().starts_with("\"\"\""));
        let body_has_experimental = lines[body_start..body_end]
            .iter()
            .any(|line| line.trim().trim_matches('"').trim() == super::super::EXPERIMENTAL);
        for line in &lines[header_start..=header_end] {
            out.push_str(line);
        }
        if is_root_model && !has_class_docstring && body_has_experimental {
            let _ = write!(out, "    \"\"\"{}\"\"\"\n\n", super::super::EXPERIMENTAL);
            changed = true;
        }
        for line in &lines[body_start..body_end] {
            out.push_str(line);
        }
        i = body_end;
    }
    changed.then_some(out)
}

/// Adds an attribute docstring carrying [`super::super::EXPERIMENTAL`] right
/// after every top-level `Name = TypeAliasType(...)` that is referenced only
/// by Experimental classes (such as `datamodel-code-generator`'s generated
/// `*AdditionalProperty` helper aliases), so Griffe exempts them (ADR 0030,
/// issue 3607).
fn mark_experimental_type_aliases(models: &str) -> Option<String> {
    let lines: Vec<&str> = models.split_inclusive('\n').collect();
    let mut experimental_blocks = Vec::new();
    let mut stable_blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if !lines[i].starts_with("class ") {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i + 1;
        while end < lines.len() {
            let line = lines[end];
            if !line.trim().is_empty() && !line.starts_with(' ') && !line.starts_with('\t') {
                break;
            }
            end += 1;
        }
        let block: String = lines[start..end].concat();
        let is_exp = lines[start..end]
            .iter()
            .any(|line| line.trim().trim_matches('"').trim() == super::super::EXPERIMENTAL);
        if is_exp {
            experimental_blocks.push(block);
        } else {
            stable_blocks.push(block);
        }
        i = end;
    }

    let contains_ident = |text: &str, ident: &str| {
        text.match_indices(ident).any(|(at, _)| {
            let before_ok = text[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            let after_ok = text[at + ident.len()..]
                .chars()
                .next()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            before_ok && after_ok
        })
    };

    let mut out = String::with_capacity(models.len());
    let mut changed = false;
    let mut idx = 0;
    while idx < lines.len() {
        let Some((name, rest)) = lines[idx].split_once(" = TypeAliasType(") else {
            out.push_str(lines[idx]);
            idx += 1;
            continue;
        };
        let is_top_ident = !name.is_empty()
            && !name.starts_with(char::is_whitespace)
            && name.chars().all(|c| c.is_alphanumeric() || c == '_');
        if !is_top_ident {
            out.push_str(lines[idx]);
            idx += 1;
            continue;
        }
        let stmt_start = idx;
        let mut depth = 1_i32;
        let mut stmt_end = idx;
        let mut rest_slice = rest;
        loop {
            for ch in rest_slice.chars() {
                match ch {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth -= 1,
                    _ => {}
                }
            }
            if depth <= 0 || stmt_end + 1 >= lines.len() {
                break;
            }
            stmt_end += 1;
            rest_slice = lines[stmt_end];
        }
        for line in &lines[stmt_start..=stmt_end] {
            out.push_str(line);
        }
        let next_line = lines.get(stmt_end + 1).copied().unwrap_or_default();
        let already_documented = next_line.trim_start().starts_with("\"\"\"");
        let used_in_exp = experimental_blocks
            .iter()
            .any(|block| contains_ident(block, name));
        let used_in_stable = stable_blocks
            .iter()
            .any(|block| contains_ident(block, name));
        if !already_documented && used_in_exp && !used_in_stable {
            let _ = writeln!(out, "\"\"\"{}\"\"\"", super::super::EXPERIMENTAL);
            changed = true;
        }
        idx = stmt_end + 1;
    }
    changed.then_some(out)
}

/// Whether `line` begins a class-body field: four spaces, then a name and
/// `:`.
fn begins_field(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("    ") else {
        return false;
    };
    let name: String = rest
        .chars()
        .take_while(|character| character.is_alphanumeric() || *character == '_')
        .collect();
    !name.is_empty()
        && !name.starts_with(|character: char| character.is_ascii_digit())
        && rest[name.len()..].starts_with(": ")
}

/// The line after the statement that begins at `start`: a field runs on
/// over every line indented deeper and every closing bracket at its own
/// indentation; any other line stands alone.
fn statement_end(lines: &[&str], start: usize) -> usize {
    if !begins_field(lines[start]) {
        return start + 1;
    }
    let mut end = start + 1;
    while let Some(line) = lines.get(end) {
        let continues = line.starts_with("     ")
            || ["    }", "    ]", "    )"]
                .iter()
                .any(|closing| line.starts_with(closing));
        if !continues {
            break;
        }
        end += 1;
    }
    end
}

/// The field `statement` with its dict default constructed, when its type
/// is a model `models` defines; `None` otherwise.
fn rewritten(statement: &str, models: &str) -> Option<String> {
    if !begins_field(statement) {
        return None;
    }
    let (name, rest) = statement[4..].split_once(": ")?;
    let assign = top_level(rest, " = ")?;
    let (annotation, value) = (&rest[..assign], rest[assign + 3..].trim_end());
    if !value.starts_with('{') || !value.ends_with('}') {
        return None;
    }
    let model = model_of(annotation)?;
    let class = format!("class {model}(");
    if !models.lines().any(|line| line.starts_with(&class)) {
        return None;
    }
    Some(format!(
        "    {name}: {annotation} = Field(default_factory=lambda: {model}.model_validate({value}))\n"
    ))
}

/// The one model `annotation` names, besides `None`: its own type, or an
/// `Annotated`'s first argument; `None` for any other type.
fn model_of(annotation: &str) -> Option<&str> {
    let typed = match annotation.strip_prefix("Annotated[") {
        Some(inner) => &inner[..top_level(inner, ",")?],
        None => annotation,
    };
    let mut named = typed
        .split(" | ")
        .map(str::trim)
        .filter(|part| *part != "None");
    let model = named.next()?;
    let is_name = model
        .chars()
        .all(|character| character.is_alphanumeric() || character == '_')
        && model.starts_with(|character: char| character.is_ascii_uppercase());
    (named.next().is_none() && is_name).then_some(model)
}

/// Where `needle` first stands in `text` outside brackets and strings.
fn top_level(text: &str, needle: &str) -> Option<usize> {
    let mut depth = 0_i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (at, character) in text.char_indices() {
        if let Some(open) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == open {
                quote = None;
            }
            continue;
        }
        match character {
            '"' | '\'' => quote = Some(character),
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => depth -= 1,
            _ if depth == 0 && text[at..].starts_with(needle) => return Some(at),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests;
