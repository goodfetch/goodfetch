//! Path classification predicates for `xtask affected` selection: identifies
//! visual inputs, codegen test inputs, TLC model inputs, prompt-affecting
//! paths, and language-specific files in dual-manifest packages.

use std::path::Path;

use super::RepoPath;
use super::workspace::{Model, is_visual_test};
use crate::{screenshots, tlc};

/// Folders and segments of prompt-affecting paths (ADR 0065): skills, the
/// protocol crate whose doc comments are the catalog's descriptions, prompts
/// and request snapshots. A ticket that adds prompts or request snapshots
/// keeps them in a folder named so.
const PROMPT_FOLDERS: [&str; 2] = ["skills", CATALOG_CRATE];

/// The crate whose types are the catalog, from which the docs' reference and
/// samples are generated too.
pub(super) const CATALOG_CRATE: &str = "crates/goodfetch-protocol";

/// Internal `docs/` directories excluded from Docusaurus publishing
/// (matching `docs_site::UNPUBLISHED`): editing them must not trigger
/// `Job::Docs` or `docs-site-*` steps (#4387).
pub(crate) const UNPUBLISHED_DOCS_FOLDERS: [&str; 3] =
    ["docs/adr/", "docs/agents/", "docs/testing/"];

/// Whether `path` (repository-relative, forward slashes) lives under `docs/`
/// and feeds the Docusaurus docs site.
pub(crate) fn is_published_docs_path(path: &str) -> bool {
    path.starts_with("docs/")
        && !UNPUBLISHED_DOCS_FOLDERS
            .iter()
            .any(|folder| path.starts_with(folder))
}
const PROMPT_SEGMENTS: [&str; 2] = ["prompts", "request-snapshots"];

/// What the visual job reads besides its tests and the code they exercise:
/// the runner configs that define the `visual` projects, the pinned
/// Playwright image and the scripts that run it (ADR 0073).
pub(super) const VISUAL_INPUTS: [&str; 4] = [
    "playwright.config.ts",
    "vitest.config.ts",
    "ci/visual",
    "ci/vm/visual.sh",
];

/// Whether the path is a visual test, a Reference screenshot or one of the
/// visual job's own inputs, which select the job whatever owns them, even
/// when the change deletes them.
pub(super) fn is_visual_input(path: &RepoPath) -> bool {
    let name = path.as_str().rsplit('/').next().unwrap_or_default();
    is_visual_test(name)
        || screenshots::is_reference_screenshot(Path::new(path.as_str()))
        || VISUAL_INPUTS.iter().any(|input| path.is_in(input))
}

/// What only xtask's codegen tests (`xtask/tests/it/codegen.rs`) check, as
/// `tests/` tests the Quick suite never runs. `xtask codegen` writes their
/// fixture's committed outputs and SDK layers from xtask's own code and the
/// protocol crate's, and the fixture holds some of the protocol crate's files
/// as they are: the emitter and the xtask modules it renders through
/// (Feature schemas and inventory, the licence allowlist, the refusal
/// samples, the skew jobs, the Product version, the Products' folders), the
/// protocol files the fixture copies, those whose items the emitter writes into the fixture (the
/// Attached engine's name, the engine path variables, the format and refusal
/// types), and the tests' own file and fixture. A change to one can leave the
/// fixture's copy, its committed outputs or the SDK layer snapshots stale
/// without a red Quick suite, as commit f6abad1cf did (issue 2892).
const CODEGEN_TEST_INPUTS: [&str; 20] = [
    "xtask/src/codegen.rs",
    "xtask/src/codegen",
    "xtask/src/features.rs",
    "xtask/src/features",
    "xtask/src/license_allowlist.rs",
    "xtask/src/compat/jobs.rs",
    "xtask/src/compat/refusals.rs",
    "xtask/src/product_version.rs",
    "xtask/src/products.rs",
    "crates/goodfetch-protocol/src/catalog.rs",
    "crates/goodfetch-protocol/src/catalog",
    "crates/goodfetch-protocol/src/wire_name.rs",
    "crates/goodfetch-protocol/src/secret_reference.rs",
    "crates/goodfetch-protocol/src/cli.rs",
    "crates/goodfetch-protocol/src/settings/deployment.rs",
    "crates/goodfetch-protocol/src/formats.rs",
    "crates/goodfetch-protocol/src/refusals.rs",
    "xtask/tests/it/codegen.rs",
    "xtask/tests/it/fixtures/codegen",
    "xtask/tests/it/workspace.rs",
];

/// The file-name prefix of the codegen tests' insta snapshots.
const CODEGEN_TEST_SNAPSHOTS: &str = "xtask/tests/it/snapshots/it__codegen__";

/// Whether a change to the path can turn xtask's codegen tests red.
pub(super) fn is_codegen_test_input(path: &RepoPath) -> bool {
    CODEGEN_TEST_INPUTS.iter().any(|input| path.is_in(input))
        || path.as_str().starts_with(CODEGEN_TEST_SNAPSHOTS)
}

/// What TLC's job reads besides the models: the pinned tools, the
/// trace-validation spec template and the command that fetches the tools
/// and runs TLC. A change to one selects every model.
pub(super) const TLC_INPUTS: [&str; 4] = [
    tlc::TOOLS_FILE,
    tlc::TEMPLATE_FOLDER,
    "xtask/src/tlc.rs",
    "xtask/src/tlc",
];

/// Whether a change to the path reaches the model: a file of its folder, or
/// of a module it traces.
pub(super) fn reaches_model(path: &RepoPath, model: &Model) -> bool {
    path.is_in(model.folder.as_str()) || model.traces.iter().any(|trace| path.is_in(trace.as_str()))
}

pub(super) fn is_prompt_affecting(path: &RepoPath) -> bool {
    PROMPT_FOLDERS.iter().any(|folder| path.is_in(folder))
        || path
            .as_str()
            .split('/')
            .any(|segment| PROMPT_SEGMENTS.contains(&segment))
}

pub(super) fn is_typescript_file(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    let ext = Path::new(file).extension();
    file == "package.json"
        || (file.starts_with("tsconfig") && ext.is_some_and(|e| e.eq_ignore_ascii_case("json")))
        || path.contains("/__snapshots__/")
        || ext.is_some_and(|e| {
            ["ts", "tsx", "mts", "cts", "js", "mjs", "cjs"]
                .iter()
                .any(|candidate| e.eq_ignore_ascii_case(candidate))
        })
}

pub(super) fn is_python_file(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    let ext = Path::new(file).extension();
    file == "pyproject.toml"
        || file == "py.typed"
        || ext.is_some_and(|e| e.eq_ignore_ascii_case("py") || e.eq_ignore_ascii_case("pyi"))
}
