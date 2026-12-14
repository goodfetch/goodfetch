//! `xtask sdk-exports`'s doc obligations: each rule `sdks/doc-obligations.toml`
//! lists is in the doc text of every member, catalog entry, schema and page
//! it binds, at its start when it opens it (ADRs 0117, 0119, 0121). An
//! obligation bound to nothing, or pending on an entry that now exists,
//! fails; each text is English only (ADR 0073), and an operation's
//! description, which an MCP tool's description copies, holds at most 2,048
//! characters. The fixture is the one of `xtask sdk-exports`.
//! Covers: story:11-193, story:11-194, story:11-196, story:11-173

use rstest::rstest;

use crate::common::workspace::{Finding, Workspace, finding};

const OBLIGATIONS: &str = "sdks/doc-obligations.toml";
const CATALOG: &str = "crates/goodfetch-protocol/generated/catalog.json";
const BUNDLE: &str = "crates/goodfetch-protocol/generated/bundle.json";
const GUIDE: &str = "docs/runs.md";
const COLLIE: &str = "sdks/typescript/collie/src/collie.ts";
const TS_INDEX: &str = "sdks/typescript/collie/src/index.ts";
const TS_MANIFEST: &str = "sdks/typescript/manifest.toml";
const RUST_COLLIE: &str = "crates/goodfetch-collie/src/lib.rs";
const RUST_COLLIE_MANIFEST: &str = "crates/goodfetch-collie/manifest.toml";
const RUST_FOXHOUND: &str = "crates/foxhound/goodfetch-foxhound/src/foxhound.rs";
const RUST_BLOCKING: &str = "crates/foxhound/goodfetch-foxhound/src/blocking.rs";
const PYTHON_COLLIE: &str = "sdks/python/collie/src/goodfetch_collie/collie.py";
const PYTHON_INIT: &str = "sdks/python/collie/src/goodfetch_collie/__init__.py";
const PYTHON_MANIFEST: &str = "sdks/python/manifest.toml";
/// `run.abort`'s description, which an obligation of the fixture binds.
const ABORTS: &str = "Aborts the Run.";

fn workspace() -> Workspace {
    let workspace = Workspace::from_fixture("sdk-exports");
    workspace.link_installed_runners();
    workspace
}

/// Fixture copy where every SDK language (TypeScript, Rust including
/// `blocking::Foxhound`, and Python) exports `Foxhound.close` with doc text
/// satisfying `"Closes it."` and `"Closes the Run."`, while Rust's async
/// `Foxhound.close` keeps its original `"Closes it."` doc.
fn workspace_with_foxhound_close_in_all_sdks() -> Workspace {
    let workspace = workspace();
    workspace.append(
        COLLIE,
        "export class Foxhound {\n  /** Closes it. Closes the Run. */\n  close(): void {}\n}\n",
    );
    workspace.edit(
        TS_INDEX,
        "export { Collie } from \"./collie.ts\";",
        "export { Collie, Foxhound } from \"./collie.ts\";",
    );
    workspace.edit(
        RUST_BLOCKING,
        "    /// Opens a connection.\n    pub fn connect(inner: super::Foxhound) -> Self {\n        Self { inner }\n    }\n}",
        "    /// Opens a connection.\n    pub fn connect(inner: super::Foxhound) -> Self {\n        Self { inner }\n    }\n\n    /// Closes it. Closes the Run.\n    pub fn close(&self) {}\n}",
    );
    workspace.append(
        PYTHON_COLLIE,
        "class Foxhound:\n    def close(self) -> None:\n        \"\"\"Closes it. Closes the Run.\"\"\"\n",
    );
    workspace.edit(
        PYTHON_INIT,
        "from goodfetch_collie.collie import Collie, StartOptions",
        "from goodfetch_collie.collie import Collie, Foxhound, StartOptions",
    );
    workspace.edit(
        PYTHON_INIT,
        "__all__ = [\"Collie\", \"Page\", \"StartOptions\", \"Subscription\"]",
        "__all__ = [\"Collie\", \"Foxhound\", \"Page\", \"StartOptions\", \"Subscription\"]",
    );
    workspace
}

/// Fixture copy where TypeScript, Rust (`goodfetch-collie`), and Python all
/// export `Collie.close`, with TypeScript and Rust carrying `"Closes the
/// connection."`.
fn workspace_with_collie_in_all_sdks() -> Workspace {
    let workspace = workspace();
    workspace.edit(
        COLLIE,
        "  close(): void {",
        "  /** Closes the connection. */\n  close(): void {",
    );
    workspace.append(
        RUST_COLLIE,
        "pub struct Collie;\n\nimpl Collie {\n    /// Closes the connection.\n    pub fn close(&self) {}\n}\n",
    );
    workspace
}

/// Fixture copy where TypeScript, Rust (`goodfetch-collie`), and Python each
/// list `Run.close` for `run.abort` with doc `"Aborts the Run. Stops with a
/// Checkpoint."`, bound by `{ entry = "run.abort", member = "close" }`.
fn workspace_with_run_close_in_all_sdks() -> Workspace {
    let workspace = workspace();
    workspace.append(
        COLLIE,
        "export class Run {\n  /** Aborts the Run. Stops with a Checkpoint. */\n  close(): void {}\n}\n",
    );
    workspace.edit(
        TS_INDEX,
        "export { Collie } from \"./collie.ts\";",
        "export { Collie, Run } from \"./collie.ts\";",
    );
    workspace.append(
        TS_MANIFEST,
        "[[member]]\npackage = \"@goodfetch/collie\"\nreceiver = \"Run\"\nmember = \"close\"\nentry = \"run.abort\"\nwords = [\"close\"]\nform = \"closer\"\n",
    );
    workspace.append(
        RUST_COLLIE,
        "pub struct Run;\n\nimpl Run {\n    /// Aborts the Run. Stops with a Checkpoint.\n    pub fn close(&self) {}\n}\n",
    );
    workspace.append(
        RUST_COLLIE_MANIFEST,
        "[[member]]\ncrate = \"goodfetch-collie\"\nreceiver = \"Run\"\nmember = \"close\"\nentry = \"run.abort\"\nwords = [\"close\"]\nform = \"closer\"\n",
    );
    workspace.append(
        PYTHON_COLLIE,
        "class Run:\n    def close(self) -> None:\n        \"\"\"Aborts the Run. Stops with a Checkpoint.\"\"\"\n",
    );
    workspace.edit(
        PYTHON_INIT,
        "from goodfetch_collie.collie import Collie, StartOptions",
        "from goodfetch_collie.collie import Collie, Run, StartOptions",
    );
    workspace.edit(
        PYTHON_INIT,
        "__all__ = [\"Collie\", \"Page\", \"StartOptions\", \"Subscription\"]",
        "__all__ = [\"Collie\", \"Page\", \"Run\", \"StartOptions\", \"Subscription\"]",
    );
    workspace.append(
        PYTHON_MANIFEST,
        "[[member]]\npackage = \"goodfetch_collie\"\nreceiver = \"Run\"\nmember = \"close\"\nentry = \"run.abort\"\nwords = [\"close\"]\nform = \"closer\"\n",
    );
    workspace.append(
        OBLIGATIONS,
        "\n[[obligation]]\ntext = \"Stops with a Checkpoint.\"\nmembers = [{ entry = \"run.abort\", member = \"close\" }]\n",
    );
    workspace
}

/// The fixture's obligation that each member serving `run.start` opens with
/// "Starts a Run".
#[rstest]
#[case::typescript(COLLIE, "sdks/typescript/manifest.toml Collie.start")]
#[case::rust(
    RUST_FOXHOUND,
    "crates/foxhound/goodfetch-foxhound/manifest.toml Foxhound.launch"
)]
#[case::python(PYTHON_COLLIE, "sdks/python/manifest.toml Collie.launch")]
fn check_refuses_a_member_whose_doc_does_not_open_with_its_obligation(
    #[case] file: &str,
    #[case] subject: &str,
) {
    let workspace = workspace();
    workspace.edit(
        file,
        "Starts a Run, and",
        "Once called, it Starts a Run, and",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("missing-obligation", subject)],
        "{}",
        outcome.stdout
    );
    assert!(
        outcome
            .stdout
            .contains("does not open with \"Starts a Run\""),
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// A member is chosen by its receiver as every SDK names it and its words
/// joined by `_`, and its doc holds the text however it wraps it.
#[rstest]
#[case::held("Closes it.", vec![])]
#[case::wrapped("Closes\n it.", vec![])]
#[case::lacking(
    "Closes the Run.",
    vec![finding(
        "missing-obligation",
        "crates/foxhound/goodfetch-foxhound/manifest.toml Foxhound.close"
    )]
)]
fn check_reads_the_members_an_obligation_chooses(
    #[case] text: &str,
    #[case] expected: Vec<Finding>,
) {
    let workspace = workspace_with_foxhound_close_in_all_sdks();
    workspace.append(
        OBLIGATIONS,
        &format!(
            "\n[[obligation]]\ntext = \"\"\"{text}\"\"\"\nmembers = [{{ receiver = \"Foxhound\", member = \"close\" }}]\n"
        ),
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(outcome.findings(), expected, "{}", outcome.stdout);
}

/// The generator copies an operation's description and a schema's into
/// every SDK, so the obligation is read there, as on a docs page.
#[rstest]
#[case::operation(
    CATALOG,
    ABORTS,
    "Aborts it.",
    "crates/goodfetch-protocol/generated/catalog.json run.abort"
)]
#[case::schema(
    BUNDLE,
    "resolved again at each use",
    "resolved once",
    "crates/goodfetch-protocol/generated/bundle.json Locator"
)]
#[case::page(GUIDE, "`SIGINT` and", "`SIGHUP` and", GUIDE)]
fn check_refuses_a_text_lacking_its_obligation(
    #[case] file: &str,
    #[case] from: &str,
    #[case] to: &str,
    #[case] subject: &str,
) {
    let workspace = workspace();
    workspace.edit(file, from, to);

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("missing-obligation", subject)],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::operation("operations = [\"page.gone\"]", "page.gone")]
#[case::setting("settings = [\"cache.gone\"]", "cache.gone")]
#[case::schema("schemas = [\"Gone\"]", "Gone")]
#[case::page("pages = [\"docs/gone.md\"]", "docs/gone.md")]
#[case::member(
    "members = [{ receiver = \"Nobody\", member = \"close\" }]",
    "Nobody.close"
)]
#[case::nothing("", "obligation 6")]
fn check_refuses_an_obligation_bound_to_nothing(#[case] binding: &str, #[case] bound: &str) {
    let workspace = workspace();
    workspace.append(
        OBLIGATIONS,
        &format!("\n[[obligation]]\ntext = \"Gone.\"\n{binding}\n"),
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("unbound", &format!("{OBLIGATIONS} {bound}"))],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// The fixture's pending obligation waits for `page.act` and `cache.mode`.
#[rstest]
#[case::operation(
    "\"operations\": [\n    {\n      \"name\": \"page.act\",\n      \"product\": \"collie\",\n      \"description\": \"Needs a model.\",\n      \"stability\": \"stable\",\n      \"deprecated\": null,\n      \"reach\": \"person_only\"\n    },",
    "page.act"
)]
#[case::setting(
    "\"settings\": [{ \"name\": \"cache.mode\", \"description\": \"How the Response cache serves.\" }],\n  \"operations\": [",
    "cache.mode"
)]
fn check_refuses_a_pending_obligation_whose_entry_exists(#[case] to: &str, #[case] entry: &str) {
    let workspace = workspace();
    workspace.edit(CATALOG, "\"operations\": [", to);

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("pending-bound", &format!("{OBLIGATIONS} {entry}"))],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::obligation(
    OBLIGATIONS,
    "text = \"Needs a model\"",
    "text = \"Exige un modèle\"",
    "sdks/doc-obligations.toml obligation 5"
)]
#[case::operation(
    CATALOG,
    ABORTS,
    "Aborts the Run. Arrête le Run.",
    "crates/goodfetch-protocol/generated/catalog.json run.abort"
)]
#[case::member(
    COLLIE,
    "once it is started.",
    "once it is started. Démarre.",
    "sdks/typescript/manifest.toml Collie.start"
)]
#[case::page(
    GUIDE,
    "In a service",
    "Dans un service, à l'arrêt, in a service",
    GUIDE
)]
fn check_refuses_a_text_in_another_language(
    #[case] file: &str,
    #[case] from: &str,
    #[case] to: &str,
    #[case] subject: &str,
) {
    let workspace = workspace();
    workspace.edit(file, from, to);

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("not-english", subject)],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// 2,048 characters is the longest description: "Aborts the Run. " and
/// 2,032 more make 2,048.
#[rstest]
#[case::at_the_limit(2_032, vec![])]
#[case::past_it(
    2_033,
    vec![finding("too-long", "crates/goodfetch-protocol/generated/catalog.json run.abort")]
)]
fn check_refuses_an_operation_description_past_2048_characters(
    #[case] more: usize,
    #[case] expected: Vec<Finding>,
) {
    let workspace = workspace();
    workspace.edit(CATALOG, ABORTS, &format!("{ABORTS} {}", "x".repeat(more)));

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(outcome.findings(), expected, "{}", outcome.stdout);
}

#[test]
fn check_fails_without_its_obligations() {
    let workspace = workspace();
    workspace.remove(OBLIGATIONS);

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert!(outcome.stderr.contains(OBLIGATIONS), "{}", outcome.stderr);
    assert_eq!(outcome.code, 2);
}

/// A non-operation doc obligation (`entry` omitted) reads every SDK's real
/// hand-written exports directly: dropping the member's `entry = "none"` row
/// from one SDK's manifest and stripping its doc still fails, even while
/// another SDK keeps the row and doc.
#[test]
fn check_refuses_a_non_op_member_dropped_from_one_sdk_manifest_with_stripped_doc() {
    let workspace = workspace_with_collie_in_all_sdks();
    workspace.edit(
        PYTHON_MANIFEST,
        "[[member]]\npackage = \"goodfetch_collie\"\nreceiver = \"Collie\"\nmember = \"close\"\nentry = \"none\"\nreason = \"Closes the Connection.\"\nwords = [\"close\"]\nform = \"closer\"\n",
        "",
    );
    workspace.append(
        OBLIGATIONS,
        "\n[[obligation]]\ntext = \"Closes the connection.\"\nmembers = [{ receiver = \"Collie\", member = \"close\" }]\n",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "missing-obligation",
            "sdks/python/manifest.toml Collie.close"
        )],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// Dropping a non-op member from one SDK's exported API while that SDK still
/// exports the receiver and another SDK still exports the member fails with
/// `unbound`.
#[test]
fn check_refuses_a_non_op_member_dropped_from_one_sdk_export_while_receiver_remains() {
    let workspace = workspace_with_collie_in_all_sdks();
    workspace.edit(
        PYTHON_MANIFEST,
        "[[member]]\npackage = \"goodfetch_collie\"\nreceiver = \"Collie\"\nmember = \"close\"\nentry = \"none\"\nreason = \"Closes the Connection.\"\nwords = [\"close\"]\nform = \"closer\"\n",
        "",
    );
    workspace.edit(
        PYTHON_COLLIE,
        "    def close(self) -> None:\n        \"\"\"Closes it.\"\"\"\n\n",
        "",
    );
    workspace.append(
        OBLIGATIONS,
        "\n[[obligation]]\ntext = \"Closes the connection.\"\nmembers = [{ receiver = \"Collie\", member = \"close\" }]\n",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unbound",
            "sdks/doc-obligations.toml sdks/python/manifest.toml Collie.close"
        )],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// Dropping a non-op method from a Rust `blocking::` twin while its async
/// sibling keeps the method fails with `unbound` naming the blocking twin.
#[test]
fn check_refuses_non_op_rust_blocking_twin_missing_member_while_async_keeps_it() {
    let workspace = workspace_with_collie_in_all_sdks();
    workspace.edit(
        PYTHON_COLLIE,
        "        \"\"\"Closes it.\"\"\"",
        "        \"\"\"Closes the connection.\"\"\"",
    );
    workspace.append(
        RUST_COLLIE,
        "pub mod blocking {\n    pub struct Collie;\n\n    impl Collie {\n        pub fn status(&self) {}\n    }\n}\n",
    );
    workspace.append(
        OBLIGATIONS,
        "\n[[obligation]]\ntext = \"Closes the connection.\"\nmembers = [{ receiver = \"Collie\", member = \"close\" }]\n",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unbound",
            "sdks/doc-obligations.toml crates/goodfetch-collie/manifest.toml blocking::Collie.close"
        )],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// Renaming a non-op obligation's receiver in one SDK (so that SDK exports no
/// receiver under the obligated name) fails with a language-level `unbound`.
#[test]
fn check_refuses_non_op_receiver_renamed_in_one_sdk() {
    let workspace = workspace_with_collie_in_all_sdks();
    workspace.edit(
        PYTHON_COLLIE,
        "class Collie(Generic[T], ConnectionMembers):",
        "class RenamedCollie(Generic[T], ConnectionMembers):",
    );
    workspace.edit(
        PYTHON_COLLIE,
        "def connect(cls) -> \"Collie[T]\":",
        "def connect(cls) -> \"RenamedCollie[T]\":",
    );
    workspace.edit(
        PYTHON_COLLIE,
        "def __enter__(self) -> \"Collie[T]\":",
        "def __enter__(self) -> \"RenamedCollie[T]\":",
    );
    workspace.edit(
        PYTHON_INIT,
        "from goodfetch_collie.collie import Collie, StartOptions",
        "from goodfetch_collie.collie import RenamedCollie, StartOptions",
    );
    workspace.edit(
        PYTHON_INIT,
        "__all__ = [\"Collie\", \"Page\", \"StartOptions\", \"Subscription\"]",
        "__all__ = [\"Page\", \"RenamedCollie\", \"StartOptions\", \"Subscription\"]",
    );
    let updated_manifest = workspace
        .read_text(PYTHON_MANIFEST)
        .replace("receiver = \"Collie\"", "receiver = \"RenamedCollie\"")
        .replace("member = \"Collie\"", "member = \"RenamedCollie\"")
        .replace("words = [\"collie\"]", "words = [\"renamed\", \"collie\"]");
    workspace.write(PYTHON_MANIFEST, updated_manifest.as_bytes());
    workspace.append(
        OBLIGATIONS,
        "\n[[obligation]]\ntext = \"Closes the connection.\"\nmembers = [{ receiver = \"Collie\", member = \"close\" }]\n",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unbound",
            "sdks/doc-obligations.toml Python Collie.close"
        )],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// Dropping a non-op receiver's sole method so only its `(module)`, `(crate)`,
/// or `blocking` type export remains still fails with `unbound`.
#[rstest]
#[case::rust_crate("rust_crate", "crates/goodfetch-collie/manifest.toml Extra.close")]
#[case::rust_blocking(
    "rust_blocking",
    "crates/goodfetch-collie/manifest.toml blocking::Extra.close"
)]
#[case::python_module("python_module", "sdks/python/manifest.toml Extra.close")]
#[case::typescript_module("typescript_module", "sdks/typescript/manifest.toml Extra.close")]
fn check_refuses_non_op_type_only_receiver_with_sole_method_dropped(
    #[case] mode: &str,
    #[case] expected_subject: &str,
) {
    let workspace = workspace();
    let ts_def = if mode == "typescript_module" {
        "export interface Extra {\n  id: string;\n}\n"
    } else {
        "export class Extra {\n  /** Closes the connection. */\n  close(): void {}\n}\n"
    };
    workspace.append(COLLIE, ts_def);
    workspace.edit(
        TS_INDEX,
        "export { Collie } from \"./collie.ts\";",
        if mode == "typescript_module" {
            "export { Collie } from \"./collie.ts\";\nexport type { Extra } from \"./collie.ts\";"
        } else {
            "export { Collie, Extra } from \"./collie.ts\";"
        },
    );
    let rust_def = match mode {
        "rust_crate" => "pub struct Extra;\n",
        "rust_blocking" => {
            "pub struct Extra;\nimpl Extra {\n    /// Closes the connection.\n    pub fn close(&self) {}\n}\npub mod blocking {\n    pub struct Extra;\n}\n"
        }
        _ => {
            "pub struct Extra;\nimpl Extra {\n    /// Closes the connection.\n    pub fn close(&self) {}\n}\n"
        }
    };
    workspace.append(RUST_COLLIE, rust_def);
    let py_def = if mode == "python_module" {
        "class Extra:\n    \"\"\"Type-only receiver.\"\"\"\n"
    } else {
        "class Extra:\n    def close(self) -> None:\n        \"\"\"Closes the connection.\"\"\"\n"
    };
    workspace.append(PYTHON_COLLIE, py_def);
    workspace.edit(
        PYTHON_INIT,
        "from goodfetch_collie.collie import Collie, StartOptions",
        "from goodfetch_collie.collie import Collie, Extra, StartOptions",
    );
    workspace.edit(
        PYTHON_INIT,
        "__all__ = [\"Collie\", \"Page\", \"StartOptions\", \"Subscription\"]",
        "__all__ = [\"Collie\", \"Extra\", \"Page\", \"StartOptions\", \"Subscription\"]",
    );
    workspace.append(
        OBLIGATIONS,
        "\n[[obligation]]\ntext = \"Closes the connection.\"\nmembers = [{ receiver = \"Extra\", member = \"close\" }]\n",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unbound",
            &format!("{OBLIGATIONS} {expected_subject}")
        )],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// A member selector with neither `entry` nor `receiver` fails at parse time
/// (exit code `2`) so it cannot silently pass without binding receivers.
#[test]
fn check_rejects_selector_without_entry_or_receiver_as_parse_error() {
    let workspace = workspace();
    workspace.append(
        OBLIGATIONS,
        "\n[[obligation]]\ntext = \"Closes it.\"\nmembers = [{ member = \"close\" }]\n",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.code, 2,
        "stdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
    assert!(outcome.stderr.contains("entry"), "{}", outcome.stderr);
    assert!(outcome.stderr.contains("receiver"), "{}", outcome.stderr);
}

/// Dropping a Rust `blocking::` twin from the manifest and stripping its doc
/// while its async sibling stays listed on `{ entry = "run.abort", member =
/// "close" }` still fails with `missing-obligation`.
#[test]
fn check_refuses_op_member_rust_blocking_twin_dropped_from_manifest_with_stripped_doc() {
    let workspace = workspace_with_run_close_in_all_sdks();
    workspace.append(
        RUST_COLLIE,
        "pub mod blocking {\n    pub struct Run;\n\n    impl Run {\n        /// Aborts the Run.\n        pub fn close(&self) {}\n    }\n}\n",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "missing-obligation",
            "crates/goodfetch-collie/manifest.toml blocking::Run.close"
        )],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

/// Dropping a TypeScript subclass override (`CrawlRun extends Run`) from the
/// manifest and stripping its doc while `Run.close` stays listed on `{ entry =
/// "run.abort", member = "close" }` still fails with `missing-obligation`,
/// without pulling in unrelated receivers that only share `AsyncDisposable`.
#[test]
fn check_refuses_op_member_ts_subclass_dropped_from_manifest_with_stripped_doc() {
    let workspace = workspace_with_run_close_in_all_sdks();
    workspace.append(
        COLLIE,
        "export class CrawlRun extends Run {\n  /** Aborts the Run. */\n  override close(): void {}\n}\n\nexport class RunView implements AsyncDisposable {\n  /** Unrelated view close. */\n  close(): void {}\n  async [Symbol.asyncDispose](): Promise<void> {}\n}\n",
    );
    workspace.edit(
        TS_INDEX,
        "export { Collie, Run } from \"./collie.ts\";",
        "export { Collie, CrawlRun, Run, RunView } from \"./collie.ts\";",
    );

    let outcome = workspace.xtask(&["sdk-exports"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "missing-obligation",
            "sdks/typescript/manifest.toml CrawlRun.close"
        )],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}
