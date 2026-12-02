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
}

/// One recipe from `just --dump --dump-format json`.
#[derive(Debug)]
pub(crate) struct Recipe {
    #[cfg(test)]
    pub(crate) namepath: String,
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
    #[serde(default)]
    modules: BTreeMap<String, Dump>,
    #[serde(default)]
    recipes: BTreeMap<String, DumpRecipe>,
    #[cfg(test)]
    source: PathBuf,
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
        let imported_files = collect_imported_files(root, &dump)?;
        let parsed = Self::from_dump(
            dump,
            #[cfg(test)]
            imported_files,
        );
        Ok(parsed)
    }

    fn from_dump(dump: Dump, #[cfg(test)] imported_files: BTreeSet<String>) -> Self {
        let recipes = dump
            .recipes
            .into_iter()
            .map(|(name, recipe)| (name, Recipe::from_dump(&recipe)))
            .collect();
        let aliases = dump
            .aliases
            .into_iter()
            .map(|(name, alias)| (name, alias.target))
            .collect();
        let modules = dump
            .modules
            .into_iter()
            .map(|(name, module)| {
                (
                    name,
                    Self::from_dump(
                        module,
                        #[cfg(test)]
                        BTreeSet::new(),
                    ),
                )
            })
            .collect();
        Self {
            recipes,
            aliases,
            modules,
            #[cfg(test)]
            imported_files,
        }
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
    fn from_dump(dump: &DumpRecipe) -> Self {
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
fn collect_imported_files(root: &Path, dump: &Dump) -> Result<BTreeSet<String>> {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| normalize_path(root));
    let mut imported = BTreeSet::new();
    let mut seen_sources = BTreeSet::new();
    let mut todo_sources = Vec::new();

    todo_sources.push(dump.source.clone());
    collect_module_sources(dump, &canonical_root, &mut imported, &mut todo_sources)?;

    while let Some(source) = todo_sources.pop() {
        let canonical = std::fs::canonicalize(&source).unwrap_or_else(|_| normalize_path(&source));
        if !seen_sources.insert(canonical.clone()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&canonical) else {
            continue;
        };
        let parent = canonical.parent().unwrap_or(&canonical_root);
        for raw_import in parse_import_directives(&text) {
            let resolved = normalize_path(&parent.join(&raw_import));
            let repo_relative = repo_relative_path(&resolved, root, &canonical_root)?;
            imported.insert(repo_relative);
            if resolved.is_file() {
                todo_sources.push(resolved);
            }
        }
    }

    Ok(imported)
}

#[cfg(test)]
fn collect_module_sources(
    dump: &Dump,
    canonical_root: &Path,
    imported: &mut BTreeSet<String>,
    todo_sources: &mut Vec<PathBuf>,
) -> Result<()> {
    for module in dump.modules.values() {
        let canonical = std::fs::canonicalize(&module.source)
            .unwrap_or_else(|_| normalize_path(&module.source));
        imported.insert(repo_relative_path(
            &canonical,
            canonical_root,
            canonical_root,
        )?);
        todo_sources.push(canonical);
        collect_module_sources(module, canonical_root, imported, todo_sources)?;
    }
    Ok(())
}

#[cfg(test)]
fn parse_import_directives(text: &str) -> Vec<String> {
    let mut imports = Vec::new();
    let mut multiline_delimiter: Option<&str> = None;

    for line in text.lines() {
        if let Some(delim) = multiline_delimiter {
            if line.contains(delim) {
                multiline_delimiter = None;
            }
            continue;
        }
        // Only top-level directives (column 0) are valid `import` statements.
        if line.starts_with(char::is_whitespace) || line.starts_with('#') {
            continue;
        }
        for delim in ["\"\"\"", "'''"] {
            if line.matches(delim).count() % 2 == 1 {
                multiline_delimiter = Some(delim);
                break;
            }
        }
        if multiline_delimiter.is_some() {
            continue;
        }
        let Some(rest) = line.strip_prefix("import") else {
            continue;
        };
        let rest = rest.strip_prefix('?').unwrap_or(rest);
        if !rest.starts_with([' ', '\t']) {
            continue;
        }
        let rest = rest.trim_start();
        if let Some(path) = parse_quoted_string(rest) {
            imports.push(path);
        }
    }

    imports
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
    }

    #[test]
    fn fails_closed_on_missing_or_invalid_justfile() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(Justfile::load(dir.path()).is_err());

        std::fs::write(dir.path().join("justfile"), "broken := [\n").expect("write invalid");
        assert!(Justfile::load(dir.path()).is_err());
    }
}
