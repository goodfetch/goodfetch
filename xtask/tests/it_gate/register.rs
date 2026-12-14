//! The register check (ADR 0140; `ci/quality-register.toml`): `xtask
//! register check` reads the typed TOML manifest directly (without scraping
//! ADR 0140 Markdown), and fails a register that is unreadable, contains
//! competitive ratios, drifts from `xtask perf`'s ceilings, or holds an
//! expired Exception.

use std::process::Command;

use rstest::rstest;

use crate::common::workspace::{Outcome, Workspace, finding};

const MANIFEST: &str = "ci/quality-register.toml";
const ADR: &str = "docs/adr/0140-shared-paths.md";

/// A day before every expiry of the fixture register.
const TODAY: &str = "2026-11-01";

const CLEAN_ADR: &str = "\
# Shared paths

### The Shared paths

| Path | Unit | Owner module | Cost contract, per unit | Benchmark |
|---|---|---|---|---|
| **F1** Page analysis | one page | the analysis | ADR 0138's counts: at most 1 HTML parse (0 on the streaming path), 0 file opens; at most 2× its body's bytes allocated (ADR 0134); none adds 0 | B1 |
| **C1** CDP command | one command | the connection | 1 encode, 0 directories created, with no viewer, 0 work | B2 |

### What every path keeps
";

use crate::common::helpers::CLEAN_MANIFEST;

const JUSTFILE: &str = "\
# Lints.
lint: fmt-check
    cargo clippy --workspace
    ci/tool.sh zizmor zizmor --config zizmor.yml
    cargo deny check -A unused bans sources

fmt-check:
    cargo fmt --all --check

counts *args:
    cargo run --package xtask -- counts {{args}}

perf *args:
    ci/perf.sh {{args}}
";

/// A workspace holding the clean register, the justfile, and the script the
/// register's commands name (without requiring ADR 0140 Markdown).
fn clean() -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(MANIFEST, CLEAN_MANIFEST.as_bytes());
    workspace.write("justfile", JUSTFILE.as_bytes());
    workspace.write("ci/check.sh", b"#!/bin/sh\n");
    workspace
}

fn check(workspace: &Workspace, today: &str) -> Outcome {
    workspace.xtask(&["register", "check", "--today", today])
}

#[test]
fn a_clean_register_passes() {
    let outcome = check(&clean(), TODAY);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[rstest]
#[case::a_recipe_the_justfile_lacks("\"just lint\"", "\"just no-such-recipe\"", "Rust lints")]
#[case::a_command_xtask_lacks(
    "\"xtask modules\"",
    "\"xtask no-such-command\"",
    "Workflow security"
)]
#[case::a_nested_command_xtask_lacks(
    "\"xtask features check\"",
    "\"xtask features no-such\"",
    "Workflow security"
)]
#[case::a_file_the_repository_lacks("\"ci/check.sh\"", "\"ci/no-such.sh\"", "Workflow security")]
#[case::a_tool_no_recipe_runs("\"zizmor\"", "\"no-such-tool\"", "Workflow security")]
fn an_enforced_row_whose_command_does_not_exist_fails(
    #[case] from: &str,
    #[case] to: &str,
    #[case] row: &str,
) {
    let workspace = clean();
    workspace.edit(MANIFEST, from, to);

    let outcome = check(&workspace, TODAY);

    assert_eq!(outcome.findings(), vec![finding("command-missing", row)]);
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::nonexistent_just_recipe("`just no-such-bench-recipe`")]
#[case::nonexistent_xtask_subcommand("`xtask no-such-subcommand`")]
fn a_telemetry_row_whose_command_does_not_exist_fails(#[case] command: &str) {
    let workspace = clean();
    workspace.append(
        MANIFEST,
        &format!(
            "\n[[row]]\nid = \"telemetry.stale_cmd\"\npath = \"F1\"\nfamily = \"B1\"\nunit = \"pages\"\nmetric = \"stale command check\"\ntier = \"telemetry\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = {{ max = 1 }}\ntoday = {{ value = 0 }}\ntolerance = 0\nchecked_by = \"{command}\"\n"
        ),
    );

    let outcome = check(&workspace, TODAY);

    assert_eq!(
        outcome.findings(),
        vec![finding("command-missing", "telemetry.stale_cmd")]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_flag_the_command_lacks_fails() {
    let workspace = clean();
    workspace.edit(
        MANIFEST,
        "\"xtask codegen --check\"",
        "\"xtask codegen --no-such\"",
    );

    let outcome = check(&workspace, TODAY);

    assert_eq!(
        outcome.findings(),
        vec![finding("command-missing", "Generated code")]
    );
}

#[test]
fn text_the_justfile_lacks_fails_after_an_elision() {
    let workspace = clean();
    workspace.edit(MANIFEST, "… bans sources", "… bans no-such-check");

    let outcome = check(&workspace, TODAY);

    assert_eq!(
        outcome.findings(),
        vec![finding("command-missing", "Dependency bans")]
    );
}

#[test]
fn justfile_aliases_and_imported_recipes_resolve_through_shared_inspector() {
    let workspace = clean();
    workspace.write(
        "ci/just/extra.just",
        b"imported-lint:\n    cargo clippy --workspace\n",
    );
    workspace.write(
        "justfile",
        format!("import 'ci/just/extra.just'\nalias check-lint := lint\n{JUSTFILE}").as_bytes(),
    );
    workspace.edit(MANIFEST, "\"just lint\"", "\"just check-lint\"");

    let pass = check(&workspace, TODAY);
    assert_eq!(pass.findings(), vec![], "{}", pass.stderr);
    assert_eq!(pass.code, 0);

    // Imported recipes also resolve cleanly.
    workspace.edit(MANIFEST, "\"just check-lint\"", "\"just imported-lint\"");
    let imported_pass = check(&workspace, TODAY);
    assert_eq!(imported_pass.findings(), vec![], "{}", imported_pass.stderr);
    assert_eq!(imported_pass.code, 0);

    // Renaming the alias breaks the check cleanly.
    workspace.edit(MANIFEST, "\"just imported-lint\"", "\"just check-lint\"");
    workspace.edit(
        "justfile",
        "alias check-lint := lint",
        "alias renamed := lint",
    );
    let fail = check(&workspace, TODAY);
    assert_eq!(
        fail.findings(),
        vec![finding("command-missing", "Rust lints")]
    );
    assert_eq!(fail.code, 1);
}

#[test]
fn an_exception_is_announced_21_days_before_it_expires_and_fails_nothing() {
    let outcome = check(&clean(), "2027-01-09");

    assert_eq!(
        outcome.notes(),
        vec![finding("exception-expires-soon", "X1")]
    );
    assert!(
        outcome
            .stdout
            .contains("X1: expires on 2027-01-30, in 21 days; removed by #1577"),
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[test]
fn an_exception_more_than_21_days_from_its_expiry_is_not_announced() {
    let outcome = check(&clean(), "2027-01-08");

    assert_eq!(outcome.notes(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[test]
fn the_day_before_its_expiry_an_exception_expires_in_1_day() {
    let outcome = check(&clean(), "2027-01-29");

    assert_eq!(
        outcome.notes(),
        vec![finding("exception-expires-soon", "X1")]
    );
    assert!(
        outcome
            .stdout
            .contains("X1: expires on 2027-01-30, in 1 day;"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn an_exception_passes_on_its_expiry_day() {
    let outcome = check(&clean(), "2027-01-30");

    assert_eq!(
        outcome.notes(),
        vec![finding("exception-expires-soon", "X1")]
    );
    assert!(
        outcome
            .stdout
            .contains("X1: expires on 2027-01-30, in 0 days;"),
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[test]
fn an_exception_fails_once_its_date_has_passed_with_no_other_change() {
    let outcome = check(&clean(), "2027-01-31");

    assert_eq!(outcome.findings(), vec![finding("exception-expired", "X1")]);
    assert_eq!(outcome.notes(), vec![]);
    assert_eq!(outcome.code, 1);
}

#[test]
fn adr_prose_edits_and_missing_adr_do_not_break_register_check_and_render_is_deterministic() {
    let workspace = clean();
    workspace.write(
        "TESTING.md",
        b"# Testing\n\n<!-- xtask codegen: begin, Quality register tables from ci/quality-register.toml (ADR 0140). Never edit by hand; run `xtask codegen`. -->\nold\n<!-- xtask codegen: end -->\n",
    );

    // 1. Missing ADR 0140 passes `register check` and renders deterministically.
    let without_adr = check(&workspace, TODAY);
    assert_eq!(without_adr.findings(), vec![], "{}", without_adr.stderr);
    assert_eq!(without_adr.code, 0, "{}", without_adr.stderr);

    let first_render = workspace.xtask(&["register", "render"]);
    assert_eq!(first_render.code, 0, "{}", first_render.stderr);
    let rendered_without_adr = workspace.read_text("TESTING.md");
    assert!(rendered_without_adr.contains("| `F1.parses` |"));

    // 2. Arbitrary ADR 0140 prose edits (renamed headings, extra paths, rewritten prose)
    //    neither break `register check` nor alter `register render`.
    workspace.write(
        ADR,
        format!(
            "{CLEAN_ADR}\n### Renamed heading\n| **E9** Prose-only path | one unit | owner | 1 op | B9 |\n"
        )
        .as_bytes(),
    );
    let with_edited_adr = check(&workspace, TODAY);
    assert_eq!(
        with_edited_adr.findings(),
        vec![],
        "{}",
        with_edited_adr.stderr
    );
    assert_eq!(with_edited_adr.code, 0, "{}", with_edited_adr.stderr);

    let second_render = workspace.xtask(&["register", "render"]);
    assert_eq!(second_render.code, 0, "{}", second_render.stderr);
    assert_eq!(workspace.read_text("TESTING.md"), rendered_without_adr);
}

/// Competitive ratios belong in the Layer 3 harness (ADR 0025), never in the
/// internal Quality register (ADR 0140).
#[rstest]
#[case::spider_ratio("foxhound.spider_instruction_ratio")]
#[case::collie_playwright_ratio("collie.playwright_command_ratio")]
fn a_competitive_ratio_in_the_internal_register_fails(#[case] row_id: &str) {
    let workspace = clean();
    workspace.append(
        MANIFEST,
        &format!(
            "\n[[row]]\nid = \"{row_id}\"\npath = \"meta\"\nfamily = \"perf\"\nunit = \"ratio\"\nmetric = \"competitive ratio\"\ntier = \"telemetry\"\nruns_at = \"perf\"\nscaling = \"marginal_slope\"\ncontract = {{ max = 1 }}\ntoday = {{ value = 1 }}\ntolerance = 0\n"
        ),
    );

    let outcome = check(&workspace, TODAY);

    assert_eq!(
        outcome.findings(),
        vec![finding("competitive-ratio-in-register", row_id)]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::its_figure_over_its_contract_with_no_exception(
    "today = { not_run_yet = \"#1583\" }\ntolerance = 0\n\n[[row]]\nid = \"F1.file_opens\"",
    "today = { value = 3 }\ntolerance = 0\n\n[[row]]\nid = \"F1.file_opens\"",
    "F1.parses"
)]
#[case::the_exception_naming_another_row(
    "rules = [\"F1.bytes_allocated\"]",
    "rules = [\"F1.parses\"]",
    "F1.bytes_allocated"
)]
fn a_row_above_its_contract_fails(#[case] from: &str, #[case] to: &str, #[case] row: &str) {
    let workspace = clean();
    workspace.edit(MANIFEST, from, to);

    let outcome = check(&workspace, TODAY);

    assert_eq!(outcome.findings(), vec![finding("row-above-contract", row)]);
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_row_referencing_an_unrelated_exception_is_rejected() {
    let workspace = clean();
    workspace.edit(
        MANIFEST,
        "rules = [\"F1.bytes_allocated\"]",
        "rules = [\"F1.parses\"]",
    );
    workspace.edit(
        MANIFEST,
        "today = { value = 234.45 }\ntolerance = 0",
        "today = { value = 234.45 }\ntolerance = 0\nexception = \"X1\"",
    );

    let outcome = check(&workspace, TODAY);

    assert_eq!(
        outcome.findings(),
        vec![finding("register-unreadable", MANIFEST)]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::a_per_url_ceiling(
    "contract = { max = 8, text = \"≤ 8 (ADR 0134)\" }",
    "contract = { max = 7, text = \"≤ 7 (ADR 0134)\" }",
    "goodfetch-frontier/heap::frontier::enqueue/hundred_thousand_urls"
)]
#[case::a_growth_ceiling(
    "contract = { max = 8, text = \"≤ 8 (ADR 0142)\" }",
    "contract = { max = 9, text = \"≤ 9 (ADR 0142)\" }",
    "goodfetch-frontier/heap::frontier::grow/million_urls"
)]
#[case::a_ceiling_before_the_spill(
    "contract = { max = 95, text = \"≤ 95 (ADR 0142)\" }",
    "contract = { max = 94, text = \"≤ 94 (ADR 0142)\" }",
    "goodfetch-frontier/heap::frontier::hold/hundred_thousand_urls"
)]
#[case::a_ceiling_of_the_budget(
    "contract = { max = 110, text = \"≤ 110 (ADR 0142: the budget + 10 %)\" }",
    "contract = { max = 120, text = \"≤ 120 (ADR 0142: the budget + 20 %)\" }",
    "goodfetch-frontier/heap::frontier::spill/million_urls"
)]
#[case::a_ceiling_whose_row_names_another_benchmark_of_its_crate(
    "benchmark = \"heap::frontier::grow\"",
    "benchmark = \"heap::frontier::grown\"",
    "goodfetch-frontier/heap::frontier::grow/million_urls"
)]
#[case::a_ceiling_with_no_row(
    "benchmark = \"heap::crawl::in_memory_pages\"",
    "benchmark = \"heap::crawl::renamed\"",
    "goodfetch-foxhound/heap::crawl::in_memory_pages"
)]
fn a_difference_from_the_ceilings_of_xtask_perf_fails(
    #[case] from: &str,
    #[case] to: &str,
    #[case] subject: &str,
) {
    let workspace = clean();
    workspace.edit(MANIFEST, from, to);

    let findings = check(&workspace, TODAY).findings();

    assert!(
        findings.contains(&finding("ceiling-difference", subject)),
        "{findings:?}"
    );
}

#[test]
fn a_ceiling_row_of_a_benchmark_xtask_perf_does_not_hold_fails() {
    let workspace = clean();
    workspace.append(
        MANIFEST,
        "\n[[row]]\nid = \"heap.other\"\npath = \"meta\"\nfamily = \"perf\"\nunit = \"bytes\"\nmetric = \"bytes\"\ntier = \"telemetry\"\nruns_at = \"perf\"\nscaling = \"marginal_slope\"\ncontract = { max = 3 }\ntoday = { not_run_yet = \"#1583\" }\ntolerance = 0\nbenchmark = \"heap::other::scenario\"\n",
    );

    let outcome = check(&workspace, TODAY);

    assert_eq!(
        outcome.findings(),
        vec![finding("ceiling-difference", "heap.other")]
    );
}

/// The clean workspace with `F1.file_opens` promoted to `tier = "enforced"`,
/// its command `command` and its figure `today`.
fn promoted(command: &str, today: &str) -> Workspace {
    let workspace = clean();
    workspace.edit(
        MANIFEST,
        "id = \"F1.file_opens\"\npath = \"F1\"\nfamily = \"B1\"\nunit = \"pages\"\nmetric = \"files opened per page\"\ntier = \"telemetry\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = { max = 0, text = \"0\" }\ntoday = { value = 0 }\ntolerance = 0",
        &format!(
            "id = \"F1.file_opens\"\npath = \"F1\"\nfamily = \"B1\"\nunit = \"pages\"\nmetric = \"files opened per page\"\ntier = \"enforced\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = {{ max = 0, text = \"0\" }}\ntoday = {{ value = {today} }}\ntolerance = 0\nchecked_by = \"{command}\""
        ),
    );
    workspace
}

/// A row promoted to Enforced is checked as both: its command must exist,
/// and its figure must not pass its Contract with no Exception naming it.
#[rstest]
#[case::its_command_exists("`just lint`", "0", None)]
#[case::its_command_does_not_exist("`just no-such-recipe`", "0", Some("command-missing"))]
#[case::its_figure_over_its_contract_with_no_exception(
    "`just lint`",
    "2",
    Some("row-above-contract")
)]
fn a_row_promoted_to_enforced_is_checked_as_an_enforced_and_a_counted_row(
    #[case] command: &str,
    #[case] today: &str,
    #[case] fails: Option<&str>,
) {
    let outcome = check(&promoted(command, today), TODAY);

    let expected: Vec<_> = fails
        .into_iter()
        .map(|kind| finding(kind, "F1.file_opens"))
        .collect();
    assert_eq!(outcome.findings(), expected, "{}", outcome.stdout);
}

/// A manifest the check cannot read never passes as an empty one.
#[rstest]
#[case::malformed_toml(MANIFEST, "version = 1", "version = \"one\"", MANIFEST)]
#[case::wrong_schema_version(MANIFEST, "version = 1", "version = 99", MANIFEST)]
#[case::unknown_field(MANIFEST, "version = 1", "version = 1\nextra = true", MANIFEST)]
#[case::empty_row_path(
    MANIFEST,
    "id = \"F1.parses\"\npath = \"F1\"",
    "id = \"F1.parses\"\npath = \"   \"",
    MANIFEST
)]
#[case::an_expiry_that_is_no_date(MANIFEST, "expires = \"2027-01-30\"", "expires = \"soon\"", "X1")]
fn a_register_it_cannot_read_fails(
    #[case] file: &str,
    #[case] from: &str,
    #[case] to: &str,
    #[case] subject: &str,
) {
    let workspace = clean();
    workspace.edit(file, from, to);

    let outcome = check(&workspace, TODAY);

    assert!(
        outcome
            .findings()
            .contains(&finding("register-unreadable", subject)),
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn the_register_of_this_repository_passes() {
    let repository = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["register", "check", "--today", TODAY])
        .current_dir(repository)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The command of each step the repository's `just <recipe>` runs, as
/// keep-going's list mode prints them (`<command>  # <step>`) without running
/// any (`ci/keep-going.sh`, as `just quick-steps` reads them).
pub(crate) fn steps(recipe: &str) -> Vec<String> {
    let repository = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let output = Command::new("just")
        .arg(recipe)
        .env("GOODFETCH_STEPS_LIST", "1")
        .env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
        .current_dir(repository)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
        .lines()
        .filter_map(|line| {
            line.rsplit_once("  # ")
                .map(|(command, _)| command.to_owned())
        })
        .collect()
}

/// Both `just lint` and `just lint-documents` include `register check` from
/// the declarative `xtask lint` table, so every form of the merge gate does.
#[test]
fn just_lint_runs_the_check() {
    let lint = steps("lint");
    let documents = steps("lint-documents");

    assert!(
        lint.iter()
            .any(|command| command.contains("xtask -- register check")),
        "{lint:#?}"
    );
    assert!(
        documents
            .iter()
            .any(|command| command.contains("xtask -- register check")),
        "{documents:#?}"
    );
}

/// The live `ci/quality-register.toml` classifies boundary I/O and
/// algorithmic invariants cleanly into `enforced` and `telemetry` tiers (with
/// every enforced row carrying a valid contract, path, scaling, and runner),
/// closes false O(1)/N Exceptions X1/X4/X5, and defines all six dedicated
/// `E1.*.websocket` rows.
#[test]
fn live_register_tiers_affine_scaling_and_websocket_rows() {
    let repository = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let text = std::fs::read_to_string(repository.join(MANIFEST)).unwrap();
    let parsed: toml::Table = toml::from_str(&text).unwrap();
    let rows = parsed["row"].as_array().unwrap();
    let mut enforced = 0usize;
    let mut telemetry = 0usize;
    for row in rows {
        let id = row
            .get("id")
            .and_then(toml::Value::as_str)
            .expect("row missing string id");
        assert!(!id.is_empty(), "row id must be non-empty");
        match row.get("tier").and_then(toml::Value::as_str) {
            Some("enforced") => {
                enforced += 1;
                let path = row
                    .get("path")
                    .and_then(toml::Value::as_str)
                    .unwrap_or_default();
                assert!(!path.is_empty(), "enforced row {id} missing path");
                let runs_at = row
                    .get("runs_at")
                    .and_then(toml::Value::as_str)
                    .unwrap_or_default();
                assert!(
                    matches!(runs_at, "counts_fast" | "counts_deep" | "perf"),
                    "enforced row {id} has invalid runs_at {runs_at:?}"
                );
                let scaling = row
                    .get("scaling")
                    .and_then(toml::Value::as_str)
                    .unwrap_or_default();
                assert!(
                    matches!(
                        scaling,
                        "per_engine" | "per_run" | "per_origin" | "marginal_slope"
                    ),
                    "enforced row {id} has invalid scaling {scaling:?}"
                );
                let contract = row
                    .get("contract")
                    .and_then(toml::Value::as_table)
                    .unwrap_or_else(|| panic!("enforced row {id} missing contract table"));
                let has_max = contract
                    .get("max")
                    .is_some_and(|v| v.is_integer() || v.is_float());
                let has_text = contract
                    .get("text")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                assert!(
                    has_max || has_text,
                    "enforced row {id} must declare a contract max or non-empty contract text"
                );
            }
            Some("telemetry") => telemetry += 1,
            other => panic!("row {id} has unexpected tier {other:?}"),
        }
    }
    assert!(enforced > 0, "expected non-empty enforced row set");
    assert_eq!(
        enforced + telemetry,
        rows.len(),
        "every manifest row must be classified as enforced or telemetry"
    );
    let exceptions = parsed["exception"].as_array().unwrap();
    let exception_ids: Vec<&str> = exceptions
        .iter()
        .filter_map(|ex| ex.get("id").and_then(toml::Value::as_str))
        .collect();
    for closed in ["X1", "X4", "X5"] {
        assert!(
            !exception_ids.contains(&closed),
            "false O(1)/N exception {closed} should be closed"
        );
    }
    let row_ids: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.get("id").and_then(toml::Value::as_str))
        .collect();
    for ws in [
        "E1.instructions.websocket",
        "E1.instructions_large.websocket",
        "E1.allocations.websocket",
        "E1.allocations_large.websocket",
        "E1.bytes_allocated.websocket",
        "E1.bytes_allocated_large.websocket",
    ] {
        assert!(
            row_ids.contains(&ws),
            "missing dedicated WebSocket row {ws}"
        );
    }
}

/// The live `ci/quality-register.toml` defines all six dedicated
/// `E1.*.http_rpc` telemetry rows for B3 HTTP RPC Valgrind cells (`#4056`).
#[rstest::rstest]
#[case::instructions("E1.instructions.http_rpc")]
#[case::instructions_large("E1.instructions_large.http_rpc")]
#[case::allocations("E1.allocations.http_rpc")]
#[case::allocations_large("E1.allocations_large.http_rpc")]
#[case::bytes_allocated("E1.bytes_allocated.http_rpc")]
#[case::bytes_allocated_large("E1.bytes_allocated_large.http_rpc")]
fn live_register_defines_dedicated_http_rpc_rows(#[case] id: &str) {
    let repository = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let text = std::fs::read_to_string(repository.join(MANIFEST)).unwrap();
    let parsed: toml::Table = toml::from_str(&text).unwrap();
    let rows = parsed["row"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|row| row.get("id").and_then(toml::Value::as_str) == Some(id))
        .unwrap_or_else(|| panic!("missing dedicated HTTP RPC row {id}"));
    assert_eq!(
        row.get("tier").and_then(toml::Value::as_str),
        Some("telemetry"),
        "{id} must be telemetry pre-0.1.0"
    );
    assert_eq!(
        row.get("runs_at").and_then(toml::Value::as_str),
        Some("counts_deep"),
        "{id} must run at counts_deep"
    );
}
