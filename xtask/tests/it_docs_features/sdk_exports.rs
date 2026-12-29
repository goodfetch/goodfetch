//! `xtask sdk-exports`: every line in an SDK's manifest names a real
//! hand-written public export (never a missing or generated one), every listed
//! catalog-operation member carries its entry's doc text and
//! experimental/deprecated markers, every catalog operation reaches a public
//! member in each SDK or an `[[unreached]]` line, and no public export leaks
//! `_meta` or generator-internal positional variant classes (ADRs 0069, 0099,
//! 0132). Language-idiomatic non-operation exports
//! (helpers, types, constructors, base-class methods) need no `entry = "none"`
//! row.
//! Covers: story:11-186

use rstest::rstest;

use crate::common::workspace::{Workspace, finding};

const MANIFEST: &str = "sdks/typescript/manifest.toml";
const COLLIE: &str = "sdks/typescript/collie/src/collie.ts";
const RUST_MANIFEST: &str = "crates/foxhound/goodfetch-foxhound/manifest.toml";
const PYTHON_MANIFEST: &str = "sdks/python/manifest.toml";
const PYTHON_ENTRY: &str = "sdks/python/collie/src/goodfetch_collie/__init__.py";
const PYTHON_COLLIE: &str = "sdks/python/collie/src/goodfetch_collie/collie.py";
const PYTHON_HANDLE: &str = "sdks/python/collie-client/src/goodfetch_collie_client/handle.py";
const RUST_FOXHOUND: &str = "crates/foxhound/goodfetch-foxhound/src/foxhound.rs";
const CATALOG: &str = "crates/goodfetch-protocol/generated/catalog.json";
/// The description of `run.start`, the entry a member of each SDK serves.
const DESCRIPTION: &str = "Starts a Run, and answers once it is started.";
/// The Experimental line of a Rust or Python member's doc.
const EXPERIMENTAL: &str = "Experimental: outside semver until it is promoted (ADR 0030).";
/// `run.start`'s deprecation in the catalog of the test.
const DEPRECATION: &str = "{ \"since\": \"0.1.0\", \"replacement\": null, \"earliest_removal\": \"1.0.0\", \"note\": \"Gone.\" }";
/// The line of `crawl.start`, which no SDK of the test reaches.
const UNREACHED: &str = "[[unreached]]\nentries = [\"crawl.start\"]\nreason = \"The test's SDK has no Foxhound package.\"\n";
/// The finding on a line naming no member its SDK exports.
const UNUSED: &str = "unused-line";
/// The finding on a line naming a member the generator writes.
const GENERATED: &str = "generated";

fn workspace() -> Workspace {
    let workspace = Workspace::from_fixture("sdk-exports");
    workspace.link_installed_runners();
    workspace
}

#[test]
fn check_passes_when_the_manifest_lists_each_hand_written_export() {
    let workspace = workspace();

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// `Subscription`'s `[Symbol.dispose]` is `Disposable`'s, which no line has
/// to list and one may.
#[test]
fn check_passes_a_line_naming_a_member_the_language_library_declares() {
    let workspace = workspace();
    workspace.append(
        MANIFEST,
        "\n[[member]]\npackage = \"@goodfetch/collie\"\nreceiver = \"Subscription\"\nmember = \"[Symbol.dispose]\"\nentry = \"none\"\nreason = \"The scoped form of `close()`.\"\nwords = [\"close\"]\nform = \"closer\"\n",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// Adding language-idiomatic non-operation helpers, constructors, types, or
/// base-class methods passes without needing an `entry = "none"` row in the
/// manifest.
#[rstest]
#[case::typescript_function(
    "sdks/typescript/collie/src/index.ts",
    "export { Collie }",
    "export function openOver(): void {}\nexport { Collie }"
)]
#[case::typescript_method_and_base_class(
    COLLIE,
    "  close(): void {",
    "  idiomaticHelper(): void {}\n\n  close(): void {"
)]
#[case::typescript_public_constructor(COLLIE, "private constructor() {}", "constructor() {}")]
#[case::rust_crate_root_function(
    "crates/foxhound/goodfetch-foxhound/src/lib.rs",
    "pub use foxhound::{Foxhound, PAID_FETCHES};",
    "pub use foxhound::{Foxhound, PAID_FETCHES};\n\n/// Seeds.\npub fn seed() {}"
)]
#[case::rust_method_on_exported_type(
    RUST_FOXHOUND,
    "    /// Closes it.",
    "    /// Helper.\n    pub fn helper(&self) {}\n\n    /// Closes it."
)]
#[case::python_helper_in_all(
    PYTHON_ENTRY,
    "__all__ = [\"Collie\",",
    "__all__ = [\"helper\", \"Collie\","
)]
#[case::python_base_class_method(
    PYTHON_HANDLE,
    "    def close(self) -> None:",
    "    def flush(self) -> None:\n        \"\"\"Flushes.\"\"\"\n\n    def close(self) -> None:"
)]
fn check_passes_when_adding_idiomatic_non_operation_exports_without_manifest_lines(
    #[case] file: &str,
    #[case] from: &str,
    #[case] to: &str,
) {
    let workspace = workspace();
    workspace.edit(file, from, to);

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[rstest]
#[case::member_no_entry_exports(UNUSED, "Collie", "begin", "[\"begin\"]", "opener")]
#[case::member_the_generator_writes(GENERATED, "(module)", "Page", "[\"page\"]", "type")]
fn check_refuses_a_line_naming_no_hand_written_export(
    #[case] kind: &str,
    #[case] receiver: &str,
    #[case] member: &str,
    #[case] words: &str,
    #[case] form: &str,
) {
    let workspace = workspace();
    workspace.append(
        MANIFEST,
        &format!(
            "\n[[member]]\npackage = \"@goodfetch/collie\"\nreceiver = \"{receiver}\"\nmember = \"{member}\"\nentry = \"none\"\nreason = \"A member of the test.\"\nwords = {words}\nform = \"{form}\"\n"
        ),
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(kind, &format!("{MANIFEST} {receiver}.{member}"))]
    );
    assert_eq!(outcome.code, 1);
}

/// A crate's public item is only what a dependent crate reaches by name:
/// not a `#[doc(hidden)]` method, not a member the generator writes, even on
/// a hand-written type, not another crate's type it re-exports, which that
/// crate's manifest lists, not a struct's public field, which is plain data
/// (ADR 0099), and nothing only a test build compiles.
#[rstest]
#[case::member_the_crate_lacks(UNUSED, "Foxhound", "abort", "[\"abort\"]", "closer")]
#[case::field_of_a_struct(UNUSED, "Foxhound", "pid", "[\"pid\"]", "read")]
#[case::hidden_member(UNUSED, "Foxhound", "hidden", "[\"hidden\"]", "read")]
#[case::member_the_generator_writes(GENERATED, "Foxhound", "start", "[\"start\"]", "opener")]
#[case::generated_type(GENERATED, "(crate)", "Handle", "[\"handle\"]", "type")]
#[case::generated_type_behind_a_path(GENERATED, "blocking", "Waited", "[\"waited\"]", "type")]
#[case::other_crates_type(UNUSED, "(crate)", "Run", "[\"run\"]", "type")]
#[case::item_of_a_test_module(UNUSED, "tests", "helper", "[\"helper\"]", "read")]
#[case::item_of_a_module_only_some_tests_build(
    UNUSED,
    "slow_tests",
    "helper",
    "[\"helper\"]",
    "read"
)]
#[case::member_of_a_test_impl(UNUSED, "Foxhound", "fake", "[\"fake\"]", "opener")]
fn check_refuses_a_rust_line_naming_no_public_hand_written_item(
    #[case] kind: &str,
    #[case] receiver: &str,
    #[case] member: &str,
    #[case] words: &str,
    #[case] form: &str,
) {
    let workspace = workspace();
    workspace.append(
        RUST_MANIFEST,
        &format!(
            "\n[[member]]\ncrate = \"goodfetch-foxhound\"\nreceiver = \"{receiver}\"\nmember = \"{member}\"\nentry = \"none\"\nreason = \"A member of the test.\"\nwords = {words}\nform = \"{form}\"\n"
        ),
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            kind,
            &format!("{RUST_MANIFEST} {receiver}.{member}")
        )],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// A dunder is the language's own protocol, as `__enter__` is, so a line
/// may name it and none has to.
#[test]
fn check_passes_a_line_naming_a_python_dunder() {
    let workspace = workspace();
    workspace.append(
        PYTHON_MANIFEST,
        "\n[[member]]\npackage = \"goodfetch_collie\"\nreceiver = \"Collie\"\nmember = \"__enter__\"\nentry = \"none\"\nreason = \"The scoped form.\"\nwords = [\"close\"]\nform = \"closer\"\n",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// A Python entry exports only its `__all__`: not a name it leaves out, not
/// a module with no `__all__`, not a private member, not a field of a shape
/// of data, and nothing the generator writes, even on a hand-written class.
#[rstest]
#[case::member_no_entry_exports(
    UNUSED,
    "goodfetch_collie",
    "Collie",
    "begin",
    "[\"begin\"]",
    "opener"
)]
#[case::name_left_out_of_all(
    UNUSED,
    "goodfetch_collie",
    "(module)",
    "helper",
    "[\"helper\"]",
    "read"
)]
#[case::name_of_a_module_with_no_all(
    UNUSED,
    "goodfetch_collie.collie",
    "(module)",
    "open_over",
    "[\"open\", \"over\"]",
    "opener"
)]
#[case::private_member(
    UNUSED,
    "goodfetch_collie",
    "Collie",
    "_flush",
    "[\"flush\"]",
    "closer"
)]
#[case::field_of_a_shape_of_data(
    UNUSED,
    "goodfetch_collie",
    "StartOptions",
    "timeout",
    "[\"timeout\"]",
    "read"
)]
#[case::generated_type(
    GENERATED,
    "goodfetch_collie",
    "(module)",
    "Page",
    "[\"page\"]",
    "type"
)]
#[case::member_the_generator_writes(
    GENERATED,
    "goodfetch_collie",
    "Collie",
    "start",
    "[\"start\"]",
    "opener"
)]
fn check_refuses_a_python_line_naming_no_public_hand_written_member(
    #[case] kind: &str,
    #[case] package: &str,
    #[case] receiver: &str,
    #[case] member: &str,
    #[case] words: &str,
    #[case] form: &str,
) {
    let workspace = workspace();
    workspace.append(
        PYTHON_MANIFEST,
        &format!(
            "\n[[member]]\npackage = \"{package}\"\nreceiver = \"{receiver}\"\nmember = \"{member}\"\nentry = \"none\"\nreason = \"A member of the test.\"\nwords = {words}\nform = \"{form}\"\n"
        ),
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            kind,
            &format!("{PYTHON_MANIFEST} {receiver}.{member}")
        )],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// An `__all__` the reader cannot read whole, or naming what its module
/// neither defines nor imports, fails the run rather than dropping a name.
#[rstest]
#[case::name_nothing_declares("[\"Collie\", \"Colie\"]", "Colie")]
#[case::name_built_at_run_time("[\"Collie\", *EXTRA]", "__all__")]
#[case::all_extended("[\"Collie\"]\n__all__ += [\"Page\"]", "__all__")]
fn check_fails_on_a_python_all_it_cannot_read(#[case] all: &str, #[case] named: &str) {
    let workspace = workspace();
    workspace.edit(
        PYTHON_ENTRY,
        "__all__ = [\"Collie\", \"Page\", \"StartOptions\", \"Subscription\"]",
        &format!("__all__ = {all}"),
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(outcome.stdout, "");
    assert!(
        outcome.stderr.contains(&format!("`{named}`")),
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 2);
}

/// A member serving an entry carries the entry's description as its doc
/// text, however its lines wrap it, as the generator writes a generated
/// member's (ADR 0099).
#[rstest]
#[case::typescript(COLLIE, "\n   * ")]
#[case::rust(RUST_FOXHOUND, "\n    /// ")]
#[case::python(PYTHON_COLLIE, "\n        ")]
fn check_passes_a_doc_text_wrapped_on_other_lines(#[case] file: &str, #[case] wrap: &str) {
    let workspace = workspace();
    workspace.edit(
        file,
        DESCRIPTION,
        &DESCRIPTION.replace("answers ", &format!("answers{wrap}")),
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[rstest]
#[case::typescript(COLLIE, MANIFEST, "Collie.start")]
#[case::rust(RUST_FOXHOUND, RUST_MANIFEST, "Foxhound.launch")]
#[case::python(PYTHON_COLLIE, PYTHON_MANIFEST, "Collie.launch")]
fn check_refuses_a_member_lacking_its_doc_text(
    #[case] file: &str,
    #[case] manifest: &str,
    #[case] member: &str,
) {
    let workspace = workspace();
    workspace.edit(file, DESCRIPTION, "Starts a Run.");

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("missing-doc", &format!("{manifest} {member}"))],
        "{}",
        outcome.stdout
    );
    assert!(outcome.stdout.contains(DESCRIPTION), "{}", outcome.stdout);
    assert_eq!(outcome.code, 1);
}

/// An Experimental entry's member carries TypeScript's tag `@experimental`,
/// or the Experimental line of a Rust or Python doc (ADR 0099).
#[rstest]
#[case::typescript(COLLIE, "   *\n   * @experimental\n".to_owned(), MANIFEST, "Collie.start")]
#[case::rust(
    RUST_FOXHOUND,
    format!("    ///\n    /// {EXPERIMENTAL}\n"),
    RUST_MANIFEST,
    "Foxhound.launch"
)]
#[case::python(
    PYTHON_COLLIE,
    format!("\n        {EXPERIMENTAL}\n"),
    PYTHON_MANIFEST,
    "Collie.launch"
)]
fn check_refuses_a_member_lacking_its_experimental_marker(
    #[case] file: &str,
    #[case] marker: String,
    #[case] manifest: &str,
    #[case] member: &str,
) {
    let workspace = workspace();
    workspace.edit(file, &marker, "");

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("missing-marker", &format!("{manifest} {member}"))],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// Deprecates `run.start` in the catalog of the test.
fn deprecate_run_start(workspace: &Workspace) {
    let from = format!(
        "{DESCRIPTION}\",\n      \"stability\": \"experimental\",\n      \"deprecated\": null"
    );
    let to = format!(
        "{DESCRIPTION}\",\n      \"stability\": \"experimental\",\n      \"deprecated\": {DEPRECATION}"
    );
    workspace.edit(CATALOG, &from, &to);
}

/// A deprecated entry's member carries the language's own marker:
/// TypeScript's tag `@deprecated`, Rust's `#[deprecated]`, PEP 702's
/// `@deprecated`.
#[test]
fn check_refuses_members_lacking_their_deprecated_marker() {
    let workspace = workspace();
    deprecate_run_start(&workspace);

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding("missing-marker", &format!("{MANIFEST} Collie.start")),
            finding(
                "missing-marker",
                &format!("{RUST_MANIFEST} Foxhound.launch")
            ),
            finding(
                "missing-marker",
                &format!("{PYTHON_MANIFEST} Collie.launch")
            ),
        ],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn check_passes_members_carrying_their_deprecated_marker() {
    let workspace = workspace();
    deprecate_run_start(&workspace);
    workspace.edit(
        COLLIE,
        "   * @experimental\n",
        "   * @experimental\n   * @deprecated Gone.\n",
    );
    workspace.edit(
        RUST_FOXHOUND,
        "    pub async fn launch",
        "    #[deprecated(note = \"Gone.\")]\n    pub async fn launch",
    );
    workspace.edit(
        PYTHON_COLLIE,
        "    def launch",
        "    @deprecated(\"Gone.\")\n    def launch",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// An entry reaches an SDK through a member the generator writes on a
/// handle, as `run.abort` does, or a line serving it; one that reaches
/// neither needs an `[[unreached]]` line with its reason in one of the
/// SDK's manifests.
#[rstest]
#[case::python(PYTHON_MANIFEST, PYTHON_MANIFEST)]
#[case::rust(RUST_MANIFEST, "crates/goodfetch-collie-client/manifest.toml")]
fn check_refuses_an_entry_reaching_no_member_of_an_sdk(
    #[case] manifest: &str,
    #[case] subject: &str,
) {
    let workspace = workspace();
    let text = workspace.read_text(manifest);
    let line = text
        .find("[[unreached]]")
        .expect("the manifest lists crawl.start as unreached");
    workspace.write(manifest, &text.as_bytes()[..line]);

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("unreached", &format!("{subject} crawl.start"))],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// `_meta` is the runtime's alone (ADR 0132): no public type or method of
/// any SDK names it, listed or not. A hand-written name fails when `meta`
/// is one of its words, whatever its case or prefix; a generated one when
/// it is the type the protocol gives `_meta`.
#[rstest]
#[case::typescript_method(
    MANIFEST,
    COLLIE,
    "  close(): void {",
    "  withMeta(): void {}\n\n  close(): void {",
    "Collie",
    "withMeta"
)]
#[case::typescript_type(
    MANIFEST,
    "sdks/typescript/collie/src/index.ts",
    "export { Collie }",
    "export interface RequestMeta {\n  traceparent: string;\n}\nexport { Collie }",
    "(module)",
    "RequestMeta"
)]
#[case::rust_method(
    RUST_MANIFEST,
    RUST_FOXHOUND,
    "    /// Closes it.",
    "    /// Its request's meta.\n    pub fn set_meta(&self) {}\n\n    /// Closes it.",
    "Foxhound",
    "set_meta"
)]
#[case::python_method(
    PYTHON_MANIFEST,
    PYTHON_COLLIE,
    "    def close(self) -> None:",
    "    def meta(self) -> None:\n        \"\"\"Its request's meta.\"\"\"\n\n    def close(self) -> None:",
    "Collie",
    "meta"
)]
fn check_refuses_a_public_member_naming_meta(
    #[case] manifest: &str,
    #[case] file: &str,
    #[case] from: &str,
    #[case] to: &str,
    #[case] receiver: &str,
    #[case] member: &str,
) {
    let workspace = workspace();
    workspace.edit(file, from, to);

    let outcome = workspace.xtask(&["sdk-exports"]);

    let subject = format!("{manifest} {receiver}.{member}");
    assert_eq!(
        outcome.findings(),
        vec![finding("names-meta", &subject)],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// The generated type of `_meta`, `RequestMeta`, which an SDK's runtime
/// imports and no entry exports.
#[test]
fn check_refuses_an_entry_exporting_the_generated_type_of_meta() {
    let workspace = workspace();
    workspace.append(
        "sdks/typescript/collie/src/generated/page.ts",
        "export interface RequestMeta {\n  traceparent?: string;\n}\n",
    );
    workspace.append(
        "sdks/typescript/collie/src/index.ts",
        "export type { RequestMeta } from \"./generated/page.ts\";\n",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "names-meta",
            &format!("{MANIFEST} (module).RequestMeta")
        )],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// A name holding `meta` inside a word, such as `metadata`, names no
/// `_meta`, nor does a generated name other than `_meta`'s type, such as
/// that of an HTML `<meta>` tag.
#[test]
fn check_passes_a_name_holding_meta_otherwise() {
    let workspace = workspace();
    workspace.edit(
        COLLIE,
        "  close(): void {",
        "  metadata(): void {}\n\n  close(): void {",
    );
    workspace.append(
        "sdks/typescript/collie/src/generated/page.ts",
        "export interface MetaTag {\n  name: string;\n}\n",
    );
    workspace.append(
        "sdks/typescript/collie/src/index.ts",
        "export type { MetaTag } from \"./generated/page.ts\";\n",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// Removing a catalog-operation mapping from a manifest still fails with
/// `unreached`, even when the SDK's non-operation plumbing is left unlisted.
#[rstest]
#[case::typescript(
    MANIFEST,
    "[[member]]\npackage = \"@goodfetch/collie\"\nreceiver = \"Collie\"\nmember = \"start\"\nentry = \"run.start\"\nwords = [\"start\"]\nform = \"opener\"\n",
    MANIFEST
)]
#[case::rust(
    RUST_MANIFEST,
    "[[member]]\ncrate = \"goodfetch-foxhound\"\nreceiver = \"Foxhound\"\nmember = \"launch\"\nentry = \"run.start\"\nwords = [\"launch\"]\nform = \"opener\"\n",
    "crates/goodfetch-collie-client/manifest.toml"
)]
#[case::python(
    PYTHON_MANIFEST,
    "[[member]]\npackage = \"goodfetch_collie\"\nreceiver = \"Collie\"\nmember = \"launch\"\nentry = \"run.start\"\nwords = [\"launch\"]\nform = \"opener\"\n",
    PYTHON_MANIFEST
)]
fn check_refuses_removing_a_catalog_operation_member_from_the_manifest(
    #[case] manifest: &str,
    #[case] block: &str,
    #[case] subject: &str,
) {
    let workspace = workspace();
    workspace.edit(manifest, block, "");

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("unreached", &format!("{subject} run.start"))],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// An `[[unreached]]` line names only entries the SDK must reach and does
/// not: never one a member serves, one the generator writes a member for,
/// one only a person calls, or no entry at all.
#[rstest]
#[case::entry_a_line_serves("reached-unreached", "run.start")]
#[case::entry_a_generated_member_serves("reached-unreached", "run.abort")]
#[case::person_only_entry("person-only", "usage.raise")]
#[case::unknown_entry("unknown-entry", "run.begin")]
fn check_refuses_an_unreached_line_naming_no_unreached_entry(
    #[case] kind: &str,
    #[case] entry: &str,
) {
    let workspace = workspace();
    workspace.append(
        MANIFEST,
        &UNREACHED.replace("\"crawl.start\"", &format!("\"{entry}\"")),
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(kind, &format!("{MANIFEST} {entry}"))],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// Re-exporting a generator-internal numbered union variant class (`*1`/`*2`)
/// from a non-generated Python module's `__all__` fails: export the union type
/// instead (STYLE.md, ADR 0099).
#[test]
fn check_refuses_generated_positional_variant_class_in_python_all() {
    let workspace = workspace();
    workspace.append(
        "sdks/python/collie-client/src/goodfetch_collie_client/generated/models.py",
        "\n\nfrom collections.abc import Mapping\nfrom typing import TypedDict\n\n\nclass RootModel:\n    \"\"\"Minimal stand-in for pydantic RootModel.\"\"\"\n\n\nclass PauseUntil1:\n    \"\"\"First pause variant.\"\"\"\n\n\nclass PauseUntil2:\n    \"\"\"Second pause variant.\"\"\"\n\n\nPauseUntil = PauseUntil1 | PauseUntil2\n\n\nclass SecretsEntry1(TypedDict):\n    \"\"\"First secrets variant.\"\"\"\n\n\nclass SecretsEntry2(TypedDict):\n    \"\"\"Second secrets variant.\"\"\"\n\n\nclass SecretsSettings(TypedDict):\n    entries: Mapping[str, SecretsEntry1 | SecretsEntry2]\n\n\nclass Http21:\n    \"\"\"First HTTP/2 variant.\"\"\"\n\n\nclass Http22:\n    \"\"\"Second HTTP/2 variant.\"\"\"\n\n\nHttp2 = Http21 | Http22\n\n\nclass Aborted1:\n    \"\"\"Single wrapped variant.\"\"\"\n\n\nclass Aborted(RootModel[Aborted1]):\n    \"\"\"RootModel wrapper around Aborted1.\"\"\"\n",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "from goodfetch_collie_client.generated.models import Page",
        "from goodfetch_collie_client.generated.models import Aborted1, Http21, Page, PauseUntil1, SecretsEntry1",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "__all__ = [\"Collie\", \"Page\", \"StartOptions\", \"Subscription\"]",
        "__all__ = [\"Aborted1\", \"Collie\", \"Http21\", \"Page\", \"PauseUntil1\", \"SecretsEntry1\", \"StartOptions\", \"Subscription\"]",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Aborted1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Http21")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).PauseUntil1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).SecretsEntry1")
            ),
        ],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}

/// Hand-written digit-suffixed classes (`Http2`), standalone generated classes
/// (`Sha256`), independent non-union generated classes sharing a stem or digit
/// prefix, optional (`| None`) generated models, schemars-disambiguated
/// `TypeAlias` definitions, tagged `settings.rs` `TypedDict`s (`ProxySocks5`,
/// `AuthOauth2`), standalone untagged `TypedDict`s in 2-arm unions
/// (`Sha256 | Blake3`, `OAuth2 | ApiKey`, `Socks5 | str`, `Http2 | str`),
/// runtime `|` inside generated function bodies, string constants naming a
/// variant, non-variant module-attribute aliases/subclasses, and generated
/// union wrappers remain allowed in Python `__all__`.
#[test]
fn check_allows_non_positional_digit_suffixed_python_exports() {
    let workspace = workspace();
    workspace.append(
        "sdks/python/collie-client/src/goodfetch_collie_client/generated/models.py",
        "\n\nfrom typing import Literal, TypeAlias\n\n\nclass Sha2:\n    \"\"\"SHA-2 family.\"\"\"\n\n\nclass Sha256:\n    \"\"\"A standalone digest model.\"\"\"\n\n\nclass Tls1:\n    \"\"\"TLS 1.0 model.\"\"\"\n\n\nclass Tls12:\n    \"\"\"TLS 1.2 model.\"\"\"\n\n\nclass Tls13:\n    \"\"\"TLS 1.3 model.\"\"\"\n\n\nclass OAuth1:\n    \"\"\"Independent OAuth 1 model.\"\"\"\n\n\nclass OAuth2:\n    \"\"\"Independent OAuth 2 model.\"\"\"\n\n\ndef is_oauth(value: object) -> bool:\n    \"\"\"Runtime isinstance union must not mark OAuth1/OAuth2 as positional variants.\"\"\"\n    return isinstance(value, OAuth1 | OAuth2)\n\n\nclass GenHttp:\n    \"\"\"Independent HTTP/1 model.\"\"\"\n\n\nclass GenHttp2:\n    \"\"\"Independent HTTP/2 model.\"\"\"\n\n\nHttpConst = \"http\"\n\n\nclass HttpConst2:\n    \"\"\"Independent model sharing a constant prefix.\"\"\"\n\n\nclass Digest256:\n    \"\"\"Optional model used only with None.\"\"\"\n\n\nclass DigestHolder:\n    digest: Digest256 | None = None\n\n\nBlockCause2: TypeAlias = Literal[\"challenge\"] | str\n\n\nclass PauseUntil1:\n    \"\"\"First pause variant.\"\"\"\n\n\nclass PauseUntil2:\n    \"\"\"Second pause variant.\"\"\"\n\n\nPauseUntil = PauseUntil1 | PauseUntil2\n",
    );
    workspace.write(
        "sdks/python/collie-client/src/goodfetch_collie_client/generated/settings.py",
        b"\"\"\"Generated settings with tagged and standalone digit-suffixed TypedDicts.\"\"\"\n\nfrom typing import Literal, TypedDict\n\n\nclass ProxyHttp(TypedDict):\n    kind: Literal[\"http\"]\n    url: str\n\n\nclass ProxySocks4(TypedDict):\n    kind: Literal[\"socks4\"]\n    url: str\n\n\nclass ProxySocks5(TypedDict):\n    kind: Literal[\"socks5\"]\n    url: str\n\n\nclass AuthBasic(TypedDict):\n    kind: Literal[\"basic\"]\n\n\nclass AuthOauth2(TypedDict):\n    kind: Literal[\"oauth2\"]\n\n\nclass Sha256(TypedDict):\n    digest: str\n\n\nclass Blake3(TypedDict):\n    digest: str\n\n\nclass OAuth2(TypedDict):\n    token: str\n\n\nclass ApiKey(TypedDict):\n    key: str\n\n\nclass Socks5(TypedDict):\n    host: str\n\n\nclass Http2(TypedDict):\n    enabled: bool\n\n\nclass SettingsRoot(TypedDict):\n    proxy: ProxyHttp | ProxySocks5\n    socks: ProxySocks4 | ProxySocks5\n    auth: AuthBasic | AuthOauth2\n    hash_algo: Sha256 | Blake3\n    creds_a: OAuth2 | ApiKey\n    creds_b: ApiKey | OAuth2\n    tunnel: Socks5 | str\n    proto: Http2 | str\n    proto_opt: Http2 | str | None\n",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "from goodfetch_collie_client.generated.models import Page",
        "from goodfetch_collie_client.generated import models\nfrom goodfetch_collie_client.generated.models import BlockCause2, Digest256, GenHttp, GenHttp2, HttpConst2, OAuth1, OAuth2, Page, PauseUntil, Sha2, Sha256, Tls1, Tls12, Tls13\nfrom goodfetch_collie_client.generated.settings import AuthOauth2, Blake3, Http2 as SettingsHttp2, OAuth2 as SettingsOAuth2, ProxySocks4, ProxySocks5, Sha256 as SettingsSha256, Socks5",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "def helper() -> None:",
        "class Http:\n    \"\"\"Hand-written HTTP base.\"\"\"\n\n\nclass Http2:\n    \"\"\"Hand-written HTTP/2 type.\"\"\"\n\n\nSafePageAlias = models.Page\nSTRING_LABEL = \"PauseUntil1\"\nTYPED_LABEL: str = \"PauseUntil1\"\n\n\nclass SafePageSub(models.Page):\n    \"\"\"Subclasses a non-variant generated model via module attribute.\"\"\"\n\n\ndef helper() -> None:",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "__all__ = [\"Collie\", \"Page\", \"StartOptions\", \"Subscription\"]",
        "__all__ = [\"AuthOauth2\", \"Blake3\", \"BlockCause2\", \"Collie\", \"Digest256\", \"GenHttp\", \"GenHttp2\", \"Http\", \"Http2\", \"HttpConst2\", \"OAuth1\", \"OAuth2\", \"Page\", \"PauseUntil\", \"ProxySocks4\", \"ProxySocks5\", \"STRING_LABEL\", \"SafePageAlias\", \"SafePageSub\", \"SettingsHttp2\", \"SettingsOAuth2\", \"SettingsSha256\", \"Sha2\", \"Sha256\", \"Socks5\", \"StartOptions\", \"Subscription\", \"TYPED_LABEL\", \"Tls1\", \"Tls12\", \"Tls13\"]",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// Settings-style inline unions without a top-level stem wrapper — including
/// non-sequential variant numbers (`Entry2 | Entry3`, `Gap1 | str | Gap3`),
/// single-object inline `TypedDict` arms (`ProxyEntry1 | str`), keyword-split
/// `TypedDict` subclasses, and functional `TypedDict(...)` assignments — are
/// rejected when re-exported in Python `__all__`.
#[test]
fn check_refuses_settings_style_inline_and_functional_typed_dict_variants() {
    let workspace = workspace();
    workspace.write(
        "sdks/python/collie-client/src/goodfetch_collie_client/generated/settings.py",
        b"\"\"\"Generated settings.\"\"\"\n\nfrom typing import Literal, TypedDict\n\n\nclass Entry2(TypedDict):\n    \"\"\"Second entry arm.\"\"\"\n\n\nclass Entry3(TypedDict):\n    \"\"\"Third entry arm.\"\"\"\n\n\nclass Gap1(TypedDict):\n    \"\"\"First gap arm.\"\"\"\n\n\nclass Gap3(TypedDict):\n    \"\"\"Third gap arm.\"\"\"\n\n\nclass ProxyEntry1(TypedDict):\n    \"\"\"Single inline object arm at index 0.\"\"\"\n\n\nclass ProxyEntry2(TypedDict):\n    \"\"\"Single inline object arm at index 1.\"\"\"\n\n\nclass ProxyEntry3(TypedDict):\n    \"\"\"Single inline object arm after two collapsed literals.\"\"\"\n\n\nclass ProxyHttp(TypedDict):\n    kind: Literal[\"http\"]\n\n\nclass ProxyMix2(TypedDict):\n    \"\"\"Untagged arm after a tagged TypedDict arm.\"\"\"\n\n\n_KeywordBase1Keywords = TypedDict(\"_KeywordBase1Keywords\", {\"from\": str})\n\n\nclass KeywordBase1(_KeywordBase1Keywords):\n    \"\"\"Mixed keyword and regular keys arm.\"\"\"\n\n\nKeywordEntry1 = TypedDict(\"KeywordEntry1\", {\"from\": str})\n\n\nclass RootSettings(TypedDict):\n    entries: str | Entry2 | Entry3\n    gaps: Gap1 | str | Gap3\n    proxy: ProxyEntry1 | str\n    proxy_second: str | ProxyEntry2\n    proxy_after_lit: Literal[\"auto\", \"off\"] | ProxyEntry3\n    proxy_mix: ProxyHttp | ProxyMix2\n    mixed: KeywordBase1 | str\n    keyword_only: KeywordEntry1 | str\n",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "from goodfetch_collie_client.generated.models import Page",
        "from goodfetch_collie_client.generated.models import Page\nfrom goodfetch_collie_client.generated.settings import Entry2, Entry3, Gap1, Gap3, KeywordBase1, KeywordEntry1, ProxyEntry1, ProxyEntry2, ProxyEntry3, ProxyMix2",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "__all__ = [\"Collie\", \"Page\", \"StartOptions\", \"Subscription\"]",
        "__all__ = [\"Collie\", \"Entry2\", \"Entry3\", \"Gap1\", \"Gap3\", \"KeywordBase1\", \"KeywordEntry1\", \"Page\", \"ProxyEntry1\", \"ProxyEntry2\", \"ProxyEntry3\", \"ProxyMix2\", \"StartOptions\", \"Subscription\"]",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Entry2")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Entry3")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Gap1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Gap3")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).KeywordBase1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).KeywordEntry1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).ProxyEntry1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).ProxyEntry2")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).ProxyEntry3")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).ProxyMix2")
            ),
        ],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}

/// Local aliases (`Assign`, `TypeAlias`, PEP 695 `type`), module-attribute
/// re-exports, aliases inside generated modules, subclasses of positional
/// variants, and cross-module generated unions are all refused, while union
/// aliases remain allowed.
#[test]
fn check_refuses_aliased_subclassed_and_cross_module_positional_variants() {
    let workspace = workspace();
    workspace.append(
        "sdks/python/collie-client/src/goodfetch_collie_client/generated/models.py",
        "\n\nclass PauseUntil1:\n    \"\"\"First pause variant.\"\"\"\n\n\nclass PauseUntil2:\n    \"\"\"Second pause variant.\"\"\"\n\n\nPauseUntil = PauseUntil1 | PauseUntil2\n\n\nclass Cross1:\n    \"\"\"Variant referenced from another generated module.\"\"\"\n",
    );
    workspace.write(
        "sdks/python/collie-client/src/goodfetch_collie_client/generated/shared_types.py",
        b"\"\"\"Generated shared types.\"\"\"\n\nfrom typing import TypeAlias\n\nfrom goodfetch_collie_client.generated.models import Cross1, PauseUntil1\n\nPauseUntil1Alias: TypeAlias = PauseUntil1\nCross: TypeAlias = Cross1 | str\n",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "from goodfetch_collie_client.generated.models import Page",
        "from typing import TypeAlias\n\nfrom goodfetch_collie_client.generated import models\nfrom goodfetch_collie_client.generated.models import Cross1, Page, PauseUntil, PauseUntil1, PauseUntil2\nfrom goodfetch_collie_client.generated.shared_types import PauseUntil1Alias",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "def helper() -> None:",
        "LocalPause = PauseUntil1\nTypedPause: TypeAlias = PauseUntil1\ntype Pep695Pause = PauseUntil1\nAttrPause = models.PauseUntil1\nUnionAlias: TypeAlias = PauseUntil1 | PauseUntil2\nPauseCopy = PauseUntil\n\n\nclass SubPause(PauseUntil1):\n    \"\"\"Subclasses a positional variant.\"\"\"\n\n\ndef helper() -> None:",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "__all__ = [\"Collie\", \"Page\", \"StartOptions\", \"Subscription\"]",
        "__all__ = [\"AttrPause\", \"Collie\", \"Cross1\", \"LocalPause\", \"Page\", \"PauseCopy\", \"PauseUntil1Alias\", \"Pep695Pause\", \"StartOptions\", \"SubPause\", \"Subscription\", \"TypedPause\", \"UnionAlias\"]",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).AttrPause")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Cross1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).LocalPause")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).PauseUntil1Alias")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Pep695Pause")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).SubPause")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).TypedPause")
            ),
        ],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}

/// Same-name subclassing (`class PauseUntil1(PauseUntil1)`) and same-name
/// module-attribute subclassing (`class Shadowed(Shadowed.PauseUntil1)`) are
/// refused rather than resolving to the local class definition.
#[test]
fn check_refuses_same_name_subclass_of_positional_variant() {
    let workspace = workspace();
    workspace.append(
        "sdks/python/collie-client/src/goodfetch_collie_client/generated/models.py",
        "\n\nclass PauseUntil1:\n    \"\"\"First pause variant.\"\"\"\n\n\nclass PauseUntil2:\n    \"\"\"Second pause variant.\"\"\"\n\n\nPauseUntil = PauseUntil1 | PauseUntil2\n",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "from goodfetch_collie_client.generated.models import Page",
        "from goodfetch_collie_client.generated import models as Shadowed\nfrom goodfetch_collie_client.generated.models import Page, PauseUntil1",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "def helper() -> None:",
        "class PauseUntil1(PauseUntil1):\n    \"\"\"Same-name subclass of a positional variant.\"\"\"\n\n\nclass Shadowed(Shadowed.PauseUntil1):\n    \"\"\"Same-name attribute-base subclass of a positional variant.\"\"\"\n\n\ndef helper() -> None:",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "__all__ = [\"Collie\", \"Page\", \"StartOptions\", \"Subscription\"]",
        "__all__ = [\"Collie\", \"Page\", \"PauseUntil1\", \"Shadowed\", \"StartOptions\", \"Subscription\"]",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).PauseUntil1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Shadowed")
            ),
        ],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}

/// Quoted forward-reference `TypeAlias` / PEP 695 `type` aliases, quoted
/// generated unions (type aliases, generic subscripts, return annotations,
/// functional `TypedDict` field mappings), indirect module aliases,
/// `_LazyModels`-shadowed generated imports, bare `AnnAssign` / conditional
/// `if/else` rebindings, single-target unions (`Union[X]`, `X | X`), and
/// generic positional variants (`Box1[int] | Box2[int]`) are all refused.
#[test]
fn check_refuses_quoted_forward_refs_indirect_aliases_and_rebindings() {
    let workspace = workspace();
    workspace.append(
        "sdks/python/collie-client/src/goodfetch_collie_client/generated/models.py",
        "\n\nfrom typing import Generic, TypeAlias, TypedDict, TypeVar\n\nT = TypeVar(\"T\")\n\n\nclass PauseUntil1:\n    \"\"\"First pause variant.\"\"\"\n\n\nclass PauseUntil2:\n    \"\"\"Second pause variant.\"\"\"\n\n\nPauseUntil = PauseUntil1 | PauseUntil2\n\n\nclass LazyCross1:\n    \"\"\"Variant referenced through _LazyModels-shadowed module import.\"\"\"\n\n\nclass Ta1:\n    \"\"\"First quoted TypeAlias variant.\"\"\"\n\n\nclass Ta2:\n    \"\"\"Second quoted TypeAlias variant.\"\"\"\n\n\nTa: TypeAlias = \"Ta1 | Ta2\"\n\n\nclass Pep1:\n    \"\"\"First quoted PEP 695 variant.\"\"\"\n\n\nclass Pep2:\n    \"\"\"Second quoted PEP 695 variant.\"\"\"\n\n\ntype Pep = \"Pep1 | Pep2\"\n\n\nclass Bar1:\n    \"\"\"First generic subscript forward-ref variant.\"\"\"\n\n\nclass Bar2:\n    \"\"\"Second generic subscript forward-ref variant.\"\"\"\n\n\nclass BarHolder:\n    items: list[\"Bar1 | Bar2\"]\n\n\nclass Baz1:\n    \"\"\"First return-annotation forward-ref variant.\"\"\"\n\n\nclass Baz2:\n    \"\"\"Second return-annotation forward-ref variant.\"\"\"\n\n\nclass BazHolder:\n    def get_baz(self) -> \"Baz1 | Baz2\":\n        raise NotImplementedError\n\n\nclass Qux1(TypedDict):\n    value: str\n\n\nQuxContainer = TypedDict(\"QuxContainer\", {\"from\": \"Qux1 | str\"})\n\n\nclass Box1(Generic[T]):\n    \"\"\"First generic variant.\"\"\"\n\n\nclass Box2(Generic[T]):\n    \"\"\"Second generic variant.\"\"\"\n\n\nBox = Box1[int] | Box2[int]\n",
    );
    workspace.append(
        "sdks/python/collie-client/src/goodfetch_collie_client/generated/handles.py",
        "\n\nfrom typing import TYPE_CHECKING, Any, TypeAlias\n\nif TYPE_CHECKING:\n    from . import models\nelse:\n    class _LazyModels:\n        def __getattr__(self, name: str) -> Any:\n            raise AttributeError(name)\n\n    models = _LazyModels()\n\nLazyCross: TypeAlias = \"models.LazyCross1 | str\"\n",
    );
    workspace.append(
        "sdks/python/collie-client/src/goodfetch_collie_client/__init__.py",
        "\n\nfrom goodfetch_collie_client import generated\n\nSelfLoopPause = generated.models.PauseUntil1\n\n__all__ = [\"SelfLoopPause\"]\n",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "from goodfetch_collie_client.generated.models import Page",
        "from __future__ import annotations\n\nfrom typing import TYPE_CHECKING, TypeAlias, Union\n\nfrom goodfetch_collie_client import generated\nfrom goodfetch_collie_client.generated import models\nfrom goodfetch_collie_client.generated.models import Bar1, Baz1, Box1, LazyCross1, Page, Pep1, Qux1, Ta1\n\nif TYPE_CHECKING:\n    from goodfetch_collie_client.generated.models import PauseUntil1",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "def helper() -> None:",
        "QuotedTypedPause: TypeAlias = \"PauseUntil1\"\ntype QuotedPepPause = \"PauseUntil1\"\nQuotedAttrPause: TypeAlias = \"models.PauseUntil1\"\nGenAttrPause = generated.models.PauseUntil1\n_models_alias = models\nIndirectAttrPause = _models_alias.PauseUntil1\nBareAlias: object\nBareAlias = PauseUntil1\nif not TYPE_CHECKING:\n    CondPause = None\nelse:\n    CondPause = PauseUntil1\nSingleUnionAlias: TypeAlias = Union[PauseUntil1]\nDupUnionAlias = PauseUntil1 | PauseUntil1\n\n\ndef helper() -> None:",
    );
    workspace.edit(
        PYTHON_ENTRY,
        "__all__ = [\"Collie\", \"Page\", \"StartOptions\", \"Subscription\"]",
        "__all__ = [\"Bar1\", \"BareAlias\", \"Baz1\", \"Box1\", \"Collie\", \"CondPause\", \"DupUnionAlias\", \"GenAttrPause\", \"IndirectAttrPause\", \"LazyCross1\", \"Page\", \"Pep1\", \"QuotedAttrPause\", \"QuotedPepPause\", \"QuotedTypedPause\", \"Qux1\", \"SingleUnionAlias\", \"StartOptions\", \"Subscription\", \"Ta1\"]",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Bar1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).BareAlias")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Baz1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Box1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).CondPause")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).DupUnionAlias")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).GenAttrPause")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).IndirectAttrPause")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).LazyCross1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Pep1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).QuotedAttrPause")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).QuotedPepPause")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).QuotedTypedPause")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Qux1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).SingleUnionAlias")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).Ta1")
            ),
            finding(
                "generated-positional-variant",
                &format!("{PYTHON_MANIFEST} (module).SelfLoopPause")
            ),
        ],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}
