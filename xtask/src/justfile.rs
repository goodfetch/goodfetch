//! Shared `justfile` inspector backed by `just --dump --dump-format json`
//! (spec `#4300`, `#4326`).
//!
//! Both the Quality register command checker (`register::commands`) and the
//! gate narrowing-map guard (`gate::tests`) read recipes, aliases,
//! dependencies, recipe bodies, submodules, and imported files through this
//! module instead of maintaining hand-rolled text scanners.

#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
#[cfg(test)]
use std::path::{Component, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

/// A parsed `justfile` (and any `import`ed files or `mod` submodules) read from
/// `just --dump --dump-format json`.
#[derive(Debug)]
pub(crate) struct Justfile {
    recipes: BTreeMap<String, Recipe>,
    aliases: BTreeMap<String, String>,
    modules: BTreeMap<String, Justfile>,
    #[cfg(test)]
    imported_files: BTreeSet<String>,
    #[cfg(test)]
    hygiene_violations: Vec<String>,
}

/// One recipe from `just --dump --dump-format json`.
#[derive(Debug)]
pub(crate) struct Recipe {
    #[cfg(test)]
    pub(crate) namepath: String,
    #[cfg(test)]
    pub(crate) source_file: String,
    #[cfg(test)]
    pub(crate) dependencies: Vec<String>,
    #[cfg(test)]
    parameter_count: usize,
    #[cfg(test)]
    takes_variadic: bool,
    body_lines: Vec<String>,
}

impl Recipe {
    /// Non-comment body lines of the recipe, with `just` interpolations
    /// rendered back to `{{...}}`.
    #[cfg(test)]
    pub(crate) fn code_lines(&self) -> impl Iterator<Item = &str> {
        self.body_lines
            .iter()
            .map(String::as_str)
            .filter(|line| !line.trim_start().starts_with('#'))
    }

    fn code_text(&self) -> String {
        self.body_lines
            .iter()
            .filter(|line| !line.trim_start().starts_with('#'))
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Debug, Deserialize)]
struct Dump {
    #[serde(default)]
    aliases: BTreeMap<String, DumpAlias>,
    #[cfg(test)]
    #[serde(default)]
    assignments: BTreeMap<String, DumpAssignment>,
    #[serde(default)]
    modules: BTreeMap<String, Dump>,
    #[serde(default)]
    recipes: BTreeMap<String, DumpRecipe>,
    #[cfg(test)]
    #[serde(default)]
    settings: DumpSettings,
    #[cfg(test)]
    source: PathBuf,
}

#[cfg(test)]
#[derive(Debug, Default, Deserialize)]
struct DumpSettings {
    #[serde(default)]
    allow_duplicate_recipes: bool,
}

#[cfg(test)]
#[derive(Debug, Default, Deserialize)]
struct DumpAssignment {
    #[serde(default)]
    export: bool,
}

#[derive(Debug, Deserialize)]
struct DumpAlias {
    target: String,
}

#[derive(Debug, Deserialize)]
struct DumpRecipe {
    #[serde(default)]
    body: Vec<Vec<serde_json::Value>>,
    #[cfg(test)]
    #[serde(default)]
    dependencies: Vec<DumpDependency>,
    #[cfg(test)]
    #[serde(default)]
    parameters: Vec<DumpParameter>,
    #[cfg(test)]
    namepath: String,
}

#[cfg(test)]
#[derive(Debug, Deserialize)]
struct DumpDependency {
    recipe: String,
}

#[cfg(test)]
#[derive(Debug, Deserialize)]
struct DumpParameter {
    kind: String,
}

impl Justfile {
    /// Loads `root/justfile` by running `just --dump --dump-format json`.
    pub(crate) fn load(root: &Path) -> Result<Self> {
        let path = root.join("justfile");
        let output = Command::new("just")
            .arg("--justfile")
            .arg(&path)
            .arg("--dump")
            .arg("--dump-format")
            .arg("json")
            .output()
            .with_context(|| {
                format!(
                    "running `just --dump --dump-format json` on {}",
                    path.display()
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "`just --dump --dump-format json` failed for {} ({}): {}",
                path.display(),
                output.status,
                stderr.trim()
            );
        }
        let dump: Dump = serde_json::from_slice(&output.stdout).with_context(|| {
            format!(
                "parsing `just --dump --dump-format json` output for {}",
                path.display()
            )
        })?;
        #[cfg(test)]
        let metadata = collect_source_metadata(root, &dump)?;
        let parsed = Self::from_dump(
            dump,
            #[cfg(test)]
            &metadata.recipe_sources,
            #[cfg(test)]
            metadata.imported_files,
            #[cfg(test)]
            metadata.hygiene_violations,
        )?;
        Ok(parsed)
    }

    fn from_dump(
        dump: Dump,
        #[cfg(test)] recipe_sources: &BTreeMap<String, String>,
        #[cfg(test)] imported_files: BTreeSet<String>,
        #[cfg(test)] hygiene_violations: Vec<String>,
    ) -> Result<Self> {
        let mut recipes = BTreeMap::new();
        for (name, recipe) in dump.recipes {
            #[cfg(test)]
            let source_file = recipe_sources
                .get(&recipe.namepath)
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "could not attribute recipe `{}` to its defining source file",
                        recipe.namepath
                    )
                })?;
            recipes.insert(
                name,
                Recipe::from_dump(
                    &recipe,
                    #[cfg(test)]
                    source_file,
                ),
            );
        }
        let aliases = dump
            .aliases
            .into_iter()
            .map(|(name, alias)| (name, alias.target))
            .collect();
        let mut modules = BTreeMap::new();
        for (name, module) in dump.modules {
            modules.insert(
                name,
                Self::from_dump(
                    module,
                    #[cfg(test)]
                    recipe_sources,
                    #[cfg(test)]
                    BTreeSet::new(),
                    #[cfg(test)]
                    Vec::new(),
                )?,
            );
        }
        Ok(Self {
            recipes,
            aliases,
            modules,
            #[cfg(test)]
            imported_files,
            #[cfg(test)]
            hygiene_violations,
        })
    }

    /// Whether `name` (or a `module::recipe` path) names a recipe or alias in
    /// this justfile or its submodules.
    pub(crate) fn has_recipe_or_alias(&self, name: &str) -> bool {
        self.resolve_recipe(name).is_some()
    }

    /// Resolves a recipe or alias name (including `module::recipe` paths) to
    /// its target [`Recipe`].
    pub(crate) fn resolve_recipe(&self, name: &str) -> Option<&Recipe> {
        let mut segments = name.split("::");
        let first = segments.next()?;
        let rest: Vec<&str> = segments.collect();
        if !rest.is_empty() {
            let module = self.modules.get(first)?;
            return module.resolve_recipe(&rest.join("::"));
        }
        let mut current = first;
        let mut visited = BTreeSet::new();
        while visited.insert(current) {
            if let Some(recipe) = self.recipes.get(current) {
                return Some(recipe);
            }
            let target = self.aliases.get(current)?;
            if target.contains("::") {
                return self.resolve_recipe(target);
            }
            current = target.as_str();
        }
        None
    }

    /// Whether any recipe in this justfile (including imported recipes and
    /// submodules) runs every non-empty text fragment in `parts` in its
    /// non-comment body.
    pub(crate) fn runs_text(&self, parts: &[&str]) -> bool {
        if parts.is_empty() {
            return false;
        }
        self.recipes.values().any(|recipe| {
            let code = recipe.code_text();
            parts.iter().all(|part| code.contains(part))
        }) || self.modules.values().any(|module| module.runs_text(parts))
    }

    /// Repository-relative POSIX paths of all files loaded via `import` /
    /// `import?` directives or `mod` submodule declarations (excluding the root
    /// `justfile` itself).
    #[cfg(test)]
    pub(crate) fn imported_files(&self) -> &BTreeSet<String> {
        &self.imported_files
    }

    /// Static literal-import modularity violations (`R4`, owner decision `P18`):
    /// rejects `mod` declarations, glob imports, optional `import?`,
    /// `set allow-duplicate-recipes`, and settings or exports placed outside
    /// the root `justfile`.
    #[cfg(test)]
    pub(crate) fn hygiene_violations(&self) -> &[String] {
        &self.hygiene_violations
    }

    /// Resolves the recipe namepaths invoked by a `just <args...>` argument
    /// slice, accounting for recipe parameter counts and submodule prefixes
    /// (`just mod recipe` and `just mod::recipe`).
    #[cfg(test)]
    pub(crate) fn recipe_names_in_invocation(&self, args: &[&str]) -> Vec<String> {
        let mut names = Vec::new();
        let mut index = 0;
        while index < args.len() {
            let token = args[index];
            if token.starts_with('-') {
                index += 1;
                continue;
            }
            if let Some(recipe) = self.resolve_recipe(token) {
                names.push(recipe.namepath.clone());
                if recipe.takes_variadic {
                    break;
                }
                index += 1 + recipe.parameter_count;
                continue;
            }
            if let Some(module) = self.modules.get(token)
                && let Some(next) = args.get(index + 1)
                && let Some(recipe) = module.resolve_recipe(next)
            {
                names.push(recipe.namepath.clone());
                if recipe.takes_variadic {
                    break;
                }
                index += 2 + recipe.parameter_count;
                continue;
            }
            break;
        }
        names
    }
}

impl Recipe {
    fn from_dump(dump: &DumpRecipe, #[cfg(test)] source_file: String) -> Self {
        let body_lines = dump
            .body
            .iter()
            .map(|line| render_body_line(line))
            .collect();
        #[cfg(test)]
        let dependencies = dump
            .dependencies
            .iter()
            .map(|dep| dep.recipe.clone())
            .collect();
        #[cfg(test)]
        let takes_variadic = dump
            .parameters
            .iter()
            .any(|param| matches!(param.kind.as_str(), "plus" | "star"));
        #[cfg(test)]
        let parameter_count = dump.parameters.len();
        Self {
            #[cfg(test)]
            namepath: dump.namepath.clone(),
            #[cfg(test)]
            source_file,
            #[cfg(test)]
            dependencies,
            #[cfg(test)]
            parameter_count,
            #[cfg(test)]
            takes_variadic,
            body_lines,
        }
    }
}

fn render_body_line(fragments: &[serde_json::Value]) -> String {
    let mut rendered = String::new();
    for fragment in fragments {
        match fragment {
            serde_json::Value::String(text) => rendered.push_str(text),
            serde_json::Value::Array(items) => {
                rendered.push_str("{{");
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        rendered.push(' ');
                    }
                    render_expression(item, &mut rendered);
                }
                rendered.push_str("}}");
            }
            other => rendered.push_str(&other.to_string()),
        }
    }
    rendered
}

fn render_expression(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::String(text) => out.push_str(text),
        serde_json::Value::Array(items) => {
            let Some(tag) = items.first().and_then(serde_json::Value::as_str) else {
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(' ');
                    }
                    render_expression(item, out);
                }
                return;
            };
            match tag {
                "variable" => {
                    if let Some(name) = items.get(1).and_then(serde_json::Value::as_str) {
                        out.push_str(name);
                    }
                }
                "call" => {
                    if let Some(name) = items.get(1).and_then(serde_json::Value::as_str) {
                        out.push_str(name);
                        out.push('(');
                        for (index, arg) in items.iter().skip(2).enumerate() {
                            if index > 0 {
                                out.push_str(", ");
                            }
                            render_expression(arg, out);
                        }
                        out.push(')');
                    }
                }
                "evaluate" => {
                    out.push('`');
                    if let Some(command) = items.get(1).and_then(serde_json::Value::as_str) {
                        out.push_str(command);
                    }
                    out.push('`');
                }
                "concatenate" => {
                    for arg in items.iter().skip(1) {
                        render_expression(arg, out);
                    }
                }
                "join" => {
                    for (index, arg) in items.iter().skip(1).enumerate() {
                        if index > 0 {
                            out.push('/');
                        }
                        render_expression(arg, out);
                    }
                }
                _ => {
                    for (index, arg) in items.iter().skip(1).enumerate() {
                        if index > 0 {
                            out.push(' ');
                        }
                        render_expression(arg, out);
                    }
                }
            }
        }
        other => out.push_str(&other.to_string()),
    }
}

#[cfg(test)]
struct SourceMetadata {
    imported_files: BTreeSet<String>,
    recipe_sources: BTreeMap<String, String>,
    hygiene_violations: Vec<String>,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
struct ImportDirective {
    path: String,
    optional: bool,
}

#[cfg(test)]
impl ImportDirective {
    fn is_glob(&self) -> bool {
        self.path.contains(['*', '?', '[', ']', '{', '}'])
    }
}

#[cfg(test)]
#[derive(Default)]
struct FileDirectives {
    imports: Vec<ImportDirective>,
    has_mod: bool,
    settings: Vec<String>,
    exports: Vec<String>,
    exported_names: BTreeSet<String>,
    recipes: Vec<String>,
}

#[cfg(test)]
fn collect_source_metadata(root: &Path, dump: &Dump) -> Result<SourceMetadata> {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| normalize_path(root));
    let mut imported_files = BTreeSet::new();
    let mut recipe_sources = BTreeMap::new();
    let mut violations = BTreeSet::new();
    let mut root_exports = BTreeSet::new();

    if dump.settings.allow_duplicate_recipes {
        violations.insert("set allow-duplicate-recipes is forbidden".to_owned());
    }
    for module_name in dump.modules.keys() {
        violations.insert(format!("mod declaration `{module_name}` is forbidden"));
    }

    walk_namespace(
        root,
        &canonical_root,
        dump,
        None,
        &mut imported_files,
        &mut recipe_sources,
        &mut violations,
        &mut root_exports,
    )?;

    for (name, assignment) in &dump.assignments {
        if assignment.export && !root_exports.contains(name) {
            violations.insert(format!("non-root export `{name}`"));
        }
    }

    Ok(SourceMetadata {
        imported_files,
        recipe_sources,
        hygiene_violations: violations.into_iter().collect(),
    })
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "recursive walk shares mutable accumulators across root and module namespaces"
)]
fn walk_namespace(
    root: &Path,
    canonical_root: &Path,
    dump: &Dump,
    module_prefix: Option<&str>,
    imported_files: &mut BTreeSet<String>,
    recipe_sources: &mut BTreeMap<String, String>,
    violations: &mut BTreeSet<String>,
    root_exports: &mut BTreeSet<String>,
) -> Result<()> {
    let mut seen_sources = BTreeSet::new();
    let mut todo_sources = vec![dump.source.clone()];

    while let Some(source) = todo_sources.pop() {
        let canonical = std::fs::canonicalize(&source).unwrap_or_else(|_| normalize_path(&source));
        if !seen_sources.insert(canonical.clone()) {
            continue;
        }
        let source_rel = repo_relative_path(&canonical, root, canonical_root)?;
        let is_root = module_prefix.is_none() && source_rel == "justfile";
        let Ok(text) = std::fs::read_to_string(&canonical) else {
            continue;
        };
        let directives = parse_file_directives(&text);
        if directives.has_mod {
            violations.insert(format!("mod declaration in {source_rel} is forbidden"));
        }
        if is_root {
            root_exports.extend(directives.exported_names);
        } else {
            for setting in directives.settings {
                violations.insert(format!("non-root setting in {source_rel}: {setting}"));
            }
            for export in directives.exports {
                violations.insert(format!("non-root export in {source_rel}: {export}"));
            }
        }
        for recipe in directives.recipes {
            let namepath = match module_prefix {
                Some(prefix) => format!("{prefix}::{recipe}"),
                None => recipe,
            };
            recipe_sources.insert(namepath, source_rel.clone());
        }
        let parent = canonical.parent().unwrap_or(canonical_root);
        for import in directives.imports {
            if import.optional {
                violations.insert(format!(
                    "optional import? `{}` in {source_rel} is forbidden",
                    import.path
                ));
            }
            if import.is_glob() {
                violations.insert(format!(
                    "glob import `{}` in {source_rel} is forbidden",
                    import.path
                ));
            }
            let resolved = normalize_path(&parent.join(&import.path));
            let repo_relative = repo_relative_path(&resolved, root, canonical_root)?;
            imported_files.insert(repo_relative);
            if resolved.is_file() {
                todo_sources.push(resolved);
            }
        }
    }

    for (name, module) in &dump.modules {
        let canonical = std::fs::canonicalize(&module.source)
            .unwrap_or_else(|_| normalize_path(&module.source));
        imported_files.insert(repo_relative_path(&canonical, root, canonical_root)?);
        let child_prefix = match module_prefix {
            Some(prefix) => format!("{prefix}::{name}"),
            None => name.clone(),
        };
        walk_namespace(
            root,
            canonical_root,
            module,
            Some(&child_prefix),
            imported_files,
            recipe_sources,
            violations,
            root_exports,
        )?;
    }
    Ok(())
}

#[cfg(test)]
fn parse_import_directives(text: &str) -> Vec<ImportDirective> {
    parse_file_directives(text).imports
}

#[cfg(test)]
fn parse_file_directives(text: &str) -> FileDirectives {
    let mut directives = FileDirectives::default();
    let mut multiline_delimiter: Option<&str> = None;
    let mut pending_continuation = String::new();

    for raw_line in text.lines() {
        if let Some(delim) = multiline_delimiter {
            if raw_line.contains(delim) {
                multiline_delimiter = None;
            }
            continue;
        }
        let line: std::borrow::Cow<'_, str> = if pending_continuation.is_empty() {
            // Only top-level statements (column 0) are directives or recipe headers.
            if raw_line.starts_with(char::is_whitespace) || raw_line.starts_with('#') {
                continue;
            }
            if let Some(stripped) = raw_line.strip_suffix('\\') {
                pending_continuation.push_str(stripped);
                continue;
            }
            std::borrow::Cow::Borrowed(raw_line)
        } else {
            pending_continuation.push(' ');
            pending_continuation.push_str(raw_line.trim_start());
            if pending_continuation.ends_with('\\') {
                pending_continuation.pop();
                continue;
            }
            std::borrow::Cow::Owned(std::mem::take(&mut pending_continuation))
        };

        let trimmed = line.as_ref().trim_end();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') {
            if has_export_attribute(trimmed) {
                directives.exports.push(trimmed.to_owned());
            }
            continue;
        }

        for delim in ["\"\"\"", "'''"] {
            if trimmed.matches(delim).count() % 2 == 1 {
                multiline_delimiter = Some(delim);
                break;
            }
        }
        if multiline_delimiter.is_some() {
            // Still record export/set if it opens a multiline string on the same line.
            record_set_or_export(trimmed, &mut directives);
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("import") {
            let (optional, after_opt) = match rest.strip_prefix('?') {
                Some(after) => (true, after),
                None => (false, rest),
            };
            if after_opt.starts_with([' ', '\t'])
                && let Some(path) = parse_quoted_string(after_opt.trim_start())
            {
                directives.imports.push(ImportDirective { path, optional });
                continue;
            }
        }

        if let Some(rest) = trimmed.strip_prefix("mod") {
            let after_opt = rest.strip_prefix('?').unwrap_or(rest);
            if after_opt.starts_with([' ', '\t']) {
                directives.has_mod = true;
                continue;
            }
        }

        if record_set_or_export(trimmed, &mut directives) {
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("alias")
            && rest.starts_with([' ', '\t'])
        {
            continue;
        }

        if let Some(recipe_name) = parse_recipe_header(trimmed) {
            directives.recipes.push(recipe_name.to_owned());
        }
    }

    directives
}

/// Records a top-level `set` or `export` directive if `trimmed` begins with one.
#[cfg(test)]
fn record_set_or_export(trimmed: &str, directives: &mut FileDirectives) -> bool {
    if let Some(rest) = trimmed.strip_prefix("set")
        && rest.starts_with([' ', '\t'])
    {
        directives.settings.push(trimmed.to_owned());
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("export")
        && rest.starts_with([' ', '\t'])
    {
        directives.exports.push(trimmed.to_owned());
        if let Some(name) = assignment_name(rest.trim_start()) {
            directives.exported_names.insert(name.to_owned());
        }
        return true;
    }
    false
}

/// Whether a Just `[...]` attribute line contains the exact `export` attribute
/// token outside quoted strings and parenthesised attribute arguments.
#[cfg(test)]
fn has_export_attribute(line: &str) -> bool {
    let inner = line.strip_prefix('[').unwrap_or(line);
    let inner = inner.strip_suffix(']').unwrap_or(inner);
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut paren_depth: usize = 0;
    let mut token = String::new();
    let flush = |tok: &mut String| {
        let matched = tok == "export";
        tok.clear();
        matched
    };
    for ch in inner.chars() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if q == '"' && ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                if flush(&mut token) {
                    return true;
                }
                in_quote = Some(ch);
            }
            '(' => {
                if flush(&mut token) {
                    return true;
                }
                paren_depth += 1;
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
            }
            c if paren_depth == 0 && (c.is_ascii_alphanumeric() || c == '_' || c == '-') => {
                token.push(c);
            }
            _ => {
                if flush(&mut token) {
                    return true;
                }
            }
        }
    }
    flush(&mut token)
}

#[cfg(test)]
fn assignment_name(input: &str) -> Option<&str> {
    let ident_len = input
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-')
        .count();
    if ident_len == 0 {
        return None;
    }
    let name = &input[..ident_len];
    let rest = input[ident_len..].trim_start();
    rest.starts_with(":=").then_some(name)
}

#[cfg(test)]
fn parse_recipe_header(line: &str) -> Option<&str> {
    let stripped = line.strip_prefix('@').unwrap_or(line);
    let ident_len = stripped
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-')
        .count();
    if ident_len == 0 {
        return None;
    }
    let name = &stripped[..ident_len];
    let rest = &stripped[ident_len..];
    if rest.trim_start().starts_with(":=") {
        return None;
    }
    // Recipe header must have a `:` separator after the name (and optional params).
    if rest.starts_with(':') || (rest.starts_with([' ', '\t']) && rest.contains(':')) {
        Some(name)
    } else {
        None
    }
}

#[cfg(test)]
fn parse_quoted_string(input: &str) -> Option<String> {
    let quote = input.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let mut out = String::new();
    let mut chars = input[quote.len_utf8()..].chars();
    while let Some(character) = chars.next() {
        if character == quote {
            return Some(out);
        }
        if quote == '"' && character == '\\' {
            let escaped = chars.next()?;
            out.push(escaped);
        } else {
            out.push(character);
        }
    }
    None
}

#[cfg(test)]
fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

#[cfg(test)]
fn repo_relative_path(path: &Path, root: &Path, canonical_root: &Path) -> Result<String> {
    let relative = path
        .strip_prefix(canonical_root)
        .or_else(|_| path.strip_prefix(root))
        .with_context(|| {
            format!(
                "justfile import {} escapes repository root {}",
                path.display(),
                canonical_root.display()
            )
        })?;
    Ok(relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_recipes_aliases_dependencies_imports_and_modules() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("ci/just")).expect("mkdir ci/just");
        std::fs::write(
            dir.path().join("ci/just/nested.just"),
            "nested-recipe:\n    echo ci/nested.sh\n",
        )
        .expect("write nested");
        std::fs::write(
            dir.path().join("ci/just/sub.just"),
            "import 'nested.just'\nimported-recipe: nested-recipe\n    echo ci/sub.sh\n",
        )
        .expect("write sub");
        std::fs::write(
            dir.path().join("ci/just/modfile.just"),
            "alias mod-alias := mod-recipe\nmod-recipe:\n    echo ci/mod.sh\n",
        )
        .expect("write modfile");
        std::fs::write(
            dir.path().join("justfile"),
            "\
import 'ci/just/sub.just'
import? \"extra/optional.just\"
mod mymod 'ci/just/modfile.just'

alias check := lint

lint: imported-recipe
    # comment with not-executed-tool
    cargo clippy --workspace
    {{ just_executable() }} helper

helper:
    echo ok

_suite suite form=\"\":
    echo {{ suite }} {{ form }}

features-tests:
    echo features

clients-tests:
    echo clients
",
        )
        .expect("write justfile");

        let justfile = Justfile::load(dir.path()).expect("load justfile");

        assert!(justfile.has_recipe_or_alias("lint"));
        assert!(justfile.has_recipe_or_alias("check"));
        assert!(justfile.has_recipe_or_alias("imported-recipe"));
        assert!(justfile.has_recipe_or_alias("nested-recipe"));
        assert!(justfile.has_recipe_or_alias("mymod::mod-recipe"));
        assert!(justfile.has_recipe_or_alias("mymod::mod-alias"));
        assert!(!justfile.has_recipe_or_alias("no-such-recipe"));

        let lint = justfile.resolve_recipe("check").expect("alias resolves");
        assert_eq!(lint.namepath, "lint");
        assert_eq!(lint.dependencies, vec!["imported-recipe"]);
        let lint_code: Vec<&str> = lint.code_lines().collect();
        assert_eq!(
            lint_code,
            vec!["cargo clippy --workspace", "{{just_executable()}} helper"]
        );

        assert!(justfile.runs_text(&["cargo clippy --workspace"]));
        assert!(justfile.runs_text(&["echo", "ci/mod.sh"]));
        assert!(!justfile.runs_text(&["not-executed-tool"]));

        assert_eq!(
            justfile.imported_files(),
            &BTreeSet::from([
                "ci/just/modfile.just".to_owned(),
                "ci/just/nested.just".to_owned(),
                "ci/just/sub.just".to_owned(),
                "extra/optional.just".to_owned(),
            ])
        );

        assert_eq!(
            justfile.recipe_names_in_invocation(&["features-tests", "clients-tests"]),
            vec!["features-tests", "clients-tests"]
        );
        assert_eq!(
            justfile.recipe_names_in_invocation(&["_suite", "t2", "all"]),
            vec!["_suite"]
        );
        assert_eq!(
            justfile.recipe_names_in_invocation(&["mymod", "mod-alias"]),
            vec!["mymod::mod-recipe"]
        );
        for (name, expected_source) in [
            ("lint", "justfile"),
            ("imported-recipe", "ci/just/sub.just"),
            ("nested-recipe", "ci/just/nested.just"),
            ("mymod::mod-recipe", "ci/just/modfile.just"),
        ] {
            assert_eq!(
                justfile.resolve_recipe(name).expect(name).source_file,
                expected_source
            );
        }
    }

    #[test]
    fn hygiene_accepts_thin_root_with_literal_imports() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("ci/just")).expect("mkdir ci/just");
        std::fs::write(
            dir.path().join("ci/just/dev.just"),
            "# developer helper\nfmt:\n    echo fmt\n",
        )
        .expect("write dev.just");
        std::fs::write(
            dir.path().join("justfile"),
            "\
set shell := [\"bash\", \"-euo\", \"pipefail\", \"-c\"]
export NEXTEST_DOUBLE_SPAWN := \"0\"
shared := \"ok\"

default:
    @just --list

import 'ci/just/dev.just'
",
        )
        .expect("write justfile");

        let justfile = Justfile::load(dir.path()).expect("load clean justfile");
        assert_eq!(justfile.hygiene_violations(), Vec::<String>::new());
    }

    #[test]
    fn hygiene_rejects_mod_optional_import_duplicate_recipes_and_non_root_settings_or_exports() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("ci/just")).expect("mkdir ci/just");

        // 1. mod declaration
        std::fs::write(dir.path().join("ci/just/sub.just"), "a:\n    echo a\n")
            .expect("write sub.just");
        std::fs::write(
            dir.path().join("justfile"),
            "mod sub 'ci/just/sub.just'\ndefault:\n    @just --list\n",
        )
        .expect("write justfile");
        let loaded = Justfile::load(dir.path()).expect("load mod");
        let violations = loaded.hygiene_violations();
        assert!(
            violations.iter().any(|v| v.contains("mod")),
            "expected mod violation, got {violations:?}"
        );

        // 2. optional import?
        std::fs::write(
            dir.path().join("justfile"),
            "import? 'ci/just/optional.just'\ndefault:\n    @just --list\n",
        )
        .expect("write optional import");
        let loaded = Justfile::load(dir.path()).expect("load optional");
        let violations = loaded.hygiene_violations();
        assert!(
            violations.iter().any(|v| v.contains("import?")),
            "expected import? violation, got {violations:?}"
        );

        // 3. allow-duplicate-recipes
        std::fs::write(
            dir.path().join("justfile"),
            "set allow-duplicate-recipes\ndefault:\n    @just --list\n",
        )
        .expect("write duplicate recipes");
        let loaded = Justfile::load(dir.path()).expect("load duplicate");
        let violations = loaded.hygiene_violations();
        assert!(
            violations
                .iter()
                .any(|v| v.contains("allow-duplicate-recipes")),
            "expected allow-duplicate-recipes violation, got {violations:?}"
        );

        // 4. non-root setting and export
        std::fs::write(
            dir.path().join("ci/just/bad.just"),
            "set quiet\nexport LEAKED := \"1\"\nbad:\n    echo bad\n",
        )
        .expect("write bad.just");
        std::fs::write(
            dir.path().join("justfile"),
            "default:\n    @just --list\nimport 'ci/just/bad.just'\n",
        )
        .expect("write non-root setting/export");
        let loaded = Justfile::load(dir.path()).expect("load non-root");
        let violations = loaded.hygiene_violations();
        assert!(
            violations.iter().any(|v| v.contains("non-root setting")),
            "expected non-root setting violation, got {violations:?}"
        );
        assert!(
            violations.iter().any(|v| v.contains("non-root export")),
            "expected non-root export violation, got {violations:?}"
        );

        // 5. glob import syntax check
        let glob_directives = parse_import_directives("import 'ci/just/*.just'\n");
        assert!(
            glob_directives.iter().any(ImportDirective::is_glob),
            "expected glob import detection, got {glob_directives:?}"
        );
    }

    #[test]
    fn fails_closed_on_missing_or_invalid_justfile() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(Justfile::load(dir.path()).is_err());

        std::fs::write(dir.path().join("justfile"), "broken := [\n").expect("write invalid");
        assert!(Justfile::load(dir.path()).is_err());
    }

    #[test]
    fn hygiene_flags_non_root_multiline_set_and_exact_export_attribute() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("ci/just")).expect("mkdir ci/just");

        // 1. Non-root multiline `set shell := ["""\nsh\n""", "-c"]` must be flagged.
        std::fs::write(
            dir.path().join("ci/just/multi.just"),
            "set shell := [\"\"\"\nsh\n\"\"\", \"-c\"]\nfoo:\n    echo hi\n",
        )
        .expect("write multi.just");
        std::fs::write(
            dir.path().join("justfile"),
            "default:\n    @just --list\nimport 'ci/just/multi.just'\n",
        )
        .expect("write justfile");
        let loaded = Justfile::load(dir.path()).expect("load multi");
        let violations = loaded.hygiene_violations();
        assert!(
            violations.iter().any(|v| v.contains("non-root setting")),
            "expected non-root multiline set violation, got {violations:?}"
        );

        // 2. Benign `[doc("export metrics")]` must be accepted.
        std::fs::write(
            dir.path().join("ci/just/multi.just"),
            "[doc(\"export metrics\")]\nfoo:\n    echo hi\n",
        )
        .expect("write doc attr");
        let loaded = Justfile::load(dir.path()).expect("load doc attr");
        assert_eq!(
            loaded.hygiene_violations(),
            Vec::<String>::new(),
            "[doc(\"export metrics\")] must not be flagged as export"
        );

        // 3. Exact `[export]` and `[private, export]` attributes must be flagged
        //    by `parse_file_directives`, while `[doc("export metrics")]` is not.
        let doc_directives =
            parse_file_directives("[doc(\"export metrics\")]\nfoo:\n    echo hi\n");
        assert!(
            doc_directives.exports.is_empty(),
            "[doc(\"export metrics\")] must not record an export: {:?}",
            doc_directives.exports
        );
        let export_directives = parse_file_directives("[export]\nFOO := \"1\"\n");
        assert_eq!(export_directives.exports, vec!["[export]"]);
        let multi_attr = parse_file_directives("[private, export]\nFOO := \"1\"\n");
        assert_eq!(multi_attr.exports, vec!["[private, export]"]);

        assert!(!has_export_attribute("[doc(\"export metrics\")]"));
        assert!(!has_export_attribute("[doc('export')]"));
        assert!(!has_export_attribute("[no-export]"));
        assert!(has_export_attribute("[export]"));
        assert!(has_export_attribute("[private, export]"));
        assert!(has_export_attribute("[doc(\"export\"), export]"));
    }
}
