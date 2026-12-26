//! `xtask codegen` (ADRs 0038, 0087, 0094 and 0095): emits the JSON Schema
//! bundle and catalog file from `goodfetch-protocol`'s types through
//! schemars (`emit`), and writes from them every generated file: each
//! Product's projection, the names only Foxhound carries, the namespaces of
//! the commands Collie's executable generates, the cargo-deny
//! `wrappers` list of Foxhound's crates and Collie's ban of them, cargo-deny's
//! copy of the license allowlist, each SDK package's `generated/` layer,
//! each registered format's refusal cases (ADR 0066), the Journey files'
//! schema on its own, `journeys/journey.schema.json`, for
//! editors and the TypeScript and Python helpers (ADR 0063), and the result
//! document's types those helpers write it with, in their `test-support/`
//! packages. It also commits
//! the JSON Schemas of `goodfetch-test-support`'s file types, which
//! `goodfetch-test-env --print-schemas` prints (ADR 0062), the script
//! format's among the engine scripts (ADR 0069), and `goodfetch-cdp`'s CDP
//! bindings, from the pinned Chromium's protocol file (spec #577), and the
//! facts tests read across crates and languages (`facts`): the Secret
//! canary kinds, the pinned browser builds and the `tracing` targets, each
//! written from its one source in Rust for test support, `xtask` and the
//! TypeScript and Python helpers.
//! It writes the resolved-address classification's table into
//! `goodfetch-engine`, from IANA's special-purpose registries committed
//! beside it with their date (ADR 0067), and the label values of
//! `goodfetch.counted_work`, from `goodfetch-counted-work`'s rows (ADR 0140).
//! It writes the Release suite's skew jobs, as `xtask compat jobs` does
//! (ADR 0066), and Foxhound's Python adapters' copies of the helper that
//! bounds a finite Dataset read.
//!
//! `--check` regenerates in memory what `xtask codegen` writes itself and
//! fails on any difference. It runs neither outside generator: the output of
//! `json-schema-to-typescript` and `datamodel-code-generator` is checked
//! against what was recorded when it was written: the digest of its input
//! and options, and its tools' versions as the lockfiles pin them (a type,
//! an option or a version changed and not regenerated), and the digest of
//! itself (a hand edit). Both generators' files open with `xtask codegen`'s
//! own header; the Python models have Google docstrings in ruff's format.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and process bans target async crates (STYLE.md)"
)]

mod cdp;
mod counted_work;
mod deny;
mod deploy;
mod deprecated_settings;
mod digest;
mod emit;
mod emitter;
mod error_codes;
mod executables;
mod facts;
mod handles;
mod helpers;
mod inputs;
mod launch_args;
mod layer;
mod lent_commands;
mod members;
mod names;
mod open_values;
mod plugin_suites;
mod projection;
mod python;
mod quality_register;
mod refused;
mod rust;
mod settings_tree;
mod skills;
mod special_purpose;
mod test_support;
mod typescript;
mod wire_vectors;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value};

use crate::check::Finding;
use crate::compat;
use crate::environment::Environment;
use crate::features;
use crate::product_version;
use crate::tree::{self, PLUGIN_MANIFEST_SCHEMA, PLUGIN_PROTOCOL_SCHEMA, PROTOCOL_GENERATED};
use emit::JOURNEY_FILES;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::{daemon, naming};
pub(crate) use inputs::{is_input, matching_stdin};
use layer::Layer;
pub(crate) use members::{
    HandleMember, SdkReference, SdkSignatures, handle_entries, handle_members, sdk_signatures,
};
pub(crate) use naming::{camel, pascal, rust_snake, rust_type, snake};

/// A generated method and the public declaration shown in the API reference.
/// Python properties and listener overloads retain their decorators.
struct Method {
    declaration: String,
    source: String,
}

/// The paragraph a Rust or Python member's doc ends with when it serves an
/// Experimental entry (ADR 0030); TypeScript's carries `@experimental`.
pub(crate) const EXPERIMENTAL: &str =
    "Experimental: outside semver until it is promoted (ADR 0030).";

/// The digests of each outside generator's input and output, written with them.
const DIGESTS: &str = "crates/goodfetch-protocol/generated/digests.json";

/// The schema of every Journey file, written on its own from the bundle's
/// `files` (ADR 0063).
const JOURNEY_SCHEMA: &str = "journeys/journey.schema.json";

/// Each schema written on its own, and where the bundle holds it.
const STANDALONE_SCHEMAS: [(&str, &[&str]); 3] = [
    (JOURNEY_SCHEMA, &["files", JOURNEY_FILES]),
    (PLUGIN_PROTOCOL_SCHEMA, &["plugin"]),
    (PLUGIN_MANIFEST_SCHEMA, &["plugin", "manifest"]),
];

/// The cargo-deny configuration that holds the `wrappers` list and the
/// licenses.
const DENY: &str = "deny.toml";

#[derive(Clone, Copy)]
enum Language {
    TypeScript,
    Python,
}

impl Language {
    /// The outside generator that writes its layer's types.
    fn generator(self) -> Generator {
        match self {
            Self::TypeScript => Generator::Json2ts,
            Self::Python => Generator::DatamodelCodegen,
        }
    }
}

/// One SDK package's generated layer (ADR 0095): each language's Collie
/// client package holds Collie's entries, Foxhound's package its own.
struct Package {
    language: Language,
    product: Product,
    folder: &'static str,
}

const PACKAGES: [Package; 4] = [
    Package {
        language: Language::TypeScript,
        product: Product::Collie,
        folder: "sdks/typescript/collie-client/src/generated",
    },
    Package {
        language: Language::TypeScript,
        product: Product::Foxhound,
        folder: "sdks/typescript/foxhound/src/generated",
    },
    Package {
        language: Language::Python,
        product: Product::Collie,
        folder: "sdks/python/collie-client/src/goodfetch_collie_client/generated",
    },
    Package {
        language: Language::Python,
        product: Product::Foxhound,
        folder: "sdks/python/foxhound/src/goodfetch_foxhound/generated",
    },
];

/// The same RPC error projection ships in both Integration packages and their
/// standalone n8n nodes, which cannot depend on the SDK (ADR 0027).
const INTEGRATION_FOLDERS: [&str; 4] = [
    "integrations/collie/core/src/generated",
    "integrations/collie/n8n/nodes/GoodfetchCollie/generated",
    "integrations/foxhound/core/src/generated",
    "integrations/foxhound/n8n/nodes/GoodfetchFoxhound/generated",
];

/// The helper that bounds a finite Dataset read in Foxhound's Python adapters.
const DATASET_PAGE: &str = "adapters/foxhound/shared/_dataset_page.py";

/// Both adapters that read finite Datasets ship the helper: they are published
/// apart and neither depends on the other.
const DATASET_PAGE_FOLDERS: [&str; 2] = [
    "adapters/foxhound/langchain/src/goodfetch_foxhound_langchain/generated",
    "adapters/foxhound/llamaindex/src/goodfetch_foxhound_llamaindex/generated",
];

/// Shared `LangChain` `BaseTool` machinery for both Products' Python adapters.
const LANGCHAIN_TOOLS: &str = "adapters/shared/_langchain_tools.py";

/// Both `LangChain` Python adapters ship the shared helper independently.
const LANGCHAIN_TOOLS_FOLDERS: [&str; 2] = [
    "adapters/collie/langchain/src/goodfetch_collie_langchain/generated",
    "adapters/foxhound/langchain/src/goodfetch_foxhound_langchain/generated",
];

/// The outside generators, as paths to their executables.
pub(crate) struct Generators {
    pub(crate) json2ts: PathBuf,
    pub(crate) datamodel_codegen: PathBuf,
}

#[derive(Clone, Copy)]
enum Generator {
    Json2ts,
    DatamodelCodegen,
}

impl Generator {
    /// The text of `input`, the JSON Schema this generator reads. Every
    /// `json-schema-to-typescript` input has each `$ref` beside other
    /// keywords moved into an `allOf` first.
    fn input_text(self, mut input: Value) -> Result<Vec<u8>> {
        if let Self::Json2ts = self
            && let Some(definitions) = input.get_mut("$defs")
        {
            refs_beside_siblings_into_all_of(definitions);
        }
        json_text(&input)
    }

    /// The tools whose versions shape this generator's output, each with the
    /// lockfile that pins it: `datamodel-code-generator` formats its output
    /// with ruff.
    fn tools(self) -> &'static [(&'static str, Lockfile)] {
        match self {
            Self::Json2ts => &[("json-schema-to-typescript", Lockfile::Pnpm)],
            Self::DatamodelCodegen => &[
                ("datamodel-code-generator", Lockfile::Uv),
                ("ruff", Lockfile::Uv),
            ],
        }
    }
}

#[derive(Clone, Copy)]
enum Lockfile {
    /// `pnpm-lock.yaml`: the root importer's dependencies.
    Pnpm,
    /// `uv.lock`: its packages.
    Uv,
}

/// The locked version of each tool of `generator`, read from the lockfiles at
/// `root`, so `--check` notices a bump without running the generator.
fn tool_versions(root: &Path, generator: Generator) -> Result<digest::Tools> {
    let mut versions = digest::Tools::new();
    for (tool, lockfile) in generator.tools() {
        let version = match lockfile {
            Lockfile::Pnpm => {
                let path = root.join("pnpm-lock.yaml");
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                // pnpm writes its configuration's lock as a first document.
                let documents: Vec<Value> = serde_saphyr::from_str_multiple(&text)
                    .with_context(|| format!("parsing {}", path.display()))?;
                documents.iter().find_map(|lock| {
                    let importer = &lock["importers"]["."];
                    ["dependencies", "devDependencies"]
                        .iter()
                        .find_map(|section| importer[*section][*tool]["version"].as_str())
                        .map(str::to_owned)
                })
            }
            Lockfile::Uv => {
                let path = root.join("uv.lock");
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                let lock: Value =
                    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
                lock["package"].as_array().and_then(|packages| {
                    packages
                        .iter()
                        .find(|package| package["name"].as_str() == Some(tool))
                        .and_then(|package| package["version"].as_str())
                        .map(str::to_owned)
                })
            }
        };
        let version = version.with_context(|| format!("no lockfile pins {tool}"))?;
        versions.insert((*tool).to_owned(), version);
    }
    Ok(versions)
}

/// A file an outside generator writes from a JSON Schema input.
struct External {
    output: String,
    generator: Generator,
    /// The input's file name, which `datamodel-code-generator` writes into
    /// its header, so it never varies.
    input_name: &'static str,
    input: Vec<u8>,
    /// Lines put before the generator's output: the imports of types
    /// another package defines.
    prefix: String,
    /// What the generator writes first, its banner or file header.
    header: String,
}

impl External {
    /// Everything the generator's output follows from, besides its version:
    /// its input, its options and the header it writes, so a changed option
    /// that was not regenerated is stale too.
    fn recipe(&self) -> Vec<u8> {
        let options: &[&str] = match self.generator {
            Generator::Json2ts => &JSON2TS_OPTIONS,
            Generator::DatamodelCodegen => &python::DATAMODEL_CODEGEN_OPTIONS,
        };
        let rewrites: &[&str] = match self.generator {
            Generator::Json2ts => &[typescript::EXPERIMENTAL_HELPERS_REWRITE],
            Generator::DatamodelCodegen => &[python::model_defaults::REWRITE],
        };
        let mut recipe = self.input.clone();
        for part in options
            .iter()
            .chain(rewrites)
            .copied()
            .chain([self.header.as_str(), &self.prefix])
        {
            recipe.push(b'\0');
            recipe.extend_from_slice(part.as_bytes());
        }
        recipe
    }
}

/// How `xtask codegen` runs `json-schema-to-typescript`, before its banner.
/// A bounded array stays an array (`--maxItems -1`) rather than a union of
/// every tuple length: the engine checks the bound, and a program's
/// `string[]` is then a value of the type.
const JSON2TS_OPTIONS: [&str; 5] = [
    "--unreachableDefinitions",
    "--additionalProperties",
    "false",
    "--maxItems",
    "-1",
];

/// Moves every `$ref` that has sibling keywords into an `allOf` beside them,
/// as JSON Schema 2020-12 reads them. `json-schema-to-typescript` reads a
/// `$ref` as draft-07 does: it drops the siblings, and once its referent is
/// also referred to bare, it gives the property the referent's description
/// in place of its own (issue 2895).
fn refs_beside_siblings_into_all_of(schema: &mut Value) {
    match schema {
        Value::Object(object) => {
            if object.len() > 1
                && let Some(reference) = object.remove("$ref")
            {
                object.insert(
                    "allOf".to_owned(),
                    Value::Array(vec![serde_json::json!({ "$ref": reference })]),
                );
            }
            object
                .values_mut()
                .for_each(refs_beside_siblings_into_all_of);
        }
        Value::Array(items) => items.iter_mut().for_each(refs_beside_siblings_into_all_of),
        _ => {}
    }
}

/// What one language's generator gives for one package's layer.
struct Generated {
    /// The files `xtask codegen` writes itself, by name in the layer's folder.
    files: Vec<(&'static str, String)>,
    /// The types file, which the language's outside generator writes.
    types: TypesFile,
}

struct TypesFile {
    /// Its name in the layer's folder.
    output: &'static str,
    /// The JSON Schema the generator reads.
    input: Value,
    /// Lines put before the generator's output.
    prefix: String,
    /// What the generator writes first: `json-schema-to-typescript`'s banner,
    /// `datamodel-code-generator`'s file header.
    header: String,
}

/// Everything `xtask codegen` writes, by path relative to the root.
struct Plan {
    files: BTreeMap<String, Vec<u8>>,
    externals: Vec<External>,
}

/// The folders `xtask codegen` owns: it writes every file in them and
/// removes any other (`xtask codegen --folders` prints them).
pub(crate) fn owned_folders() -> impl Iterator<Item = &'static str> {
    Plan::owned_folders()
}

impl Plan {
    fn owned_folders() -> impl Iterator<Item = &'static str> {
        [
            PROTOCOL_GENERATED,
            special_purpose::OUTPUT_FOLDER,
            executables::COLLIE_FOLDER,
            deploy::FOXHOUND_FOLDER,
            plugin_suites::FOXHOUND_FOLDER,
            skills::FOXHOUND_FOLDER,
            cdp::FOLDER,
            rust::FOLDER,
            rust::FOXHOUND_FOLDER,
            test_support::FOLDER,
            facts::TEST_SUPPORT_FOLDER,
            facts::XTASK_FOLDER,
            helpers::TYPESCRIPT_FOLDER,
            helpers::PYTHON_FOLDER,
        ]
        .into_iter()
        .chain(INTEGRATION_FOLDERS)
        .chain(DATASET_PAGE_FOLDERS)
        .chain(LANGCHAIN_TOOLS_FOLDERS)
        .chain(PACKAGES.iter().map(|package| package.folder))
    }

    /// Every file `xtask codegen` writes inside the folders it owns.
    fn written(&self) -> BTreeSet<&str> {
        self.files
            .keys()
            .map(String::as_str)
            .chain(
                self.externals
                    .iter()
                    .map(|external| external.output.as_str()),
            )
            .chain(std::iter::once(DIGESTS))
            .collect()
    }
}

/// Everything `xtask codegen` writes at `root`, with the executables' files
/// `resolve_executables` supplies once the catalog, projections and Rust
/// client files are ready.
fn plan(
    cargo: &OsStr,
    root: &Path,
    resolve_executables: impl FnOnce(&BTreeMap<String, Vec<u8>>) -> Result<executables::Files>,
) -> Result<Plan> {
    let version = product_version::read(root)?;
    let emitted = emitter::emit(cargo, root)?;
    let bundle: Value =
        serde_json::from_slice(&emitted.bundle).context("reading the emitted bundle")?;
    let mut catalog: Value =
        serde_json::from_slice(&emitted.catalog).context("reading the emitted catalog")?;
    settle_daemon_address(&mut catalog, &version)?;

    let mut files = compat::refusals::files(&emitted.bundle)?;
    files.insert(tree::BUNDLE.to_owned(), emitted.bundle);
    files.insert(tree::CATALOG.to_owned(), json_text(&catalog)?);

    let collie = projection::project(&catalog, &bundle, Product::Collie)?;
    let foxhound = projection::project(&catalog, &bundle, Product::Foxhound)?;
    refused::check(&[&collie, &foxhound])?;
    files.insert(
        format!("{PROTOCOL_GENERATED}/collie.json"),
        json_text(&collie)?,
    );
    files.insert(
        format!("{PROTOCOL_GENERATED}/foxhound.json"),
        json_text(&foxhound)?,
    );
    let published = projection::published_catalog(&catalog, &bundle)?;
    files.insert(tree::PUBLISHED_CATALOG.to_owned(), json_text(&published)?);
    for (path, text) in error_codes::files(&catalog)? {
        files.insert(path, cdp::rustfmt(&text).context("formatting Error codes")?);
    }
    files.extend(wire_vectors::generate(root)?);
    files.extend(special_purpose::generate(root)?);
    files.extend(counted_work::generate(root)?);
    let collie_layer = Layer::new(&bundle, &collie, &foxhound, Product::Collie, &version)?;
    let foxhound_layer = Layer::new(&bundle, &collie, &foxhound, Product::Foxhound, &version)?;
    files.extend(rust::generate(root, &collie_layer)?);
    files.extend(rust::generate_foxhound(
        root,
        &collie_layer,
        &foxhound_layer,
    )?);

    let executables = resolve_executables(&files)?;
    let command_lines = executables.command_lines()?;
    let foxhound_names = names::table(&catalog, command_lines.as_ref());
    files.insert(
        format!("{PROTOCOL_GENERATED}/foxhound_names.rs"),
        cdp::rustfmt(&names::render(&foxhound_names)).context("formatting Foxhound's names")?,
    );
    files.extend(executables.into_files());
    files.extend(deploy::files(root)?);
    files.extend(plugin_suites::files(root)?);
    files.extend(skills::files(root, &catalog, command_lines.as_ref())?);
    let sources = features::Sources {
        root,
        catalog: &catalog,
        bundle: &bundle,
        foxhound_names: &foxhound_names,
        command_lines: command_lines.as_ref(),
    };
    files.insert(
        features::INVENTORY.to_owned(),
        features::inventory_text(&sources)?,
    );
    for (path, schema) in features::schemas() {
        files.insert(path.to_owned(), json_text(&schema)?);
    }
    for (path, at) in STANDALONE_SCHEMAS {
        files.insert(path.to_owned(), json_text(&standalone(&bundle, at)?)?);
    }

    files.extend(deny_files(root)?);

    for (path, schema) in test_support::schemas(cargo, root)? {
        files.insert(path, json_text(&schema)?);
    }

    files.insert(
        test_support::CANARY_RULE.to_owned(),
        test_support::canary_rule(cargo, root)?,
    );
    files.extend(facts::files(cargo, root)?);
    files.extend(cdp::generate(root)?);
    files.extend(lent_commands::generate(root)?);
    add_dataset_pages(root, &mut files)?;

    let mut externals = sdk_packages(&collie_layer, &foxhound_layer, &catalog, &mut files)?;
    helpers::add(&bundle, &mut files, &mut externals)?;
    // The Release suite's skew jobs (ADR 0066) and Quality register tables (ADR 0140).
    files.extend(compat_and_register_files(root, &version)?);
    Ok(Plan { files, externals })
}

fn compat_and_register_files(root: &Path, version: &str) -> Result<[(String, Vec<u8>); 2]> {
    Ok([
        (
            compat::jobs::JOBS.to_owned(),
            compat::jobs::jobs(root, version)?.text()?,
        ),
        quality_register::generate(root)?,
    ])
}

/// A workspace without the adapters can omit the helpers. Otherwise skipping
/// them would remove the copies that the adapters import.
fn add_dataset_pages(root: &Path, files: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
    let adapter_exists = |folder: &str| root.join(folder).parent().is_some_and(Path::exists);
    let dataset_source = match std::fs::read_to_string(root.join(DATASET_PAGE)) {
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && !DATASET_PAGE_FOLDERS.into_iter().any(adapter_exists) =>
        {
            None
        }
        result => Some(result.with_context(|| format!("{DATASET_PAGE} is missing or unreadable"))?),
    };
    if let Some(source) = dataset_source {
        let text = format!(
            "# Generated by `xtask codegen` from `{DATASET_PAGE}`; never edit by hand.\n{source}"
        )
        .into_bytes();
        for folder in DATASET_PAGE_FOLDERS {
            files.insert(format!("{folder}/_dataset_page.py"), text.clone());
        }
    }

    let langchain_adapter_exists = |folder: &str| {
        let dir = root.join(folder);
        dir.join("_langchain_tools.py").exists()
            || dir
                .parent()
                .is_some_and(|parent| parent.join("tools.py").exists())
    };
    let tools_source = match std::fs::read_to_string(root.join(LANGCHAIN_TOOLS)) {
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && !LANGCHAIN_TOOLS_FOLDERS
                    .into_iter()
                    .any(langchain_adapter_exists) =>
        {
            return Ok(());
        }
        result => result.with_context(|| format!("{LANGCHAIN_TOOLS} is missing or unreadable"))?,
    };
    let tools_text = format!(
        "# Generated by `xtask codegen` from `{LANGCHAIN_TOOLS}`; never edit by hand.\n{tools_source}"
    )
    .into_bytes();
    for folder in LANGCHAIN_TOOLS_FOLDERS {
        files.insert(format!("{folder}/_langchain_tools.py"), tools_text.clone());
    }
    Ok(())
}

/// The SDKs and standalone Integrations consume the same two Product layers
/// as the Rust clients. Return the type files that need outside generators.
fn sdk_packages(
    collie: &Layer,
    foxhound: &Layer,
    catalog: &Value,
    files: &mut BTreeMap<String, Vec<u8>>,
) -> Result<Vec<External>> {
    let groups = typescript::integration_error_groups(collie).into_bytes();
    for folder in INTEGRATION_FOLDERS {
        files.insert(format!("{folder}/error-groups.ts"), groups.clone());
    }
    let mut externals = Vec::new();
    let mut python_fields = Vec::new();
    for package in &PACKAGES {
        let layer = match package.product {
            Product::Collie => collie,
            Product::Foxhound => foxhound,
        };
        let generated = match package.language {
            Language::TypeScript => typescript::generate(layer)?,
            Language::Python => {
                python_fields.push(python::deprecated_fields(layer));
                python::generate(layer)?
            }
        };
        for (name, text) in generated.files {
            files.insert(format!("{}/{name}", package.folder), text.into_bytes());
        }
        let generator = package.language.generator();
        externals.push(External {
            output: format!("{}/{}", package.folder, generated.types.output),
            generator,
            input_name: layer::input_name(package.product),
            input: generator.input_text(generated.types.input)?,
            prefix: generated.types.prefix,
            header: generated.types.header,
        });
    }
    // The release notes' deprecated settings keys, each with the Python
    // plain-data fields that declare it (ADR 0099).
    files.insert(
        deprecated_settings::path(),
        deprecated_settings::generate(catalog, &python_fields)?.into_bytes(),
    );
    Ok(externals)
}

/// The bundle's value at `path`, such as the schema its `files` gives a
/// file, on its own: the bundle's draft, with the types it reaches under its
/// own `$defs`.
fn standalone(bundle: &Value, path: &[&str]) -> Result<Value> {
    let root = path
        .iter()
        .try_fold(bundle, |value, key| value.get(key))
        .and_then(Value::as_object)
        .with_context(|| format!("the bundle holds no object at `{}`", path.join(".")))?;
    let definitions = bundle
        .get("$defs")
        .and_then(Value::as_object)
        .context("the bundle has no `$defs`")?;
    let mut schema = Map::new();
    if let Some(draft) = bundle.get("$schema") {
        schema.insert("$schema".to_owned(), draft.clone());
    }
    schema.extend(root.clone());
    compat::standalone(Value::Object(schema), definitions)
}

/// The workspace's and Collie's `cargo deny` configurations, plus
/// `.cargo/audit.toml` synced from `deny.toml`'s `[advisories].ignore`.
fn deny_files(root: &Path) -> Result<[(String, Vec<u8>); 3]> {
    let deny_path = root.join(DENY);
    let deny_text = std::fs::read_to_string(&deny_path)
        .with_context(|| format!("reading {}", deny_path.display()))?;
    let crates = deny::foxhound_crates(root)?;
    let licenses = deny::crate_licenses(root)?;
    let collie_path = root.join(deny::COLLIE);
    let collie_text = std::fs::read_to_string(&collie_path)
        .with_context(|| format!("reading {}", collie_path.display()))?;
    let rendered_deny = deny::render_workspace(&deny_text, &crates, &licenses);
    let rendered_audit = deny::render_cargo_audit(&rendered_deny)?;
    Ok([
        (DENY.to_owned(), rendered_deny.into_bytes()),
        (
            deny::COLLIE.to_owned(),
            deny::render_collie(&collie_text, &crates).into_bytes(),
        ),
        (deny::AUDIT.to_owned(), rendered_audit.into_bytes()),
    ])
}

/// JSON as every generated file writes it: pretty, with a final newline.
fn json_text(value: &Value) -> Result<Vec<u8>> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    Ok(text.into_bytes())
}

/// Writes every generated file, removing any other file from the folders
/// `xtask codegen` owns.
pub(crate) fn write(cargo: &OsStr, generators: &Generators, root: &Path) -> Result<()> {
    let plan = plan(cargo, root, |preliminary| {
        // Flush the catalog projections and Rust client files before running
        // `goodfetch-foxhound`'s `command-lines` example, so it compiles
        // against new params fields and prints the new catalog in one pass.
        for (path, contents) in preliminary {
            write_file(&root.join(path), contents)?;
        }
        executables::Files::printed(cargo, root)
    })?;
    let written = plan.written();
    for folder in Plan::owned_folders() {
        for file in files_under(root, folder)? {
            if !written.contains(file.as_str()) {
                std::fs::remove_file(root.join(&file))
                    .with_context(|| format!("removing {file}"))?;
            }
        }
    }
    for (path, contents) in &plan.files {
        write_file(&root.join(path), contents)?;
    }
    let scratch = tempfile::tempdir().context("creating a scratch folder")?;
    let mut digests = digest::Digests::default();
    for external in &plan.externals {
        let tools = tool_versions(root, external.generator)?;
        let output = run_generator(external, generators, root, scratch.path())?;
        write_file(&root.join(&external.output), &output)?;
        digests.record(&external.output, &external.recipe(), &tools, &output);
    }
    if let Some(recipe) = launch_args::recipe(root)? {
        let output = launch_args::generate(cargo, root)?;
        write_file(&root.join(launch_args::LAUNCH_ARGS), &output)?;
        digests.record(
            launch_args::LAUNCH_ARGS,
            &recipe,
            &digest::Tools::new(),
            &output,
        );
    }
    write_file(&root.join(DIGESTS), &json_text(&digests.to_json()?)?)?;
    Ok(())
}

/// What `--check` finds: files that differ from what the types generate.
pub(crate) fn check(cargo: &OsStr, root: &Path) -> Result<Vec<Finding>> {
    let plan = plan(cargo, root, |_| Ok(executables::Files::committed(root)))?;
    let mut findings = Vec::new();
    for (path, expected) in &plan.files {
        if std::fs::read(root.join(path)).ok().as_ref() != Some(expected) {
            findings.push(Finding::new(
                "drift",
                path.as_str(),
                "differs from what `xtask codegen` writes; run it and commit the result",
            ));
        }
    }
    let digests = digest::Digests::read(&root.join(DIGESTS))?;
    for external in &plan.externals {
        let actual = std::fs::read(root.join(&external.output)).ok();
        let tools = tool_versions(root, external.generator)?;
        match digests.verify(&external.output, &external.recipe(), &tools, actual.as_deref()) {
            digest::Verdict::Current => {}
            digest::Verdict::Stale => findings.push(Finding::new(
                "stale",
                external.output.as_str(),
                "was generated from other types or by another version of its generator; run `xtask codegen` and commit the result",
            )),
            digest::Verdict::Edited => findings.push(Finding::new(
                "edited",
                external.output.as_str(),
                "differs from what its generator wrote; generated code is never edited by hand",
            )),
        }
    }
    if let Some(recipe) = launch_args::recipe(root)? {
        let actual = std::fs::read(root.join(launch_args::LAUNCH_ARGS)).ok();
        match digests.verify(
            launch_args::LAUNCH_ARGS,
            &recipe,
            &digest::Tools::new(),
            actual.as_deref(),
        ) {
            digest::Verdict::Current => {}
            digest::Verdict::Stale => findings.push(Finding::new(
                "stale",
                launch_args::LAUNCH_ARGS,
                "was generated from other launch-argument sources; run `xtask codegen` and commit the result",
            )),
            digest::Verdict::Edited => findings.push(Finding::new(
                "edited",
                launch_args::LAUNCH_ARGS,
                "differs from what `xtask codegen` wrote; generated files are never edited by hand",
            )),
        }
    }
    let written = plan.written();
    for folder in Plan::owned_folders() {
        for file in files_under(root, folder)? {
            if !written.contains(file.as_str()) {
                findings.push(Finding::new(
                    "unexpected",
                    file,
                    "is no file `xtask codegen` writes; generated folders hold only its output",
                ));
            }
        }
    }
    Ok(findings)
}

/// Caches tools leave beside the files they read, which are never output.
const IGNORED: [&str; 2] = ["__pycache__", ".DS_Store"];

/// Every file under `folder`, as paths relative to the root with `/`.
fn files_under(root: &Path, folder: &str) -> Result<Vec<String>> {
    let mut files = Vec::new();
    let mut pending = vec![root.join(folder)];
    while let Some(current) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("reading {}", current.display()))?;
            if IGNORED.contains(&entry.file_name().to_string_lossy().as_ref()) {
                continue;
            }
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                pending.push(path);
            } else {
                let relative = path.strip_prefix(root).unwrap_or(&path);
                files.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    files.sort();
    Ok(files)
}

fn write_file(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(path, contents).with_context(|| format!("writing {}", path.display()))
}

fn run_generator(
    external: &External,
    generators: &Generators,
    root: &Path,
    scratch: &Path,
) -> Result<Vec<u8>> {
    let input = scratch.join(external.input_name);
    let output = scratch.join("output");
    std::fs::write(&input, &external.input)
        .with_context(|| format!("writing {}", input.display()))?;
    let mut command = match external.generator {
        Generator::Json2ts => {
            let mut command = Command::new(std::path::absolute(root.join(&generators.json2ts))?);
            command
                .arg("--input")
                .arg(&input)
                .arg("--output")
                .arg(&output)
                .args(JSON2TS_OPTIONS)
                .arg("--bannerComment")
                .arg(&external.header);
            command
        }
        Generator::DatamodelCodegen => {
            let mut command = Command::new(std::path::absolute(
                root.join(&generators.datamodel_codegen),
            )?);
            command
                .arg("--input")
                .arg(&input)
                .arg("--output")
                .arg(&output)
                .args(python::DATAMODEL_CODEGEN_OPTIONS)
                .arg("--custom-file-header")
                .arg(&external.header);
            command
        }
    };
    // The input's name, never its folder, reaches the generated header.
    command.current_dir(scratch);
    let result = command.output().with_context(|| {
        format!(
            "running the generator of {}; install the tools with `pnpm install` and `uv sync`",
            external.output
        )
    })?;
    if !result.status.success() {
        bail!(
            "the generator of {} failed: {}",
            external.output,
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let generated = std::fs::read(&output)
        .with_context(|| format!("reading what the generator of {} wrote", external.output))?;
    let generated = match external.generator {
        Generator::Json2ts => {
            let text = String::from_utf8(generated)
                .with_context(|| format!("reading {}'s generated text", external.output))?;
            typescript::mark_experimental_helpers(&text)
                .map_or_else(|| text.into_bytes(), String::into_bytes)
        }
        Generator::DatamodelCodegen => {
            let text = String::from_utf8(generated)
                .with_context(|| format!("reading {}'s generated text", external.output))?;
            match python::model_defaults::rewrite(&text) {
                Some(rewritten) => {
                    ruff_format(&generators.datamodel_codegen, root, scratch, &rewritten)
                        .with_context(|| format!("formatting {} again", external.output))?
                }
                None => text.into_bytes(),
            }
        }
    };
    let mut contents = external.prefix.clone().into_bytes();
    contents.extend_from_slice(&generated);
    Ok(contents)
}

/// `text`, Python, formatted by the ruff beside `datamodel_codegen`, run in
/// `scratch` as `datamodel-code-generator` runs it, so its settings are the
/// same.
fn ruff_format(
    datamodel_codegen: &Path,
    root: &Path,
    scratch: &Path,
    text: &str,
) -> Result<Vec<u8>> {
    use std::io::Write as _;
    let ruff = datamodel_codegen.with_file_name(if cfg!(windows) { "ruff.exe" } else { "ruff" });
    let ruff = std::path::absolute(root.join(ruff))?;
    let mut child = Command::new(&ruff)
        .args(["format", "--stdin-filename", "models.py", "-"])
        .current_dir(scratch)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| {
            format!(
                "running {}; install the tools with `uv sync`",
                ruff.display()
            )
        })?;
    child
        .stdin
        .take()
        .context("ruff's standard input")?
        .write_all(text.as_bytes())?;
    let result = child.wait_with_output()?;
    if !result.status.success() {
        bail!(
            "ruff format failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    Ok(result.stdout)
}

/// `xtask codegen`'s arguments.
#[derive(clap::Args)]
pub(crate) struct Arguments {
    /// Fails on any committed file that differs from what the types
    /// generate, without running the TypeScript and Python generators.
    #[arg(long)]
    check: bool,
    /// Prints the folders `xtask codegen` owns, one a line, and writes
    /// nothing: it writes every file in them and removes any other, so a
    /// merge's conflict there is settled by running it again (`just merge`,
    /// ADR 0135's note of 2026-11-26).
    #[arg(long, conflicts_with_all = ["check", "matching_inputs"])]
    pub(crate) folders: bool,
    /// Reads repository-relative paths from standard input, one a line, and
    /// prints those that are inputs of `xtask codegen`, writing nothing: a
    /// clean merge with the base's tip whose two sides touch none of them
    /// skips `just codegen` (`just merge`, ADR 0135's note of 2026-11-29).
    #[arg(long, conflicts_with_all = ["check", "folders"])]
    pub(crate) matching_inputs: bool,
    /// `json-schema-to-typescript`'s executable.
    #[arg(long, default_value = if cfg!(windows) { r"node_modules\.bin\json2ts.cmd" } else { "node_modules/.bin/json2ts" })]
    json2ts: PathBuf,
    /// `datamodel-code-generator`'s executable.
    #[arg(long, default_value = if cfg!(windows) { r".venv\Scripts\datamodel-codegen.exe" } else { ".venv/bin/datamodel-codegen" })]
    datamodel_codegen: PathBuf,
}

pub(crate) fn run(arguments: Arguments, environment: &Environment) -> Result<ExitCode> {
    let (cargo, root) = (environment.cargo.as_os_str(), environment.root.as_path());
    if arguments.check {
        return Ok(crate::check::report(&check(cargo, root)?));
    }
    let generators = Generators {
        json2ts: arguments.json2ts,
        datamodel_codegen: arguments.datamodel_codegen,
    };
    let before = executables::Files::committed(root);
    write(cargo, &generators, root)?;
    // The executables print the command lines they were built with, so once
    // the namespaces changed, they print them again built with the new ones.
    if executables::Files::committed(root).namespaces() != before.namespaces() {
        write(cargo, &generators, root)?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Gives `catalog`'s `daemon.address` the default of the Product version
/// `version`, where its release listens, in place of the one
/// `goodfetch-protocol` emitted from its own `0.0.x` (ADR 0030); none in a
/// catalog without that setting.
fn settle_daemon_address(catalog: &mut Value, version: &str) -> Result<()> {
    let version = ProductVersion::parse(version)
        .with_context(|| format!("the Product version {version} is no semver"))?;
    let setting = catalog["settings"].as_array_mut().and_then(|settings| {
        settings
            .iter_mut()
            .find(|setting| setting["name"] == daemon::ADDRESS.name)
    });
    if let Some(setting) = setting {
        setting["default"] = Value::String(daemon::default_address(&version).to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use goodfetch_protocol::catalog::Product;
    use serde_json::{Value, json};

    use super::{Layer, emit, handles, projection, python, settle_daemon_address, typescript};

    /// Exercise both kinds of deprecated call without changing the linked catalog.
    fn deprecated_navigation() -> Layer {
        let emitted = emit::emit();
        let mut collie =
            projection::project(&emitted.catalog, &emitted.bundle, Product::Collie).unwrap();
        let deprecated = json!({
            "since": "0.1", "earliest_removal": "1.0", "replacement": null, "note": ""
        });
        let defs = &mut collie["$defs"];
        defs["GotoParams"]["properties"]["timeout"]["deprecation"] = deprecated.clone();
        let choices = defs["WaitUntil"]["oneOf"].as_array_mut().unwrap();
        let commit = choices
            .iter_mut()
            .find(|item| item["const"] == "commit")
            .unwrap();
        commit["deprecation"] = deprecated;
        Layer::new(&emitted.bundle, &collie, &Value::Null, Product::Collie, "").unwrap()
    }

    fn navigation(layer: &Layer) -> (handles::Member<'_>, handles::HandleId) {
        let page = handles::handles(layer)
            .unwrap()
            .into_iter()
            .find(|handle| handle.namespace == "page")
            .unwrap();
        let goto = page
            .members
            .into_iter()
            .find(|op| op.name == "goto")
            .unwrap();
        (goto, page.id)
    }

    #[test]
    fn typescript_reference_shows_each_public_overload_in_resolution_order() {
        let layer = deprecated_navigation();
        let (goto, id) = navigation(&layer);
        let method = typescript::member(&goto, &id).unwrap();
        let (public, _) = method.source.split_once("  async goto(").unwrap();
        let declarations = |text: &str| {
            text.lines()
                .map(str::trim)
                .filter(|line| line.starts_with("goto("))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let shown = declarations(&method.declaration);
        assert_eq!(shown, declarations(public));
        assert_eq!(shown.len(), 4);
        assert!(!shown[0].contains("timeout"));
        assert!(shown[1].contains("readonly timeout: Exclude<"));
        assert!(shown[2].contains("readonly waitUntil: \"commit\""));
        assert!(shown[3].contains("readonly timeout?:"));
        assert_eq!(method.declaration.matches("@deprecated").count(), 2);
        assert!(!method.declaration.contains("async goto("));
    }

    #[test]
    fn python_reference_shows_deprecated_overloads_and_the_general_form() {
        let layer = deprecated_navigation();
        let (goto, id) = navigation(&layer);
        let shown = python::member_declaration(&layer, &goto, &id).unwrap();
        let forms: Vec<_> = shown
            .lines()
            .filter(|line| line.contains("def goto("))
            .collect();
        assert_eq!(forms.len(), 4, "{shown}");
        assert!(forms.iter().all(|form| form.ends_with(": ...")));
        assert!(!forms[0].contains("timeout"));
        assert!(forms[1].contains("timeout: timedelta | None,"));
        assert!(forms[2].contains("wait_until: Literal[\"commit\"]"));
        assert!(forms[3].contains("timeout: timedelta | None | NotGiven"));
        assert_eq!(shown.matches("@overload").count(), 4);
        assert_eq!(shown.matches("@deprecated(").count(), 2);
    }

    /// The catalog lists `daemon.address`'s default for the released
    /// crates' Product version, which the executable listens on, and not
    /// for `goodfetch-protocol`'s own `0.0.x` (issue 2876).
    #[rstest]
    #[case::a_release("1.4.0", "127.0.0.1:7901")]
    #[case::a_preview("0.3.0-rc.1", "127.0.0.1:7603")]
    fn the_daemon_address_default_is_the_product_versions(
        #[case] version: &str,
        #[case] expected: &str,
    ) {
        let mut catalog = json!({ "settings": [
            { "name": "daemon.port_file", "default": "daemon.port" },
            { "name": "daemon.address", "default": "127.0.0.1:7600" },
        ]});

        settle_daemon_address(&mut catalog, version).unwrap();

        assert_eq!(catalog["settings"][1]["default"], expected);
        assert_eq!(catalog["settings"][0]["default"], "daemon.port");
    }
}
