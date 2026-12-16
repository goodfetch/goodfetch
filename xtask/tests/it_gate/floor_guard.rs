//! `xtask floor-guard`: the Quality register's Floor over a change, from the
//! merge base to its head (ADR 0140). Each move that lowers the bar has a known
//! violation here, a clean control, and a `Quality-change:` trailer accepting
//! it; an error of the guard's own is never a clean verdict.

use rstest::rstest;

use crate::common::workspace::{Outcome, Workspace, finding};

const TESTING: &str = "TESTING.md";
const MANIFEST: &str = "ci/quality-register.toml";
const PROTECTED_FILES: &str = "ci/protected-files.toml";

const PROTECTED_FILES_TOML: &str = r#"
version = 1

paths = [
  "ci/protected-files.toml",
  "gate/guard.rs",
  "gate/benches/",
]
"#;

/// A `TESTING.md` in the real one's shape, with the text sections the guard reads.
const REGISTER: &str = "\
# Testing

## Quality register

Until the gate's spec builds them, this prose changes freely.

### Floor

- **No new suppression comment,** except these forms:
  - Rust: `#[expect(lint, reason = \"…\")]`.
- **No edit to the gate's own files** (its benchmarks, the floor guard) without a `Quality-change` trailer. The single typed list lives in [`ci/protected-files.toml`](ci/protected-files.toml).

### Recorded changes

- **A change the Floor would flag carries a commit trailer.**

### Rules

- **Tightening is silent; loosening is loud.**

## Security

Not the register.
";

/// A typed `ci/quality-register.toml` in the real one's shape.
const MANIFEST_TOML: &str = r##"
version = 1

[[enforced_check]]
dimension = "Rust lints"
rule = "0 warnings"
checked_by = ["just lint"]
runs_at = "merge gate"

[[enforced_check]]
dimension = "F2.syncs"
rule = "≤ 2 per attempt"
checked_by = ["xtask counts"]
runs_at = "implementer done"

[[exception]]
id = "X1"
rules = ["F1.parses", "F1.file_opens"]
path = "F1"
reason = "3 parses"
owner = "Jean-Baptiste Manillier"
expires = "2027-01-30"
removed_by = "#1577"

[[row]]
id = "F1.parses"
path = "F1"
family = "B1"
unit = "pages"
metric = "parses per page"
tier = "telemetry"
runs_at = "counts_fast"
scaling = "marginal_slope"
contract = { max = 1, text = "≤ 1 (0 streaming)" }
today = { value = 3 }
tolerance = 0

[[row]]
id = "F1.file_opens"
path = "F1"
family = "B1"
unit = "pages"
metric = "files per page"
tier = "telemetry"
runs_at = "counts_fast"
scaling = "marginal_slope"
contract = { max = 2, text = "2" }
today = { not_run_yet = "#1583" }
tolerance = 0

[[row]]
id = "C3.commands"
path = "C3"
family = "B2"
unit = "attempts"
metric = "commands"
tier = "telemetry"
runs_at = "counts_fast"
scaling = "marginal_slope"
contract = { text = "no cap yet" }
today = { not_run_yet = "#1583" }
tolerance = 0

[[row]]
id = "coverage.project"
path = "meta"
family = "perf"
unit = "percent"
metric = "line coverage"
tier = "telemetry"
runs_at = "perf"
scaling = "marginal_slope"
direction = "must_not_fall"
contract = { text = "none: a ratchet" }
today = { value = 62.5 }
tolerance = 0.005
"##;

const TEST: &str = "#[test]\nfn it_holds() {\n    assert!(true);\n}\n";

/// A repository holding the register and `files`, committed: the merge base.
fn repository(files: &[(&str, &str)]) -> (Workspace, String) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(TESTING, REGISTER.as_bytes());
    workspace.write(MANIFEST, MANIFEST_TOML.as_bytes());
    workspace.write(PROTECTED_FILES, PROTECTED_FILES_TOML.as_bytes());
    for (path, contents) in files {
        workspace.write(path, contents.as_bytes());
    }
    let base = workspace.commit_all();
    (workspace, base)
}

/// Commits the work tree with `message` and runs the guard from `base`.
fn guard(workspace: &Workspace, base: &str, message: &str) -> Outcome {
    workspace.git(&["add", "--all"]);
    workspace.git(&[
        "commit",
        "--quiet",
        "--no-verify",
        "--allow-empty",
        "--message",
        message,
    ]);
    workspace.xtask(&["floor-guard", "--base", base, "--head", "HEAD"])
}

/// Writes `added` as a new file, the guard's plainest input.
fn adding(path: &str, added: &str) -> Outcome {
    let (workspace, base) = repository(&[]);
    workspace.write(path, added.as_bytes());
    guard(&workspace, &base, "feat: add it")
}

fn assert_clean(outcome: &Outcome) {
    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// Each form of a new suppression, stub, empty catch or skipped test: flagged,
/// and accepted by a trailer that names its file.
#[rstest]
#[case::rust_allow("a.rs", "#[allow(dead_code)]\nfn a() {}\n", "suppression")]
#[case::rust_inner_allow("a.rs", "#![allow(dead_code)]\n", "suppression")]
#[case::rust_expect_with_no_reason("a.rs", "#[expect(dead_code)]\nfn a() {}\n", "suppression")]
#[case::rust_expect_split_with_no_reason(
    "a.rs",
    "#[expect(\n    dead_code,\n    clippy::all\n)]\nfn a() {}\n",
    "suppression"
)]
#[case::rust_conditional_allow("a.rs", "#[cfg_attr(miri, allow(dead_code))]\n", "suppression")]
#[case::typescript_ignore("a.ts", "// @ts-ignore\nlet a = 1;\n", "suppression")]
#[case::typescript_nocheck("a.ts", "// @ts-nocheck\n", "suppression")]
#[case::expect_error_outside_a_test("src/a.ts", "// @ts-expect-error -- why\n", "suppression")]
#[case::expect_error_with_no_reason("tests/a.ts", "// @ts-expect-error\n", "suppression")]
#[case::eslint_disable("a.js", "/* eslint-disable no-console */\n", "suppression")]
#[case::oxlint_with_no_reason("a.ts", "// oxlint-disable-next-line no-console\n", "suppression")]
#[case::oxlint_with_no_rule("a.ts", "// oxlint-disable-next-line -- why\n", "suppression")]
#[case::oxlint_single_hyphen(
    "a.ts",
    "// oxlint-disable-next-line no-console - why\n",
    "suppression"
)]
#[case::oxlint_whole_file("a.ts", "/* oxlint-disable no-console -- why */\n", "suppression")]
#[case::oxlint_this_line(
    "a.ts",
    "a(); // oxlint-disable-line no-console -- why\n",
    "suppression"
)]
#[case::python_noqa("a.py", "import os  # noqa: F401\n", "suppression")]
#[case::python_type_ignore_bare("tests/a.py", "a = 1  # type: ignore\n", "suppression")]
#[case::python_type_ignore_outside_a_test(
    "src/a.py",
    "a = 1  # type: ignore[assignment]\n",
    "suppression"
)]
#[case::pyright_bare("a.py", "a = 1  # pyright: ignore\n", "suppression")]
#[case::shellcheck("a.sh", "# shellcheck disable=SC2086\n", "suppression")]
#[case::secret_scanner("a.py", "a = 1  # gitleaks:allow\n", "suppression")]
#[case::rust_todo("a.rs", "fn a() {\n    todo!()\n}\n", "stub")]
#[case::rust_unimplemented("a.rs", "fn a() {\n    unimplemented!(\"later\")\n}\n", "stub")]
#[case::rust_ignored_error(
    "a.rs",
    "match a() {\n    Err(_) => {}\n    Ok(_) => b(),\n}\n",
    "stub"
)]
#[case::typescript_throw("a.ts", "throw new Error(\"Not implemented\");\n", "stub")]
#[case::typescript_empty_catch("a.ts", "try { a(); } catch {}\n", "stub")]
#[case::typescript_empty_catch_named("a.ts", "try { a(); } catch (error) { }\n", "stub")]
#[case::typescript_empty_catch_split("a.ts", "try {\n  a();\n} catch (error) {\n}\n", "stub")]
#[case::typescript_empty_promise_catch("a.ts", "a().catch(() => {});\n", "stub")]
#[case::python_not_implemented("a.py", "def a():\n    raise NotImplementedError\n", "stub")]
#[case::python_empty_except("a.py", "try:\n    a()\nexcept ValueError:\n    pass\n", "stub")]
#[case::rust_bare_ignore("a.rs", "#[test]\n#[ignore]\nfn a() {}\n", "skipped-test")]
#[case::rust_other_ignore("a.rs", "#[test]\n#[ignore = \"flaky\"]\nfn a() {}\n", "skipped-test")]
#[case::rust_conditional_ignore("a.rs", "#[cfg_attr(miri, ignore = \"slow\")]\n", "skipped-test")]
#[case::typescript_skip("a.test.ts", "test.skip(\"a\", () => {});\n", "skipped-test")]
#[case::typescript_conditional_skip("a.test.ts", "test.skip(a, \"why\");\n", "skipped-test")]
#[case::typescript_xit("a.test.ts", "xit(\"a\", () => {});\n", "skipped-test")]
#[case::typescript_test_only("a.test.ts", "test.only(\"a\", () => {});\n", "skipped-test")]
#[case::typescript_describe_only("a.test.ts", "describe.only(\"a\", () => {});\n", "skipped-test")]
#[case::typescript_it_only("a.spec.ts", "it.only(\"a\", () => {});\n", "skipped-test")]
#[case::typescript_bench_only("a.bench.ts", "bench.only(\"a\", () => {});\n", "skipped-test")]
#[case::typescript_chained_only(
    "a.test.ts",
    "test.concurrent.only(\"a\", () => {});\n",
    "skipped-test"
)]
#[case::typescript_fit("a.test.ts", "fit(\"a\", () => {});\n", "skipped-test")]
#[case::typescript_ftest("a.test.ts", "ftest(\"a\", () => {});\n", "skipped-test")]
#[case::typescript_fdescribe("a.test.ts", "fdescribe(\"a\", () => {});\n", "skipped-test")]
#[case::python_skip("test_a.py", "@pytest.mark.skip(reason=\"later\")\n", "skipped-test")]
fn a_lowered_line_is_flagged_and_a_trailer_accepts_it(
    #[case] path: &str,
    #[case] added: &str,
    #[case] kind: &str,
) {
    let outcome = adding(path, added);

    assert_eq!(
        outcome.findings(),
        vec![finding(kind, path)],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);

    let (workspace, base) = repository(&[]);
    workspace.write(path, added.as_bytes());
    let accepted = guard(
        &workspace,
        &base,
        &format!("feat: add it\n\nQuality-change: {path}: the test needs it"),
    );
    assert_clean(&accepted);
}

/// The forms the Floor lists, and what only looks like a move.
#[rstest]
#[case::rust_expect(
    "a.rs",
    "#[expect(dead_code, reason = \"used by the macro\")]\nfn a() {}\n"
)]
#[case::rust_expect_split(
    "a.rs",
    "#![expect(\n    clippy::disallowed_methods,\n    reason = \"xtask is synchronous\"\n)]\n"
)]
#[case::child_test("a.rs", "#[test]\n#[ignore = \"run as a child by a::b\"]\nfn a() {}\n")]
#[case::doc_comment("a.rs", "/// An `#[ignore]`d test, or a `todo!()`.\nfn a() {}\n")]
#[case::line_comment("a.rs", "// #[allow(dead_code)] is banned.\nfn a() {}\n")]
#[case::string_in_rust("a.rs", "const A: &str = \"#[ignore]\";\n")]
#[case::type_test_expect_error("tests/a.ts", "// @ts-expect-error -- `set` takes no null\n")]
#[case::type_test_expect_error_colon("a.test.ts", "// @ts-expect-error: outside the catalog\n")]
#[case::sdk_type_test("src/a.test-d.ts", "// @ts-expect-error -- `set` takes no null\n")]
#[case::sdk_type_test_tsx("src/a.test-d.tsx", "// @ts-expect-error -- no child\n")]
#[case::oxlint_next_line("a.ts", "// oxlint-disable-next-line no-console -- it prints\n")]
#[case::oxlint_two_rules("a.ts", "// oxlint-disable-next-line a/b, c-d -- why\n")]
#[case::oxlint_in_jsx("a.tsx", "{/* oxlint-disable-next-line a/b -- why */}\n")]
#[case::python_type_ignore_code("tests/a.py", "a = 1  # type: ignore[assignment]\n")]
#[case::pyright_rule("a.py", "a = 1  # pyright: ignore[reportPrivateUsage]\n")]
#[case::catch_with_a_body("a.ts", "try { a(); } catch (error) { log(error); }\n")]
#[case::typescript_only_in_title("a.test.ts", "test(\"only\", () => {});\n")]
#[case::typescript_word_ending_in_fit("a.ts", "benefit(\"a\");\n")]
#[case::prose("a.md", "Never `#[allow(x)]`, `@ts-ignore` or `todo!()`.\n")]
#[case::vendored("vendor/w/a.rs", "#[allow(dead_code)]\nfn a() {\n    todo!()\n}\n")]
#[case::generated("sdks/x/generated/a.ts", "// @ts-nocheck\n")]
#[case::research("rnd/lab/a.py", "import os  # noqa\n")]
fn a_clean_line_passes(#[case] path: &str, #[case] added: &str) {
    assert_clean(&adding(path, added));
}

/// A line that was already there is not this change's: the guard is scoped to
/// the diff.
#[test]
fn an_existing_suppression_fails_nothing() {
    let (workspace, base) = repository(&[("a.rs", "#[allow(dead_code)]\nfn a() {}\n")]);
    workspace.append("a.rs", "fn b() {}\n");

    assert_clean(&guard(&workspace, &base, "feat: add it"));
}

/// A lowered line on a branch from an older merge base is still seen, and the
/// base's own later commits are not this change's.
#[test]
fn the_diff_starts_at_the_merge_base() {
    let (workspace, base) = repository(&[]);
    let branch = "change";
    workspace.git(&["checkout", "--quiet", "-b", branch]);
    workspace.write("a.rs", b"#[allow(dead_code)]\nfn a() {}\n");
    workspace.commit_all();
    workspace.git(&["checkout", "--quiet", &base]);
    workspace.write("b.rs", b"fn b() {\n    todo!()\n}\n");
    let moved_base = workspace.commit_all();
    workspace.git(&["checkout", "--quiet", branch]);

    let outcome = workspace.xtask(&["floor-guard", "--base", &moved_base, "--head", "HEAD"]);

    assert_eq!(outcome.findings(), vec![finding("suppression", "a.rs")]);
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::whole_file("tests/a.rs", TEST, None)]
#[case::one_test_of_two(
    "tests/a.rs",
    "#[test]\nfn stays() {}\n\n#[test]\nfn goes() {}\n",
    Some("#[test]\nfn stays() {}\n")
)]
#[case::renamed_with_no_replacement_named(
    "tests/a.rs",
    "#[test]\nfn old_name() {}\n",
    Some("#[test]\nfn new_name() {}\n")
)]
#[case::rstest_case(
    "tests/a.rs",
    "#[rstest]\n#[case::one(1)]\n#[case::two(2)]\nfn a(#[case] b: u8) {}\n",
    Some("#[rstest]\n#[case::one(1)]\nfn a(#[case] b: u8) {}\n")
)]
#[case::attribute_alone("tests/a.rs", TEST, Some("fn it_holds() {\n    assert!(true);\n}\n"))]
#[case::typescript(
    "a.test.ts",
    "test(\"a\", () => {});\ntest(\"b\", () => {});\n",
    Some("test(\"a\", () => {});\n")
)]
#[case::python(
    "test_a.py",
    "def test_a():\n    pass\n\ndef test_b():\n    pass\n",
    Some("def test_a():\n    pass\n")
)]
fn a_deleted_test_is_flagged_and_a_trailer_accepts_it(
    #[case] path: &str,
    #[case] before: &str,
    #[case] after: Option<&str>,
) {
    let run = |message: &str| {
        let (workspace, base) = repository(&[(path, before)]);
        match after {
            Some(contents) => workspace.write(path, contents.as_bytes()),
            None => workspace.remove(path),
        }
        guard(&workspace, &base, message)
    };

    let outcome = run("test: drop it");
    assert_eq!(
        outcome.findings(),
        vec![finding("deleted-test", path)],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);

    assert_clean(&run(&format!(
        "test: drop it\n\nQuality-change: {path}: replaced by the module's interface test"
    )));
}

/// A test that moved keeps its name; a file with no test deletes none.
#[rstest]
#[case::moved_to_another_file("tests/a.rs", TEST, None, Some(("tests/b.rs", TEST)))]
#[case::helper_deleted("tests/a.rs", "pub fn helper() {}\n", None, None)]
#[case::body_edited(
    "tests/a.rs",
    TEST,
    Some("#[test]\nfn it_holds() {\n    assert_eq!(1, 1);\n}\n"),
    None
)]
#[case::became_rstest(
    "tests/a.rs",
    TEST,
    Some("#[rstest]\nfn it_holds() {\n    assert!(true);\n}\n"),
    None
)]
#[case::case_kept_for_one_platform(
    "tests/a.rs",
    "#[rstest]\n#[case::one(1)]\nfn a(#[case] b: u8) {}\n",
    Some("#[rstest]\n#[cfg_attr(unix, case::one(1))]\nfn a(#[case] b: u8) {}\n"),
    None
)]
#[case::case_arguments_edited(
    "tests/a.rs",
    "#[rstest]\n#[case::one(1)]\nfn a(#[case] b: u8) {}\n",
    Some("#[rstest]\n#[case::one(2)]\nfn a(#[case] b: u8) {}\n"),
    None
)]
#[case::typescript_name_wrapped_to_its_own_line(
    "a.test.ts",
    "test(\"a\", async () => {});\n",
    Some("test(\n  \"a\",\n  { tags: [\"story:1-31\"] },\n  async () => {},\n);\n"),
    None
)]
fn a_kept_test_is_not_deleted(
    #[case] path: &str,
    #[case] before: &str,
    #[case] after: Option<&str>,
    #[case] other: Option<(&str, &str)>,
) {
    let (workspace, base) = repository(&[(path, before)]);
    match after {
        Some(contents) => workspace.write(path, contents.as_bytes()),
        None => workspace.remove(path),
    }
    if let Some((moved, contents)) = other {
        workspace.write(moved, contents.as_bytes());
    }

    assert_clean(&guard(&workspace, &base, "test: move it"));
}

/// Each way of weakening the register, against the register's own rules.
#[rstest]
#[case::contract_raised(
    MANIFEST,
    "contract = { max = 1, text = \"≤ 1 (0 streaming)\" }",
    "contract = { max = 2, text = \"≤ 2 (0 streaming)\" }",
    "row-weakened",
    "F1.parses"
)]
#[case::contract_detail_changed(
    MANIFEST,
    "contract = { max = 1, text = \"≤ 1 (0 streaming)\" }",
    "contract = { max = 1, text = \"≤ 1 (1 streaming)\" }",
    "row-weakened",
    "F1.parses"
)]
#[case::contract_lost_its_number(
    MANIFEST,
    "contract = { max = 2, text = \"2\" }",
    "contract = { text = \"no cap\" }",
    "row-weakened",
    "F1.file_opens"
)]
#[case::today_raised(
    MANIFEST,
    "today = { value = 3 }",
    "today = { value = 4 }",
    "row-weakened",
    "F1.parses"
)]
#[case::today_lost_its_number(
    MANIFEST,
    "today = { value = 3 }",
    "today = { note = \"later\" }",
    "row-weakened",
    "F1.parses"
)]
#[case::ratchet_lowered_where_it_must_not_fall(
    MANIFEST,
    "today = { value = 62.5 }",
    "today = { value = 60 }",
    "row-weakened",
    "coverage.project"
)]
#[case::direction_changed(
    MANIFEST,
    "direction = \"must_not_fall\"",
    "direction = \"must_not_grow\"",
    "row-weakened",
    "coverage.project"
)]
#[case::measured_row_removed(
    MANIFEST,
    "[[row]]\nid = \"F1.file_opens\"\npath = \"F1\"\nfamily = \"B1\"\nunit = \"pages\"\nmetric = \"files per page\"\ntier = \"telemetry\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = { max = 2, text = \"2\" }\ntoday = { not_run_yet = \"#1583\" }\ntolerance = 0\n",
    "",
    "row-weakened",
    "F1.file_opens"
)]
#[case::enforced_row_removed(
    MANIFEST,
    "[[enforced_check]]\ndimension = \"Rust lints\"\nrule = \"0 warnings\"\nchecked_by = [\"just lint\"]\nruns_at = \"merge gate\"\n",
    "",
    "row-weakened",
    "Rust lints"
)]
#[case::enforced_limit_raised(
    MANIFEST,
    "rule = \"≤ 2 per attempt\"",
    "rule = \"≤ 3 per attempt\"",
    "row-weakened",
    "F2.syncs"
)]
#[case::enforced_command_changed(
    MANIFEST,
    "checked_by = [\"xtask counts\"]",
    "checked_by = [\"true\"]",
    "row-weakened",
    "F2.syncs"
)]
#[case::enforced_moment_changed(
    MANIFEST,
    "runs_at = \"implementer done\"",
    "runs_at = \"never\"",
    "row-weakened",
    "F2.syncs"
)]
#[case::enforced_demoted(
    MANIFEST,
    "[[enforced_check]]\ndimension = \"F2.syncs\"\nrule = \"≤ 2 per attempt\"\nchecked_by = [\"xtask counts\"]\nruns_at = \"implementer done\"\n",
    "",
    "row-weakened",
    "F2.syncs"
)]
#[case::exception_extended(
    MANIFEST,
    "expires = \"2027-01-30\"",
    "expires = \"2027-06-30\"",
    "exception-weakened",
    "X1"
)]
#[case::exception_widened(
    MANIFEST,
    "rules = [\"F1.parses\", \"F1.file_opens\"]",
    "rules = [\"F1.parses\", \"F1.file_opens\", \"F2.syncs\"]",
    "exception-weakened",
    "X1"
)]
#[case::exception_added(
    MANIFEST,
    "removed_by = \"#1577\"\n",
    "removed_by = \"#1577\"\n\n[[exception]]\nid = \"X2\"\nrules = [\"F2.syncs\"]\npath = \"F2\"\nreason = \"gap\"\nowner = \"Owner\"\nexpires = \"2027-01-30\"\nremoved_by = \"#1577\"\n",
    "exception-added",
    "X2"
)]
#[case::floor_bullet_removed(
    TESTING,
    "- **No new suppression comment,** except these forms:\n",
    "",
    "row-weakened",
    "Floor"
)]
#[case::floor_form_added(
    TESTING,
    "  - Rust: `#[expect(lint, reason = \"…\")]`.\n",
    "  - Rust: `#[expect(lint, reason = \"…\")]`.\n  - Rust: `#[allow(lint)]`.\n",
    "row-weakened",
    "Floor"
)]
#[case::gate_files_narrowed(
    PROTECTED_FILES,
    "  \"gate/benches/\",\n",
    "",
    "gate-file-edited",
    PROTECTED_FILES
)]
#[case::recorded_changes_edited(
    TESTING,
    "- **A change the Floor would flag carries a commit trailer.**\n",
    "- **A change the Floor would flag needs nothing.**\n",
    "row-weakened",
    "Recorded changes"
)]
#[case::rules_edited(
    TESTING,
    "- **Tightening is silent; loosening is loud.**\n",
    "- **Tightening is silent; loosening is silent.**\n",
    "row-weakened",
    "Rules"
)]
fn a_weakened_register_is_flagged_and_a_trailer_accepts_it(
    #[case] file: &str,
    #[case] from: &str,
    #[case] to: &str,
    #[case] kind: &str,
    #[case] subject: &str,
) {
    let run = |message: &str| {
        let (workspace, base) = repository(&[]);
        workspace.edit(file, from, to);
        guard(&workspace, &base, message)
    };

    let outcome = run("docs: change the register");
    assert_eq!(
        outcome.findings(),
        vec![finding(kind, subject)],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);

    assert_clean(&run(&format!(
        "docs: change the register\n\nQuality-change: {subject}: the owner's decision"
    )));
}

/// Tightening is silent.
#[rstest]
#[case::contract_lowered(
    MANIFEST,
    "contract = { max = 1, text = \"≤ 1 (0 streaming)\" }",
    "contract = { max = 0, text = \"0\" }"
)]
#[case::contract_set_on_a_ratchet(
    MANIFEST,
    "contract = { text = \"no cap yet\" }",
    "contract = { max = 12, text = \"≤ 12\" }"
)]
#[case::today_lowered(MANIFEST, "today = { value = 3 }", "today = { value = 2 }")]
#[case::first_figure(
    MANIFEST,
    "contract = { max = 2, text = \"2\" }\ntoday = { not_run_yet = \"#1583\" }",
    "contract = { max = 2, text = \"2\" }\ntoday = { value = 2 }"
)]
#[case::figure_awaited_differently(
    MANIFEST,
    "contract = { text = \"no cap yet\" }\ntoday = { not_run_yet = \"#1583\" }",
    "contract = { text = \"no cap yet\" }\ntoday = { not_run_yet = \"#1577\" }"
)]
#[case::ratchet_raised_where_it_must_not_fall(
    MANIFEST,
    "today = { value = 62.5 }",
    "today = { value = 70, note = \"(the weekly job)\" }"
)]
#[case::row_added(
    MANIFEST,
    "id = \"C3.commands\"",
    "id = \"C4.new\"\npath = \"C4\"\nfamily = \"B2\"\nunit = \"navigations\"\nmetric = \"reads\"\ntier = \"telemetry\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = { max = 1 }\ntoday = { not_run_yet = \"#1583\" }\ntolerance = 0\n\n[[row]]\nid = \"C3.commands\""
)]
#[case::enforced_row_added(
    MANIFEST,
    "dimension = \"Rust lints\"",
    "dimension = \"Python lints\"\nrule = \"0 errors\"\nchecked_by = [\"uv run ruff\"]\nruns_at = \"merge gate\"\n\n[[enforced_check]]\ndimension = \"Rust lints\""
)]
#[case::enforced_limit_lowered(
    MANIFEST,
    "rule = \"≤ 2 per attempt\"",
    "rule = \"≤ 1 per attempt\""
)]
#[case::exception_removed(
    MANIFEST,
    "[[exception]]\nid = \"X1\"\nrules = [\"F1.parses\", \"F1.file_opens\"]\npath = \"F1\"\nreason = \"3 parses\"\nowner = \"Jean-Baptiste Manillier\"\nexpires = \"2027-01-30\"\nremoved_by = \"#1577\"\n",
    ""
)]
#[case::exception_shortened(MANIFEST, "expires = \"2027-01-30\"", "expires = \"2026-12-30\"")]
#[case::exception_narrowed(
    MANIFEST,
    "rules = [\"F1.parses\", \"F1.file_opens\"]",
    "rules = [\"F1.parses\"]"
)]
#[case::exception_reworded(MANIFEST, "reason = \"3 parses\"", "reason = \"3 parses, measured\"")]
#[case::prose_above_the_floor(TESTING, "this prose changes freely", "this prose changed")]
#[case::prose_past_the_register(TESTING, "Not the register.", "Still not the register.")]
fn a_tightened_register_is_silent(#[case] file: &str, #[case] from: &str, #[case] to: &str) {
    let (workspace, base) = repository(&[]);
    workspace.edit(file, from, to);

    assert_clean(&guard(&workspace, &base, "docs: tighten the register"));
}

/// A telemetry row promoted to `enforced` is silent.
#[test]
fn a_promoted_row_is_silent() {
    let (workspace, base) = repository(&[]);
    workspace.edit(
        MANIFEST,
        "id = \"F1.file_opens\"\npath = \"F1\"\nfamily = \"B1\"\nunit = \"pages\"\nmetric = \"files per page\"\ntier = \"telemetry\"",
        "id = \"F1.file_opens\"\npath = \"F1\"\nfamily = \"B1\"\nunit = \"pages\"\nmetric = \"files per page\"\ntier = \"enforced\"",
    );

    assert_clean(&guard(&workspace, &base, "docs: promote a row"));
}

/// The manifest with `F1.parses` promoted to `tier = "enforced"`, its Today `today`.
fn with_counted_work(manifest: &str, today: &str) -> String {
    manifest.replace(
        "id = \"F1.parses\"\npath = \"F1\"\nfamily = \"B1\"\nunit = \"pages\"\nmetric = \"parses per page\"\ntier = \"telemetry\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = { max = 1, text = \"≤ 1 (0 streaming)\" }\ntoday = { value = 3 }",
        &format!(
            "id = \"F1.parses\"\npath = \"F1\"\nfamily = \"B1\"\nunit = \"pages\"\nmetric = \"parses per page\"\ntier = \"enforced\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = {{ max = 1, text = \"≤ 1 (0 streaming)\" }}\ntoday = {{ value = {today} }}"
        ),
    )
}

/// A telemetry row promoted to `enforced` keeps its Contract and Today ratchet:
/// promoting is silent, lowering is silent, raising is loud.
#[rstest]
#[case::promoted_at_its_figure("3", &[])]
#[case::promoted_with_a_lower_figure("2", &[])]
#[case::promoted_with_a_higher_figure("4", &[("row-weakened", "F1.parses")])]
fn a_row_promoted_to_the_counted_work_keeps_its_ratchet(
    #[case] today: &str,
    #[case] expected: &[(&str, &str)],
) {
    let (workspace, base) = repository(&[]);
    workspace.write(MANIFEST, with_counted_work(MANIFEST_TOML, today).as_bytes());

    let outcome = guard(&workspace, &base, "docs: promote a row");

    let expected: Vec<_> = expected
        .iter()
        .map(|(kind, subject)| finding(kind, subject))
        .collect();
    assert_eq!(outcome.findings(), expected, "{}", outcome.stdout);
}

/// An enforced row of counted work that is removed, demoted or raised is loud.
#[rstest]
#[case::removed(
    "[[row]]\nid = \"F1.parses\"\npath = \"F1\"\nfamily = \"B1\"\nunit = \"pages\"\nmetric = \"parses per page\"\ntier = \"enforced\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = { max = 1, text = \"≤ 1 (0 streaming)\" }\ntoday = { value = 3 }\ntolerance = 0\n",
    ""
)]
#[case::demoted(
    "metric = \"parses per page\"\ntier = \"enforced\"",
    "metric = \"parses per page\"\ntier = \"telemetry\""
)]
#[case::raised("today = { value = 3 }", "today = { value = 4 }")]
fn an_enforced_row_of_counted_work_weakened_is_flagged(#[case] from: &str, #[case] to: &str) {
    let base_manifest = with_counted_work(MANIFEST_TOML, "3");
    let workspace = Workspace::from_fixture("empty");
    workspace.write(TESTING, REGISTER.as_bytes());
    workspace.write(MANIFEST, base_manifest.as_bytes());
    workspace.write(PROTECTED_FILES, PROTECTED_FILES_TOML.as_bytes());
    let base = workspace.commit_all();
    workspace.edit(MANIFEST, from, to);

    let outcome = guard(&workspace, &base, "docs: change the register");

    assert!(
        outcome
            .findings()
            .contains(&finding("row-weakened", "F1.parses")),
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::the_guard("gate/guard.rs", Some("fn loosened() {}\n"))]
#[case::a_benchmark("gate/benches/b1.rs", Some("fn smaller() {}\n"))]
#[case::the_guard_deleted("gate/guard.rs", None)]
fn an_edit_to_the_gates_own_files_is_flagged_and_a_trailer_accepts_it(
    #[case] path: &str,
    #[case] after: Option<&str>,
) {
    let run = |message: &str| {
        let (workspace, base) = repository(&[(path, "fn original() {}\n")]);
        match after {
            Some(contents) => workspace.write(path, contents.as_bytes()),
            None => workspace.remove(path),
        }
        guard(&workspace, &base, message)
    };

    let outcome = run("fix: change the gate");
    assert_eq!(
        outcome.findings(),
        vec![finding("gate-file-edited", path)],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);

    assert_clean(&run(&format!(
        "fix: change the gate\n\nQuality-change: {path}: the spec extends its fixture"
    )));
}

/// A new file of the gate adds to the bar, and a file the list does not name
/// is nobody's gate.
#[rstest]
#[case::a_new_benchmark("gate/benches/b2.rs")]
#[case::another_file("gatekeeper/guard.rs")]
fn a_new_gate_file_or_another_file_is_silent(#[case] path: &str) {
    let (workspace, base) = repository(&[("gatekeeper/guard.rs", "fn original() {}\n")]);
    workspace.write(path, b"fn added() {}\n");

    assert_clean(&guard(&workspace, &base, "feat: extend the gate"));
}

/// The workspace's own Floor bullet on the gate's own files names what
/// `just counts` measures with: the harnesses, whose every family
/// `xtask counts`' own test holds, and the readers of Callgrind's counts and
/// of SQLite's syncs and opens they share.
#[rstest]
#[case::the_b1_harness("crates/foxhound/goodfetch-foxhound/examples/counts.rs")]
#[case::the_b3_harness_support("crates/goodfetch-engine/examples/support/charge_counts.rs")]
#[case::the_callgrind_reader("crates/goodfetch-test-support/src/callgrind.rs")]
#[case::the_callgrind_readers_folder("crates/goodfetch-test-support/src/callgrind/at_once.rs")]
#[case::the_counting_vfs("crates/goodfetch-test-support/src/counting_vfs.rs")]
#[case::the_counting_vfs_folder("crates/goodfetch-test-support/src/counting_vfs/tests.rs")]
#[case::the_protected_files_manifest("ci/protected-files.toml")]
fn the_workspaces_floor_holds_what_the_counts_measure_with(#[case] path: &str) {
    let run = |message: &str| {
        let workspace = Workspace::from_fixture("empty");
        workspace.write(TESTING, REGISTER.as_bytes());
        workspace.write(MANIFEST, MANIFEST_TOML.as_bytes());
        workspace.write(
            PROTECTED_FILES,
            include_str!("../../../ci/protected-files.toml").as_bytes(),
        );
        if path != PROTECTED_FILES {
            workspace.write(path, b"fn original() {}\n");
        }
        let base = workspace.commit_all();
        if path == PROTECTED_FILES {
            workspace.append(path, "\n# comment edit\n");
        } else {
            workspace.write(path, b"fn loosened() {}\n");
        }
        guard(&workspace, &base, message)
    };

    let outcome = run("fix: change a harness");
    assert_eq!(
        outcome.findings(),
        vec![finding("gate-file-edited", path)],
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);

    assert_clean(&run(&format!(
        "fix: change a harness\n\nQuality-change: {path}: the family counts one more cell"
    )));
}

/// The list the guard obeys is the merge base's, so a change cannot free a file
/// by taking it off `ci/protected-files.toml`; both the manifest edit and the
/// freed file edit are flagged.
#[test]
fn the_merge_bases_list_of_gate_files_decides() {
    let (workspace, base) = repository(&[("gate/guard.rs", "fn original() {}\n")]);
    workspace.edit(PROTECTED_FILES, "  \"gate/guard.rs\",\n", "");
    workspace.write("gate/guard.rs", b"fn loosened() {}\n");

    let outcome = guard(&workspace, &base, "fix: free it");

    assert_eq!(
        outcome.findings(),
        vec![
            finding("gate-file-edited", PROTECTED_FILES),
            finding("gate-file-edited", "gate/guard.rs"),
        ],
        "{}",
        outcome.stdout
    );
}

/// A trailer names what it accepts: not another file, and not without a reason.
#[rstest]
#[case::another_file("Quality-change: b.rs: the test needs it", &[("suppression", "a.rs")])]
#[case::no_reason(
    "Quality-change: a.rs:",
    &[("invalid-trailer", "a.rs:"), ("suppression", "a.rs")]
)]
#[case::no_subject(
    "Quality-change: a.rs",
    &[("invalid-trailer", "a.rs"), ("suppression", "a.rs")]
)]
fn a_trailer_accepts_only_what_it_names(#[case] trailer: &str, #[case] expected: &[(&str, &str)]) {
    let (workspace, base) = repository(&[]);
    workspace.write("a.rs", b"#[allow(dead_code)]\nfn a() {}\n");

    let outcome = guard(&workspace, &base, &format!("feat: add it\n\n{trailer}"));

    let expected: Vec<_> = expected
        .iter()
        .map(|(kind, subject)| finding(kind, subject))
        .collect();
    assert_eq!(outcome.findings(), expected, "{}", outcome.stdout);
    assert_eq!(outcome.code, 1);
}

/// A trailer on any commit of the change counts, and what it accepted is still
/// said, so a review can check each one.
#[test]
fn a_trailer_on_an_earlier_commit_counts_and_is_reported() {
    let (workspace, base) = repository(&[]);
    workspace.write("a.rs", b"#[allow(dead_code)]\nfn a() {}\n");
    guard(
        &workspace,
        &base,
        "feat: add it\n\nQuality-change: a.rs: the macro needs it",
    );
    workspace.append("a.rs", "fn b() {}\n");

    let outcome = guard(&workspace, &base, "feat: add more");

    assert_clean(&outcome);
    assert_eq!(outcome.notes(), vec![finding("quality-change", "a.rs")]);
}

/// A commit outside the change names nothing.
#[test]
fn a_trailer_from_before_the_merge_base_does_not_count() {
    let (workspace, _) = repository(&[]);
    guard(
        &workspace,
        "HEAD",
        "feat: earlier\n\nQuality-change: a.rs: long ago",
    );
    let base = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.write("a.rs", b"#[allow(dead_code)]\nfn a() {}\n");

    let outcome = guard(&workspace, &base, "feat: add it");

    assert_eq!(outcome.findings(), vec![finding("suppression", "a.rs")]);
}

/// A guard that could not run never reads as clean: exit 2 and no verdict.
#[rstest]
#[case::register_gone(TESTING, "## Quality register", "## Something else")]
#[case::malformed_manifest(MANIFEST, "version = 1", "version = \"one\"")]
#[case::unknown_manifest_field(MANIFEST, "version = 1", "version = 1\nunknown = true")]
fn an_unreadable_register_is_an_error(#[case] file: &str, #[case] from: &str, #[case] to: &str) {
    let (workspace, base) = repository(&[]);
    workspace.edit(file, from, to);

    let outcome = guard(&workspace, &base, "docs: break it");

    assert_eq!(outcome.code, 2, "{}", outcome.stdout);
    assert!(outcome.stderr.starts_with("error:"), "{}", outcome.stderr);
}

#[test]
fn an_unknown_base_is_an_error() {
    let (workspace, _) = repository(&[]);

    let outcome = workspace.xtask(&["floor-guard", "--base", "no-such-commit", "--head", "HEAD"]);

    assert_eq!(outcome.code, 2, "{}", outcome.stdout);
}

/// A merge base from before the register has nothing to weaken, and no list of
/// gate files: this is how the guard's own pull request crosses it.
#[test]
fn a_merge_base_with_no_register_weakens_nothing() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(TESTING, b"# Testing\n");
    let base = workspace.commit_all();
    workspace.write(TESTING, REGISTER.as_bytes());
    workspace.write(MANIFEST, MANIFEST_TOML.as_bytes());
    workspace.write(PROTECTED_FILES, PROTECTED_FILES_TOML.as_bytes());

    assert_clean(&guard(&workspace, &base, "docs: add the register"));
}

/// The repository's own register reads, so a reshaped manifest fails here
/// and not at the next merge.
#[test]
fn the_real_register_reads() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(TESTING, include_str!("../../../TESTING.md").as_bytes());
    workspace.write(
        MANIFEST,
        include_str!("../../../ci/quality-register.toml").as_bytes(),
    );
    workspace.write(
        PROTECTED_FILES,
        include_str!("../../../ci/protected-files.toml").as_bytes(),
    );
    let base = workspace.commit_all();
    workspace.append(TESTING, "\nA line past the register.\n");

    assert_clean(&guard(&workspace, &base, "docs: add a line"));
}

const KNOWN_FAILURES: &str = "ci/known-failures.toml";

const ONE_KNOWN_FAILURE: &str = r##"
[[failure]]
runner = "nextest"
id = "goodfetch-engine::it dispatch::slow_path"
issue = "#4201"
recorded_at = "2026-11-30"
reason = "Captured in D9 diagnostic baseline."
"##;

const TWO_KNOWN_FAILURES: &str = r##"
[[failure]]
runner = "nextest"
id = "goodfetch-engine::it dispatch::slow_path"
issue = "#4201"
recorded_at = "2026-11-30"
reason = "Captured in D9 diagnostic baseline."

[[failure]]
runner = "vitest"
id = "sdks/ts/collie/src/client.test.ts::reconnect"
issue = "#4202"
recorded_at = "2026-11-30"
reason = "Captured in D9 diagnostic baseline."
"##;

/// Known-failure ratchet (spec #4185, issue 4199): adding an entry without an
/// explicit `Quality-change: ci/known-failures.toml: <reason>` trailer fails.
#[test]
fn unauthorized_known_failure_addition_fails_floor_guard() {
    let (workspace, base) = repository(&[(KNOWN_FAILURES, ONE_KNOWN_FAILURE)]);
    workspace.write(KNOWN_FAILURES, TWO_KNOWN_FAILURES.as_bytes());

    let outcome = guard(&workspace, &base, "test: add a known failure");

    assert_eq!(outcome.code, 1, "{}", outcome.stdout);
    assert_eq!(
        outcome.findings(),
        vec![finding("known-failure-added", KNOWN_FAILURES)]
    );
}

/// An owner-authorized baseline addition accompanied by the `Quality-change`
/// trailer passes `floor-guard` with a note.
#[test]
fn authorized_known_failure_addition_passes_with_quality_change_trailer() {
    let (workspace, base) = repository(&[(KNOWN_FAILURES, ONE_KNOWN_FAILURE)]);
    workspace.write(KNOWN_FAILURES, TWO_KNOWN_FAILURES.as_bytes());

    let outcome = guard(
        &workspace,
        &base,
        "chore(ci): record D9 diagnostic baseline\n\nQuality-change: ci/known-failures.toml: owner-authorized D9 diagnostic baseline",
    );

    assert_eq!(outcome.code, 0, "{}{}", outcome.stdout, outcome.stderr);
    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(
        outcome.notes(),
        vec![finding("quality-change", KNOWN_FAILURES)]
    );
}

/// Removing an entry from `ci/known-failures.toml` tightens the ratchet and
/// passes freely without any trailer.
#[test]
fn removing_known_failure_passes_floor_guard_without_trailer() {
    let (workspace, base) = repository(&[(KNOWN_FAILURES, TWO_KNOWN_FAILURES)]);
    workspace.write(KNOWN_FAILURES, ONE_KNOWN_FAILURE.as_bytes());

    assert_clean(&guard(&workspace, &base, "fix: resolve tracked failure"));
}

/// Malformed or unlinked entries in `ci/known-failures.toml` fail `floor-guard`
/// unconditionally, even when a `Quality-change` trailer is present.
#[test]
fn malformed_known_failure_entry_fails_even_with_trailer() {
    let (workspace, base) = repository(&[(KNOWN_FAILURES, "")]);
    workspace.write(
        KNOWN_FAILURES,
        br#"
[[failure]]
runner = "nextest"
id = "crate::broken"
issue = "TBD"
recorded_at = "2026-11-30"
reason = "missing real issue"
"#,
    );

    let outcome = guard(
        &workspace,
        &base,
        "chore(ci): bad entry\n\nQuality-change: ci/known-failures.toml: trying to bypass validation",
    );

    assert_eq!(outcome.code, 1, "{}", outcome.stdout);
    assert_eq!(
        outcome.findings(),
        vec![finding("known-failures-invalid", KNOWN_FAILURES)]
    );
}

const QUARANTINE: &str = "quarantine.toml";

const ONE_QUARANTINE_ENTRY: &str = r#"
[[test]]
runner = "nextest"
id = "goodfetch-engine::it dispatch::slow_path"
issue = 4201
date = 2026-12-01
"#;

const TWO_QUARANTINE_ENTRIES: &str = r#"
[[test]]
runner = "nextest"
id = "goodfetch-engine::it dispatch::slow_path"
issue = 4201
date = 2026-12-01

[[test]]
runner = "vitest"
id = "client > reconnects after drop"
issue = 4202
date = 2026-12-02
"#;

const EDITED_QUARANTINE_ENTRY: &str = r#"
[[test]]
runner = "nextest"
id = "goodfetch-engine::it dispatch::slow_path"
issue = 4299
date = 2026-12-05
"#;

fn workspace_with_real_floor_bullet(files: &[(&str, &str)]) -> (Workspace, String) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(TESTING, REGISTER.as_bytes());
    workspace.write(MANIFEST, MANIFEST_TOML.as_bytes());
    workspace.write(
        PROTECTED_FILES,
        include_str!("../../../ci/protected-files.toml").as_bytes(),
    );
    for (path, contents) in files {
        workspace.write(path, contents.as_bytes());
    }
    let base = workspace.commit_all();
    (workspace, base)
}

/// Control #9 (#4531) & OD-06/BUG-11: `ci/protected-files.toml` guards nested
/// harness scripts/modules, lint/hook control-plane files, gate helper modules,
/// refreshed integration-test paths, and root-level runner configuration files,
/// rejecting edits without a `Quality-change` trailer and accepting matching
/// trailers.
#[rstest]
#[case::nested_t3_run_script("ci/t3-run.sh")]
#[case::nested_merge_pr_script("ci/merge-pr.sh")]
#[case::nested_lint_script("ci/lint.sh")]
#[case::nested_gate_build_env("ci/gate-build-env.sh")]
#[case::nested_gate_plan("ci/gate-plan.sh")]
#[case::nested_gate_records("ci/gate-records.sh")]
#[case::nested_just_recipe("ci/just/test.just")]
#[case::nested_gate_module("xtask/src/gate/dag.rs")]
#[case::nested_gate_key_module("xtask/src/gate_key.rs")]
#[case::nested_gate_narrowed_module("xtask/src/gate_narrowed.rs")]
#[case::nested_lint_module("xtask/src/lint.rs")]
#[case::nested_lint_table_module("xtask/src/lint/table.rs")]
#[case::nested_stress_module("xtask/src/stress.rs")]
#[case::nested_quarantine_module("xtask/src/quarantine.rs")]
#[case::nested_perf_module("xtask/src/perf/measure.rs")]
#[case::nested_nextest_config(".config/nextest.toml")]
#[case::nested_pre_commit_hook(".githooks/pre-commit")]
#[case::nested_pre_push_hook(".githooks/pre-push")]
#[case::refreshed_floor_guard_it("xtask/tests/it_gate/floor_guard.rs")]
#[case::refreshed_register_it("xtask/tests/it_gate/register.rs")]
#[case::refreshed_counts_it("xtask/tests/it_gate/counts.rs")]
#[case::root_playwright_config("playwright.config.ts")]
#[case::root_vitest_config("vitest.config.ts")]
fn control_9_guards_expanded_nested_and_root_gate_files(#[case] path: &str) {
    let run = |message: &str| {
        let (workspace, base) = workspace_with_real_floor_bullet(&[(path, "original\n")]);
        workspace.write(path, b"edited\n");
        guard(&workspace, &base, message)
    };

    let rejected = run("fix: edit gate file without trailer");
    assert_eq!(
        rejected.findings(),
        vec![finding("gate-file-edited", path)],
        "{}",
        rejected.stdout
    );
    assert_eq!(rejected.code, 1);

    let accepted = run(&format!(
        "fix: edit gate file with trailer\n\nQuality-change: {path}: owner-approved harness change"
    ));
    assert_clean(&accepted);
    assert_eq!(accepted.notes(), vec![finding("quality-change", path)]);
}

/// Prose backticks and non-gate helpers removed from `ci/protected-files.toml`
/// (`ci/quality-register.toml`, `xtask/src/git.rs`, `xtask/src/markdown.rs`,
/// `crates/*/benches/`) are not flagged as `gate-file-edited`.
#[rstest]
#[case::prose_command("xtask counts")]
#[case::prose_trailer("Quality-change")]
#[case::xtask_git_helper("xtask/src/git.rs")]
#[case::xtask_markdown_helper("xtask/src/markdown.rs")]
#[case::bench_file("crates/goodfetch-engine/benches/sample.rs")]
fn prose_backticks_before_colon_are_not_parsed_as_gate_files(#[case] path: &str) {
    let (workspace, base) = workspace_with_real_floor_bullet(&[(path, "original\n")]);
    workspace.write(path, b"edited\n");

    assert_clean(&guard(&workspace, &base, "chore: edit non-gate file"));
}

/// Completeness check for `ci/protected-files.toml` (OD-06 / BUG-11): every
/// listed path exists on disk with matching file/directory kind, all required
/// control-plane files are present, and retired non-gate helpers are absent.
#[test]
fn protected_files_manifest_is_complete_and_every_listed_path_exists() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let manifest_text = std::fs::read_to_string(root.join(PROTECTED_FILES)).unwrap();
    let parsed: toml::Value = toml::from_str(&manifest_text).unwrap();
    let paths: Vec<&str> = parsed["paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert_ne!(paths, Vec::<&str>::new());

    for path in &paths {
        let full = root.join(path);
        if path.ends_with('/') {
            assert!(full.is_dir(), "protected directory missing on disk: {path}");
        } else {
            assert!(full.is_file(), "protected file missing on disk: {path}");
        }
    }

    for required in [
        "ci/protected-files.toml",
        "ci/lint.sh",
        "xtask/src/lint.rs",
        "xtask/src/lint/table.rs",
        "ci/gate-build-env.sh",
        "ci/gate-plan.sh",
        "ci/gate-records.sh",
        "xtask/src/gate_key.rs",
        "xtask/src/gate_narrowed.rs",
        ".githooks/pre-commit",
        ".githooks/pre-push",
    ] {
        assert!(
            paths.contains(&required),
            "required control-plane file missing from {PROTECTED_FILES}: {required}"
        );
    }

    for excluded in [
        "ci/copies.json",
        "ci/quality-register.toml",
        "ci/deslop-please.sh",
        "ci/deslop-please.allow",
        "xtask/src/git.rs",
        "xtask/src/markdown.rs",
        "crates/goodfetch-collie/benches/",
        "crates/foxhound/goodfetch-foxhound/benches/",
        "crates/goodfetch-page/benches/",
        "crates/goodfetch-engine/benches/",
    ] {
        assert!(
            !paths.contains(&excluded),
            "retired/non-gate path must not appear in {PROTECTED_FILES}: {excluded}"
        );
    }
}

/// Fail-closed invariant (BUG-11): removing or emptying `ci/protected-files.toml`
/// at `head`, or removing the legacy gate-files bullet on a pre-manifest merge
/// base, exits 2 (never 0).
#[test]
fn floor_guard_fails_closed_on_missing_or_empty_protected_files_manifest() {
    // Missing at head -> exit 2
    let (workspace, base) = repository(&[]);
    workspace.remove(PROTECTED_FILES);
    let outcome = guard(&workspace, &base, "fix: remove manifest");
    assert_eq!(outcome.code, 2, "{}{}", outcome.stdout, outcome.stderr);

    // Empty paths at head -> exit 2
    let (workspace, base) = repository(&[]);
    workspace.write(PROTECTED_FILES, b"version = 1\npaths = []\n");
    let outcome = guard(&workspace, &base, "fix: empty manifest");
    assert_eq!(outcome.code, 2, "{}{}", outcome.stdout, outcome.stderr);

    // Transition merge base with legacy TESTING.md missing the gate-files bullet -> exit 2
    let workspace = Workspace::from_fixture("empty");
    let broken_legacy = REGISTER.replace(
        "- **No edit to the gate's own files** (its benchmarks, the floor guard) without a `Quality-change` trailer. The single typed list lives in [`ci/protected-files.toml`](ci/protected-files.toml).\n",
        "",
    );
    workspace.write(TESTING, broken_legacy.as_bytes());
    workspace.write(MANIFEST, MANIFEST_TOML.as_bytes());
    let base = workspace.commit_all();
    workspace.write(PROTECTED_FILES, PROTECTED_FILES_TOML.as_bytes());
    let outcome = guard(&workspace, &base, "chore: add manifest");
    assert_eq!(outcome.code, 2, "{}{}", outcome.stdout, outcome.stderr);
}

/// Module/directory prefix trailers and typed bulk-deletion manifests accept
/// `deleted-test` findings while never waiving `gate-file-edited` or
/// `suppression` findings.
#[test]
fn deleted_test_prefix_and_bulk_manifest_trailers_are_scoped_to_deleted_tests() {
    // Directory prefix trailer accepts deleted-test on `tests/legacy/a.rs`.
    let (workspace, base) = repository(&[("tests/legacy/a.rs", TEST)]);
    workspace.write("tests/legacy/a.rs", b"fn helper() {}\n");
    let accepted = guard(
        &workspace,
        &base,
        "refactor: retire legacy suite\n\nQuality-change: tests/legacy/*: replaced by new integration harness",
    );
    assert_clean(&accepted);
    assert_eq!(
        accepted.notes(),
        vec![finding("quality-change", "tests/legacy/a.rs")]
    );

    // Same directory prefix trailer must NOT accept a suppression or gate-file edit.
    let (workspace, base) = repository(&[("gate/benches/b1.rs", "fn a() {}\n")]);
    workspace.write("gate/benches/b1.rs", b"#[allow(dead_code)]\nfn a() {}\n");
    let refused = guard(
        &workspace,
        &base,
        "fix: try wildcard on gate file\n\nQuality-change: gate/benches/*: attempt blanket waiver",
    );
    assert_eq!(refused.code, 1, "{}", refused.stdout);
    assert!(
        refused
            .findings()
            .contains(&finding("gate-file-edited", "gate/benches/b1.rs")),
        "{}",
        refused.stdout
    );
    assert!(
        refused
            .findings()
            .contains(&finding("suppression", "gate/benches/b1.rs")),
        "{}",
        refused.stdout
    );

    // Typed bulk-deletion manifest committed at head accepts listed deleted tests.
    let (workspace, base) = repository(&[("tests/bulk_a.rs", TEST), ("tests/bulk_b.rs", TEST)]);
    workspace.write("tests/bulk_a.rs", b"fn a() {}\n");
    workspace.write("tests/bulk_b.rs", b"fn b() {}\n");
    workspace.write(
        "ci/deleted-tests.toml",
        b"version = 1\nreason = \"consolidated\"\ndeleted = [\"tests/bulk_a.rs\", \"tests/bulk_b.rs\"]\n",
    );
    let accepted = guard(
        &workspace,
        &base,
        "refactor: bulk retire\n\nQuality-change: manifest:ci/deleted-tests.toml: consolidated into unified suite",
    );
    assert_clean(&accepted);

    // Missing manifest fails closed with invalid-trailer + deleted-test.
    let (workspace, base) = repository(&[("tests/bulk_a.rs", TEST)]);
    workspace.write("tests/bulk_a.rs", b"fn a() {}\n");
    let refused = guard(
        &workspace,
        &base,
        "refactor: bad manifest\n\nQuality-change: manifest:ci/no-such.toml: missing",
    );
    assert_eq!(refused.code, 1, "{}", refused.stdout);
    assert!(
        refused
            .findings()
            .iter()
            .any(|f| f.kind == "invalid-trailer"),
        "{}",
        refused.stdout
    );
    assert!(
        refused
            .findings()
            .contains(&finding("deleted-test", "tests/bulk_a.rs")),
        "{}",
        refused.stdout
    );
}

/// Merge-base non-growth ratchet for `ci/copies.json`: pure shrinks (removals
/// or count decreases) pass silently without a `Quality-change` trailer, while
/// additions or count increases require `Quality-change: ci/copies.json: ...`
/// and malformed/deleted baselines fail unconditionally.
#[test]
fn copies_baseline_shrink_is_silent_while_growth_and_malformed_json_are_flagged() {
    let base_json = r#"{"version": 1, "fingerprints": {"aaaa": 2, "bbbb": 1}}"#;
    let shrunk_json = r#"{"version": 1, "fingerprints": {"aaaa": 1}}"#;
    let grown_new_key = r#"{"version": 1, "fingerprints": {"aaaa": 2, "bbbb": 1, "cccc": 1}}"#;
    let grown_count = r#"{"version": 1, "fingerprints": {"aaaa": 3, "bbbb": 1}}"#;

    // 1. Pure shrink (removed key + decremented count) passes with NO trailer.
    let (workspace, base) = workspace_with_real_floor_bullet(&[("ci/copies.json", base_json)]);
    workspace.write("ci/copies.json", shrunk_json.as_bytes());
    assert_clean(&guard(
        &workspace,
        &base,
        "refactor: shrink copies baseline",
    ));

    // 2. Adding a new fingerprint fails without a trailer and passes with one.
    for grown in [grown_new_key, grown_count] {
        let (workspace, base) = workspace_with_real_floor_bullet(&[("ci/copies.json", base_json)]);
        workspace.write("ci/copies.json", grown.as_bytes());
        let rejected = guard(&workspace, &base, "feat: add duplicate");
        assert_eq!(rejected.code, 1, "{}", rejected.stdout);
        assert_eq!(
            rejected.findings(),
            vec![finding("copies-baseline-grown", "ci/copies.json")],
            "{}",
            rejected.stdout
        );

        let (workspace, base) = workspace_with_real_floor_bullet(&[("ci/copies.json", base_json)]);
        workspace.write("ci/copies.json", grown.as_bytes());
        let accepted = guard(
            &workspace,
            &base,
            "feat: approved copy\n\nQuality-change: ci/copies.json: temporary baseline during migration",
        );
        assert_clean(&accepted);
        assert_eq!(
            accepted.notes(),
            vec![finding("quality-change", "ci/copies.json")]
        );
    }

    // 3. Malformed JSON fails unconditionally even with a trailer.
    let (workspace, base) = workspace_with_real_floor_bullet(&[("ci/copies.json", base_json)]);
    workspace.write("ci/copies.json", b"{ not json");
    let invalid = guard(
        &workspace,
        &base,
        "fix: corrupt baseline\n\nQuality-change: ci/copies.json: attempt bypass",
    );
    assert_eq!(invalid.code, 1, "{}", invalid.stdout);
    assert_eq!(
        invalid.findings(),
        vec![finding("copies-baseline-invalid", "ci/copies.json")],
        "{}",
        invalid.stdout
    );
}

/// Quarantine monotonic-ratchet Floor rule (#4531): adding or editing an entry
/// in `quarantine.toml` without a `Quality-change: quarantine.toml: ...`
/// trailer is rejected, and a matching trailer accepts it.
#[rstest]
#[case::addition(ONE_QUARANTINE_ENTRY, TWO_QUARANTINE_ENTRIES, "quarantine-entry-added")]
#[case::edit(
    ONE_QUARANTINE_ENTRY,
    EDITED_QUARANTINE_ENTRY,
    "quarantine-entry-modified"
)]
fn quarantine_addition_or_edit_requires_quality_change_trailer(
    #[case] before: &str,
    #[case] after: &str,
    #[case] expected_kind: &str,
) {
    let (workspace, base) = workspace_with_real_floor_bullet(&[(QUARANTINE, before)]);
    workspace.write(QUARANTINE, after.as_bytes());
    let rejected = guard(&workspace, &base, "test: change quarantine entry");
    assert_eq!(rejected.code, 1, "{}", rejected.stdout);
    assert_eq!(
        rejected.findings(),
        vec![finding(expected_kind, QUARANTINE)]
    );

    let (workspace, base) = workspace_with_real_floor_bullet(&[(QUARANTINE, before)]);
    workspace.write(QUARANTINE, after.as_bytes());
    let accepted = guard(
        &workspace,
        &base,
        "test: change quarantine entry\n\nQuality-change: quarantine.toml: quarantine tracked flaky test",
    );
    assert_clean(&accepted);
    assert_eq!(
        accepted.notes(),
        vec![finding("quality-change", QUARANTINE)]
    );
}

/// Removing a fixed flaky test from `quarantine.toml` tightens the ratchet and
/// passes freely without any trailer, even under the workspace's real Floor
/// gate-files bullet.
#[test]
fn removing_quarantine_entry_passes_floor_guard_without_trailer() {
    let (workspace, base) =
        workspace_with_real_floor_bullet(&[(QUARANTINE, TWO_QUARANTINE_ENTRIES)]);
    workspace.write(QUARANTINE, ONE_QUARANTINE_ENTRY.as_bytes());

    assert_clean(&guard(&workspace, &base, "fix: deflake quarantined test"));
}

/// Malformed, unlinked, or duplicate entries in `quarantine.toml` fail
/// `floor-guard` unconditionally, even when a `Quality-change` trailer is
/// present.
#[rstest]
#[case::unlinked_issue_string(
    r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::broken"
issue = "TBD"
date = 2026-12-01
"#
)]
#[case::zero_issue(
    r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::broken"
issue = 0
date = 2026-12-01
"#
)]
#[case::missing_issue(
    r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::broken"
date = 2026-12-01
"#
)]
#[case::date_with_time(
    r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::broken"
issue = 4201
date = 2026-12-01T12:00:00Z
"#
)]
#[case::unknown_field(
    r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::broken"
issue = 4201
date = 2026-12-01
reason = "unknown field"
"#
)]
#[case::duplicate_runner_and_id(
    r#"
[[test]]
runner = "nextest"
id = "crate::bin tests::dup"
issue = 4201
date = 2026-12-01

[[test]]
runner = "nextest"
id = "crate::bin tests::dup"
issue = 4202
date = 2026-12-02
"#
)]
fn malformed_quarantine_entry_fails_even_with_trailer(#[case] bad: &str) {
    let (workspace, base) = workspace_with_real_floor_bullet(&[(QUARANTINE, "")]);
    workspace.write(QUARANTINE, bad.as_bytes());

    let outcome = guard(
        &workspace,
        &base,
        "chore(ci): bad quarantine\n\nQuality-change: quarantine.toml: attempting bypass",
    );

    assert_eq!(outcome.code, 1, "{}", outcome.stdout);
    assert_eq!(
        outcome.findings(),
        vec![finding("quarantine-invalid", QUARANTINE)]
    );
}

const DEBT_RATCHETS: &str = "ci/debt-ratchets.toml";

const DEBT_RATCHETS_BASE_TOML: &str = r"
version = 1

[blanket_disallowed_expects]
goodfetch-crawl = 2
goodfetch-engine = 10

[size_header_files]
goodfetch-crawl = 1
goodfetch-page = 4

[non_module_cfg_test_items]
goodfetch-page = 3
";

/// Pure shrinks in `ci/debt-ratchets.toml` (`[DOC-03]`: lowering a crate's
/// ceiling or removing a crate whose debt reached 0) pass silently without a
/// `Quality-change` trailer even while `ci/protected-files.toml` lists the
/// manifest.
#[test]
fn debt_ratchets_shrink_is_silent() {
    let shrunk_toml = r"
version = 1

[blanket_disallowed_expects]
goodfetch-crawl = 2
goodfetch-engine = 8

[size_header_files]
goodfetch-page = 4

[non_module_cfg_test_items]
goodfetch-page = 2
";

    let (workspace, base) =
        workspace_with_real_floor_bullet(&[(DEBT_RATCHETS, DEBT_RATCHETS_BASE_TOML)]);
    workspace.write(DEBT_RATCHETS, shrunk_toml.as_bytes());
    assert_clean(&guard(
        &workspace,
        &base,
        "refactor: shrink debt ratchets after removing waivers",
    ));
}

/// Adding a crate or raising a ceiling in any section of `ci/debt-ratchets.toml`
/// fails without a trailer and passes with
/// `Quality-change: ci/debt-ratchets.toml: <reason>`.
#[rstest]
#[case::raised_blanket(
    r"
version = 1

[blanket_disallowed_expects]
goodfetch-crawl = 2
goodfetch-engine = 11

[size_header_files]
goodfetch-crawl = 1
goodfetch-page = 4

[non_module_cfg_test_items]
goodfetch-page = 3
"
)]
#[case::added_size_crate(
    r"
version = 1

[blanket_disallowed_expects]
goodfetch-crawl = 2
goodfetch-engine = 10

[size_header_files]
goodfetch-crawl = 1
goodfetch-new = 1
goodfetch-page = 4

[non_module_cfg_test_items]
goodfetch-page = 3
"
)]
#[case::raised_cfg_test(
    r"
version = 1

[blanket_disallowed_expects]
goodfetch-crawl = 2
goodfetch-engine = 10

[size_header_files]
goodfetch-crawl = 1
goodfetch-page = 4

[non_module_cfg_test_items]
goodfetch-page = 4
"
)]
fn debt_ratchets_growth_requires_quality_change_trailer(#[case] grown: &str) {
    let (workspace, base) =
        workspace_with_real_floor_bullet(&[(DEBT_RATCHETS, DEBT_RATCHETS_BASE_TOML)]);
    workspace.write(DEBT_RATCHETS, grown.as_bytes());
    let rejected = guard(&workspace, &base, "chore: raise debt ceiling");
    assert_eq!(rejected.code, 1, "{}", rejected.stdout);
    assert_eq!(
        rejected.findings(),
        vec![finding("debt-ratchets-grown", DEBT_RATCHETS)],
        "{}",
        rejected.stdout
    );

    let (workspace, base) =
        workspace_with_real_floor_bullet(&[(DEBT_RATCHETS, DEBT_RATCHETS_BASE_TOML)]);
    workspace.write(DEBT_RATCHETS, grown.as_bytes());
    let accepted = guard(
        &workspace,
        &base,
        "chore: raise debt ceiling\n\nQuality-change: ci/debt-ratchets.toml: owner-approved temporary ceiling bump",
    );
    assert_clean(&accepted);
    assert_eq!(
        accepted.notes(),
        vec![finding("quality-change", DEBT_RATCHETS)]
    );
}

/// Deleting `ci/debt-ratchets.toml` fails unconditionally even with a trailer.
#[test]
fn debt_ratchets_deletion_fails_even_with_trailer() {
    let (workspace, base) =
        workspace_with_real_floor_bullet(&[(DEBT_RATCHETS, DEBT_RATCHETS_BASE_TOML)]);
    workspace.remove(DEBT_RATCHETS);
    let removed = guard(
        &workspace,
        &base,
        "chore: delete debt ratchets\n\nQuality-change: ci/debt-ratchets.toml: attempt bypass",
    );
    assert_eq!(removed.code, 1, "{}", removed.stdout);
    assert_eq!(
        removed.findings(),
        vec![finding("debt-ratchets-invalid", DEBT_RATCHETS)],
        "{}",
        removed.stdout
    );
}

/// Malformed TOML, bad version, unknown field, zero ceiling, or unsorted keys
/// in `ci/debt-ratchets.toml` fail unconditionally even with a trailer.
#[rstest]
#[case::malformed_toml("version = [broken")]
#[case::bad_version("version = 2\n")]
#[case::unknown_section("version = 1\n[unknown_section]\na = 1\n")]
#[case::zero_ceiling("version = 1\n[size_header_files]\ngoodfetch-crawl = 0\n")]
#[case::unsorted_keys(
    "version = 1\n[size_header_files]\ngoodfetch-page = 1\ngoodfetch-crawl = 1\n"
)]
fn debt_ratchets_invalid_manifest_fails_even_with_trailer(#[case] bad: &str) {
    let (workspace, base) =
        workspace_with_real_floor_bullet(&[(DEBT_RATCHETS, DEBT_RATCHETS_BASE_TOML)]);
    workspace.write(DEBT_RATCHETS, bad.as_bytes());
    let invalid = guard(
        &workspace,
        &base,
        "chore: invalid debt ratchets\n\nQuality-change: ci/debt-ratchets.toml: attempt bypass",
    );
    assert_eq!(invalid.code, 1, "case `{bad}`: {}", invalid.stdout);
    assert_eq!(
        invalid.findings(),
        vec![finding("debt-ratchets-invalid", DEBT_RATCHETS)],
        "case `{bad}`: {}",
        invalid.stdout
    );
}
