//! The Mask writers check (spec #564): every writer the Products' crates hold
//! is listed with how it meets the `Mask`, so a new writer cannot skip it
//! unseen.
//! Covers: story:4-56

use rstest::rstest;

use crate::common::workspace::{Workspace, finding};

const LIST: &str = "crates/goodfetch-engine/src/mask/writers.toml";
const WRITER: &str = "crates/goodfetch-engine/src/report.rs";

/// A file that writes one whole.
const ONE_WRITE: &str =
    "fn keep(path: &Path) {\n    std::fs::write(path, \"report\").unwrap();\n}\n";

/// A file that writes two wholes.
const TWO_WRITES: &str = "fn keep(path: &Path) {\n    std::fs::write(path, \"report\").unwrap();\n    std::fs::write(path, \"again\").unwrap();\n}\n";

/// A list holding `path`, whose writers hold no value.
fn listing(path: &str) -> String {
    format!("[[writer]]\npath = \"{path}\"\nhow = \"holds no value: a report\"\n")
}

fn workspace(list: &str, files: &[(&str, &str)]) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(LIST, list.as_bytes());
    for (path, source) in files {
        workspace.write(path, source.as_bytes());
    }
    workspace
}

/// Any crate adding a file write fails the check until the list says how it
/// meets the `Mask`.
#[test]
fn a_writer_the_list_does_not_hold_fails() {
    let workspace = workspace("writer = []\n", &[(WRITER, ONE_WRITE)]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("mask-writer-unlisted", WRITER)]
    );
    assert_eq!(outcome.code, 1);
}

/// `File::options()` opens files for writing just as `OpenOptions::new()` does
/// and must be caught when unlisted.
#[test]
fn a_file_options_writer_fails_when_unlisted() {
    let source = "fn keep(path: &Path) {\n    std::fs::File::options().create(true).append(true).open(path).unwrap();\n}\n";
    let workspace = workspace("writer = []\n", &[(WRITER, source)]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("mask-writer-unlisted", WRITER)]
    );
    assert_eq!(outcome.code, 1);
}

/// Per-module registration covers any number of writers in the listed file
/// without requiring a brittle per-file count.
#[test]
fn a_listed_file_with_multiple_writers_passes() {
    let workspace = workspace(&listing(WRITER), &[(WRITER, TWO_WRITES)]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(outcome.findings(), Vec::new());
    assert_eq!(outcome.code, 0);
}

#[test]
fn a_listed_file_that_holds_no_writer_now_fails() {
    let workspace = workspace(&listing(WRITER), &[(WRITER, "fn nothing() {}\n")]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("mask-writer-gone", WRITER)]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_listed_writer_that_does_not_say_how_it_meets_the_mask_fails() {
    let list = format!("[[writer]]\npath = \"{WRITER}\"\nhow = \" \"\n");
    let workspace = workspace(&list, &[(WRITER, ONE_WRITE)]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("mask-writer-unexplained", WRITER)]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_listed_writer_passes() {
    let workspace = workspace(&listing(WRITER), &[(WRITER, ONE_WRITE)]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(outcome.findings(), Vec::new());
    assert_eq!(outcome.code, 0);
}

#[test]
fn a_cfg_test_writer_in_production_file_is_ignored() {
    let source = r#"
fn prod() {}

#[cfg(test)]
mod tests {
    fn helper(path: &std::path::Path) {
        let _ = std::fs::write(path, "fixture");
    }
}

#[cfg(all(test, unix))]
fn unix_test_helper(path: &std::path::Path) {
    let _ = std::fs::File::options().create(true).write(true).open(path);
}
"#;
    let workspace = workspace("writer = []\n", &[(WRITER, source)]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(outcome.findings(), Vec::new());
    assert_eq!(outcome.code, 0);
}

#[test]
fn an_out_of_line_cfg_test_module_writer_is_ignored() {
    let workspace = workspace(
        "writer = []\n",
        &[
            (
                "crates/goodfetch-engine/src/bridge.rs",
                "#[cfg(all(test, target_os = \"linux\"))]\nmod bridge_sink;\n",
            ),
            (
                "crates/goodfetch-engine/src/bridge/bridge_sink.rs",
                ONE_WRITE,
            ),
        ],
    );

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(outcome.findings(), Vec::new());
    assert_eq!(outcome.code, 0);
}

#[test]
fn a_sql_create_table_in_format_macro_fails_when_unlisted() {
    let source =
        "fn schema(name: &str) -> String {\n    format!(\"CREATE TABLE {name} (id INTEGER)\")\n}\n";
    let workspace = workspace("writer = []\n", &[(WRITER, source)]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("mask-writer-unlisted", WRITER)]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_writer_call_inside_a_macro_fails_when_unlisted() {
    let source = r#"
async fn run(path: &std::path::Path) {
    tokio::select! {
        _ = async { let _ = std::fs::write(path, b"secret"); } => {}
    }
}
"#;
    let workspace = workspace("writer = []\n", &[(WRITER, source)]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("mask-writer-unlisted", WRITER)]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_durable_replace_fs_copy_or_tempfile_writer_fails_when_unlisted() {
    let cases = [
        (
            "crates/goodfetch-engine/src/body_case.rs",
            "fn save(p: &Path, b: &[u8]) { crate::durable::replace(p, b).unwrap(); }\n",
        ),
        (
            "crates/goodfetch-engine/src/copy_case.rs",
            "fn dup(a: &Path, b: &Path) { std::fs::copy(a, b).unwrap(); }\n",
        ),
        (
            "crates/goodfetch-engine/src/named_temp_case.rs",
            "fn stage(d: &Path) { let _ = tempfile::NamedTempFile::new_in(d); }\n",
        ),
        (
            "crates/goodfetch-engine/src/builder_file_case.rs",
            "fn stage(d: &Path) { let _ = tempfile::Builder::new().prefix(\".p\").tempfile_in(d); }\n",
        ),
        (
            "crates/goodfetch-engine/src/create_hidden_case.rs",
            "fn save(d: &Path) { let _ = tempfile::Builder::new().make_in(d, create_hidden); }\n",
        ),
        (
            "crates/goodfetch-engine/src/aliased_copy_case.rs",
            "use std::fs::copy as c;\nfn dup(a: &Path, b: &Path) { let _ = c(a, b); }\n",
        ),
        (
            "crates/goodfetch-engine/src/tempfile_free_case.rs",
            "fn tmp() { let _ = tempfile::tempfile(); }\n",
        ),
    ];
    let workspace = workspace("writer = []\n", &cases);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding(
                "mask-writer-unlisted",
                "crates/goodfetch-engine/src/aliased_copy_case.rs",
            ),
            finding(
                "mask-writer-unlisted",
                "crates/goodfetch-engine/src/body_case.rs"
            ),
            finding(
                "mask-writer-unlisted",
                "crates/goodfetch-engine/src/builder_file_case.rs",
            ),
            finding(
                "mask-writer-unlisted",
                "crates/goodfetch-engine/src/copy_case.rs"
            ),
            finding(
                "mask-writer-unlisted",
                "crates/goodfetch-engine/src/create_hidden_case.rs",
            ),
            finding(
                "mask-writer-unlisted",
                "crates/goodfetch-engine/src/named_temp_case.rs",
            ),
            finding(
                "mask-writer-unlisted",
                "crates/goodfetch-engine/src/tempfile_free_case.rs",
            ),
        ]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_tempfile_builder_tempdir_is_ignored() {
    let source =
        "fn mk(d: &Path) { let _ = tempfile::Builder::new().prefix(\"tmp-\").tempdir_in(d); }\n";
    let workspace = workspace("writer = []\n", &[(WRITER, source)]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(outcome.findings(), Vec::new());
    assert_eq!(outcome.code, 0);
}

#[test]
fn a_writer_name_as_string_literal_inside_macro_is_ignored() {
    let source = "fn msg() -> String {\n    format!(\"use std::fs::write or File::options\")\n}\n";
    let workspace = workspace("writer = []\n", &[(WRITER, source)]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(outcome.findings(), Vec::new());
    assert_eq!(outcome.code, 0);
}

/// What writes no Product output is left out, and so is a comment or non-SQL
/// string literal that merely mentions a writer API.
#[rstest]
#[case::a_test_file("crates/goodfetch-engine/src/report/tests.rs", ONE_WRITE)]
#[case::an_integration_test("crates/goodfetch-engine/tests/it/report.rs", ONE_WRITE)]
#[case::a_benchmark("crates/goodfetch-engine/benches/report.rs", ONE_WRITE)]
#[case::an_example("crates/goodfetch-engine/examples/report.rs", ONE_WRITE)]
#[case::a_build_script("crates/goodfetch-engine/build.rs", ONE_WRITE)]
#[case::test_support("crates/goodfetch-test-support/src/report.rs", ONE_WRITE)]
#[case::test_client("crates/goodfetch-test-client/src/journey_steps/j009.rs", ONE_WRITE)]
#[case::a_comment(WRITER, "// std::fs::write(path, bytes)\nfn nothing() {}\n")]
#[case::a_doc_comment(WRITER, "/// CREATE TABLE ignored_in_doc\nfn nothing() {}\n")]
#[case::a_string_literal(WRITER, "const HINT: &str = \"OpenOptions::new() File::options()\";\n")]
fn what_writes_no_product_output_is_left_out(#[case] path: &str, #[case] source: &str) {
    let workspace = workspace("writer = []\n", &[(path, source)]);

    let outcome = workspace.xtask(&["mask-writers"]);

    assert_eq!(outcome.findings(), Vec::new());
    assert_eq!(outcome.code, 0);
}
