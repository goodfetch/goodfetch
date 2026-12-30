//! `xtask counts` (ADR 0140): each row's figure against the limit the Quality
//! register holds, over a stand-in benchmark that prints what a real one does,
//! run as the family B1 so that no other family's benchmark is built.
//! The real benchmark's run is `just counts`, and its own tests are
//! `goodfetch-foxhound`'s `in_memory_crawl`.

use std::path::Path;
use std::process::Command;

use rstest::rstest;

use crate::common::workspace::{Workspace, finding};

const MANIFEST: &str = "ci/quality-register.toml";

/// Formats one `[[row]]` TOML table for `xtask counts` integration tests.
fn row_toml(
    id: &str,
    family: &str,
    contract_toml: &str,
    today_toml: &str,
    tier: &str,
    tolerance: &str,
) -> String {
    let path = id.split('.').next().unwrap_or("meta");
    let fam = if family.contains(',') {
        let parts: Vec<String> = family
            .split(',')
            .map(|f| format!("\"{}\"", f.trim()))
            .collect();
        format!("[{}]", parts.join(", "))
    } else {
        format!("\"{family}\"")
    };
    format!(
        "[[row]]\nid = \"{id}\"\npath = \"{path}\"\nfamily = {fam}\nunit = \"units\"\nmetric = \"test metric\"\ntier = \"{tier}\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = {contract_toml}\ntoday = {today_toml}\ntolerance = {tolerance}\n\n"
    )
}

/// Converts compact `(id, family, contract_max, today)` tuples into TOML rows.
fn rows_toml(entries: &[(&str, &str, Option<&str>, &str)]) -> String {
    let mut out = String::new();
    for (id, family, max, today) in entries {
        let contract = match max {
            Some(cap) => format!("{{ max = {cap} }}"),
            None => "{ text = \"no cap\" }".to_owned(),
        };
        let today_toml = if today.starts_with('{') {
            (*today).to_owned()
        } else if let Some(rest) = today.strip_prefix("not run yet ") {
            format!("{{ not_run_yet = \"{}\" }}", rest.trim_matches(['(', ')']))
        } else if today.starts_with("after ") {
            format!("{{ not_run_yet = \"{today}\" }}")
        } else {
            format!("{{ value = {today} }}")
        };
        let tier = if today.starts_with("not run yet ") {
            "telemetry"
        } else {
            "enforced"
        };
        out.push_str(&row_toml(id, family, &contract, &today_toml, tier, "0"));
    }
    out
}

/// The rows of the paths whose code does not exist yet, as the register holds
/// them.
fn not_run_yet_toml() -> String {
    rows_toml(&[
        ("C6.seals", "B2", Some("1"), "not run yet (#1646)"),
        ("E4.cpu_stat_opens", "B3", Some("1"), "not run yet (#1306)"),
    ])
}

/// A register whose `F1.parses` holds `today` under a contract of 1.
fn register(today: &str) -> String {
    let today_toml = if today.starts_with("after ") {
        format!("{{ not_run_yet = \"{today}\" }}")
    } else {
        format!("{{ value = {today} }}")
    };
    format!(
        "version = 1\n\n{}{}",
        row_toml(
            "F1.parses",
            "B1",
            "{ max = 1 }",
            &today_toml,
            "enforced",
            "0"
        ),
        not_run_yet_toml()
    )
}

/// A benchmark that prints each `(cell, count)` of 13 pages, and one more parse
/// per page in each when it is told to plant `F1.parses`, unless `blind`.
fn benchmark(cells: &[(&str, u64)], blind: bool) -> String {
    let lines: Vec<String> = cells
        .iter()
        .map(|(cell, count)| {
            format!(
                "echo '{{\"cell\":\"{cell}\",\"units\":{{\"pages\":13}},\"counts\":{{\"F1.parses\":'$(({count} + extra))'}}}}'"
            )
        })
        .collect();
    let plant = if blind {
        ""
    } else {
        "[ \"$2\" = F1.parses ] && extra=13\n"
    };
    format!("#!/bin/sh\nextra=0\n{plant}{}\n", lines.join("\n"))
}

fn workspace(today: &str, script: &str) -> (Workspace, String) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(MANIFEST, register(today).as_bytes());
    workspace.write("benchmark.sh", script.as_bytes());
    let path = workspace.path().join("benchmark.sh");
    let executable = format!("B1={}", path.display());
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    (workspace, executable)
}

#[test]
fn a_figure_at_its_limit_passes_and_is_printed() {
    let (workspace, executable) = workspace("8", &benchmark(&[("default", 104)], false));

    let outcome = workspace.xtask(&["counts", "--row", "F1.parses", "--executable", &executable]);

    assert_eq!(
        (outcome.code, outcome.findings()),
        (0, vec![]),
        "{}",
        outcome.stderr
    );
    assert!(
        outcome
            .stdout
            .contains("F1.parses [default]: 8 per page, limit 8 (104 over 13)"),
        "{}",
        outcome.stdout
    );
}

/// `xtask counts` reads strictly from `ci/quality-register.toml`, unaffected
/// by any headings or quotes in `TESTING.md`.
#[test]
fn the_register_is_found_by_its_heading_line_not_a_quote_of_it() {
    let (workspace, executable) = workspace("8", &benchmark(&[("default", 104)], false));
    workspace.write(
        "TESTING.md",
        b"# Testing\n\n## Commands\n\nA reader names `\"## Quality register\"`.\n\n",
    );

    let outcome = workspace.xtask(&["counts", "--row", "F1.parses", "--executable", &executable]);

    assert_eq!(
        (outcome.code, outcome.findings()),
        (0, vec![]),
        "{}",
        outcome.stderr
    );
}

#[test]
fn a_planted_parse_fails_naming_the_row_its_figure_and_its_limit() {
    let (workspace, executable) = workspace("8", &benchmark(&[("default", 104)], false));

    let outcome = workspace.xtask(&[
        "counts",
        "--row",
        "F1.parses",
        "--executable",
        &executable,
        "--plant",
        "F1.parses",
    ]);

    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    assert_eq!(outcome.findings(), vec![finding("over-limit", "F1.parses")]);
    assert!(
        outcome
            .stdout
            .contains("9 per page in the cell `default`, over its limit of 8"),
        "{}",
        outcome.stdout
    );
}

/// A row with no measured figure yet is held to its Contract; one measured, to
/// the figure, zero tolerance, so one parse more than a whole page fails.
#[rstest]
#[case::not_measured_within_its_contract("after #1583", 13, 0)]
#[case::not_measured_over_its_contract("after #1583", 14, 1)]
#[case::measured_at_its_figure("8", 104, 0)]
#[case::measured_one_parse_over("8", 105, 1)]
#[case::measured_with_decimals("1.077", 14, 0)]
#[case::measured_with_decimals_one_over("1.077", 15, 1)]
fn the_limit_is_todays_figure_else_the_contract(
    #[case] today: &str,
    #[case] count: u64,
    #[case] code: i32,
) {
    let (workspace, executable) = workspace(today, &benchmark(&[("default", count)], false));

    let outcome = workspace.xtask(&["counts", "--row", "F1.parses", "--executable", &executable]);

    assert_eq!(outcome.code, code, "{}\n{}", outcome.stdout, outcome.stderr);
}

#[test]
fn a_cell_with_a_feature_off_is_held_to_the_same_limit() {
    let (workspace, executable) = workspace(
        "8",
        &benchmark(&[("default", 104), ("a_feature_off", 105)], false),
    );

    let outcome = workspace.xtask(&["counts", "--row", "F1.parses", "--executable", &executable]);

    assert_eq!(outcome.findings(), vec![finding("over-limit", "F1.parses")]);
    assert!(
        outcome.stdout.contains("`a_feature_off`"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn a_benchmark_that_did_none_of_the_work_fails() {
    let (workspace, executable) = workspace("8", &benchmark(&[("default", 0)], false));

    let outcome = workspace.xtask(&["counts", "--row", "F1.parses", "--executable", &executable]);

    assert_eq!(
        outcome.findings(),
        vec![finding("work-not-done", "F1.parses")]
    );
}

#[test]
fn proving_passes_when_each_counter_sees_its_plant() {
    let (workspace, executable) = workspace("8", &benchmark(&[("default", 104)], false));

    let outcome = workspace.xtask(&[
        "counts",
        "--row",
        "F1.parses",
        "--executable",
        &executable,
        "--prove",
    ]);

    assert_eq!(
        (outcome.code, outcome.findings()),
        (0, vec![]),
        "{}",
        outcome.stderr
    );
}

#[test]
fn proving_fails_a_counter_blind_to_its_plant() {
    let (workspace, executable) = workspace("8", &benchmark(&[("default", 104)], true));

    let outcome = workspace.xtask(&[
        "counts",
        "--row",
        "F1.parses",
        "--executable",
        &executable,
        "--prove",
    ]);

    assert_eq!(
        outcome.findings(),
        vec![finding("counter-blind", "F1.parses")]
    );
}

/// A register whose `F1.parses` is `tier = "enforced"`, with `today` as its figure.
fn promoted_register(today: &str) -> String {
    format!(
        "version = 1\n\n{}{}",
        row_toml(
            "F1.parses",
            "B1",
            "{ max = 1 }",
            &format!("{{ value = {today} }}"),
            "enforced",
            "0"
        ),
        not_run_yet_toml()
    )
}

/// A row the first measure promoted to Enforced keeps its figure as its limit.
#[rstest]
#[case::at_its_figure(104, 0)]
#[case::one_parse_over(105, 1)]
fn a_row_promoted_to_enforced_is_held_to_its_figure(#[case] count: u64, #[case] code: i32) {
    let (workspace, executable) = workspace("8", &benchmark(&[("default", count)], false));
    workspace.write(MANIFEST, promoted_register("8").as_bytes());

    let outcome = workspace.xtask(&["counts", "--row", "F1.parses", "--executable", &executable]);

    assert_eq!(outcome.code, code, "{}\n{}", outcome.stdout, outcome.stderr);
    assert!(
        outcome.stdout.contains("limit 8 ("),
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
}

/// The rows left in telemetry are read beside the promoted ones.
#[test]
fn a_row_left_in_the_measured_table_is_read_beside_the_promoted_ones() {
    let (workspace, _) = workspace("8", &benchmark(&[("default", 104)], false));
    workspace.write(MANIFEST, promoted_register("8").as_bytes());

    let outcome = workspace.xtask(&["counts", "--row", "C6.seals"]);

    assert_eq!(outcome.code, 0, "{}\n{}", outcome.stdout, outcome.stderr);
    assert!(
        outcome
            .stdout
            .contains("C6.seals: not run yet, limit 1, until #1646 builds its path"),
        "{}",
        outcome.stdout
    );
}

/// An enforced row of the register's counted work that `xtask counts` has no
/// counter for would go uncounted, and pass.
#[test]
fn an_enforced_row_with_no_counter_fails_naming_it() {
    let (workspace, _) = workspace("8", &benchmark(&[("default", 104)], false));
    let register = format!(
        "{}{}",
        promoted_register("8"),
        row_toml(
            "F1.uncounted",
            "B1",
            "{ max = 0 }",
            "{ value = 0 }",
            "enforced",
            "0"
        )
    );
    workspace.write(MANIFEST, register.as_bytes());

    let outcome = workspace.xtask(&["counts", "--row", "F1.uncounted"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("row-without-counter", "F1.uncounted")],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
}

/// A counter of `xtask counts` whose row the register lacks fails, naming it.
#[test]
fn a_counter_whose_row_the_register_lacks_fails_naming_it() {
    let (workspace, executable) = whole_b1(104, "");
    let rows = other_b1_rows().replace(
        "id = \"F1.readability_runs\"\npath = \"F1\"\nfamily = \"B1\"\nunit = \"units\"\nmetric = \"test metric\"\ntier = \"enforced\"",
        "id = \"F1.renamed\"\npath = \"F1\"\nfamily = \"B1\"\nunit = \"units\"\nmetric = \"test metric\"\ntier = \"telemetry\"",
    );
    workspace.write(MANIFEST, format!("{}{rows}", register("8")).as_bytes());

    let outcome = workspace.xtask(&["counts", "--executable", &executable]);

    assert_eq!(
        outcome.findings(),
        vec![finding("counter-without-row", "F1.readability_runs")],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
}

/// So does a counter read under Valgrind, before any Valgrind run.
#[test]
fn a_valgrind_counter_whose_row_the_register_lacks_fails_naming_it() {
    let (workspace, _) = workspace("8", &benchmark(&[("default", 104)], false));

    let outcome = workspace.xtask(&["counts", "--valgrind", "--row", "E1.instructions"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding("counter-without-row", "E1.instructions"),
            finding("counter-without-row", "E1.instructions.websocket"),
            finding("counter-without-row", "E1.instructions.http_rpc"),
        ],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
}

#[test]
fn a_register_without_the_row_reaches_no_verdict() {
    let (workspace, executable) = workspace("8", &benchmark(&[("default", 104)], false));
    workspace.write(MANIFEST, b"version = 1\n");

    let outcome = workspace.xtask(&["counts", "--row", "F1.parses", "--executable", &executable]);

    assert_eq!(outcome.code, 2, "{}", outcome.stdout);
}

/// An `--executable` value with no family is refused, naming it, where it
/// would otherwise run as though no executable were given.
#[test]
fn an_executable_without_its_family_is_refused_naming_it() {
    let (workspace, _) = workspace("8", &benchmark(&[("default", 104)], false));
    let path = workspace.path().join("benchmark.sh");
    let path = path.display().to_string();

    let outcome = workspace.xtask(&["counts", "--row", "F1.parses", "--executable", &path]);

    assert_eq!(outcome.code, 2, "{}", outcome.stdout);
    assert!(
        outcome
            .stderr
            .contains(&format!("`{path}` is no FAMILY=PATH")),
        "{}",
        outcome.stderr
    );
}

/// A register with B3's rows, its counted rows at their first figures.
fn b3_register() -> String {
    let mut out = String::from("version = 1\n\n");
    out.push_str(&rows_toml(&[
        ("E1.deep_copies", "B3", Some("0"), "1.1"),
        ("E1.encodes", "B3", Some("1"), "2"),
        ("E1.decodes", "B3", Some("1"), "2"),
        ("E1.store_reads", "B3", Some("0"), "0"),
        ("E2.configuration_reads", "B3", Some("0"), "1"),
        ("E2.log_opens", "B3", Some("1"), "1"),
        ("E2.log_transactions", "B3", Some("2"), "2"),
        ("E2.log_prepares", "B3", Some("30"), "30"),
        ("E2.opens", "B3", Some("0"), "1"),
        ("E2.prepares", "B3", Some("0"), "14"),
        ("E2.prunes", "B3", Some("0"), "1"),
        ("E2.transactions", "B3", Some("1"), "2.05"),
        ("E2.syncs", "B3", None, "5.2"),
    ]));
    for (id, value) in [
        ("E1.instructions", "1000"),
        ("E1.instructions_large", "5000"),
        ("E1.allocations", "1000"),
        ("E1.allocations_large", "5000"),
        ("E1.bytes_allocated", "1000"),
        ("E1.bytes_allocated_large", "5000"),
        ("E1.instructions.websocket", "1000"),
        ("E1.instructions_large.websocket", "5000"),
        ("E1.allocations.websocket", "1000"),
        ("E1.allocations_large.websocket", "5000"),
        ("E1.bytes_allocated.websocket", "1000"),
        ("E1.bytes_allocated_large.websocket", "5000"),
        ("E1.instructions.http_rpc", "1000"),
        ("E1.instructions_large.http_rpc", "5000"),
        ("E1.allocations.http_rpc", "1000"),
        ("E1.allocations_large.http_rpc", "5000"),
        ("E1.bytes_allocated.http_rpc", "1000"),
        ("E1.bytes_allocated_large.http_rpc", "5000"),
    ] {
        out.push_str(&row_toml(
            id,
            "B3",
            "{ text = \"1.10 × the figure after #1577 (ADR 0134)\" }",
            &format!("{{ value = {value} }}"),
            "enforced",
            "0.005",
        ));
    }
    out
}

fn executable_script(workspace: &Workspace, name: &str, script: &str) -> std::path::PathBuf {
    workspace.write(name, script.as_bytes());
    let path = workspace.path().join(name);
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    path
}

/// B3's counted rows each divide by their own outcome: copies by the messages
/// in, encodes by the messages out, decodes by the requests among the
/// messages in, an Audit entry's transactions by its entries, a log's store
/// opens by its logs.
#[rstest]
#[case::each_within_its_limit(11, 20, 10, 41, 1, 0, &[])]
#[case::copies_over_per_message_in(12, 20, 10, 41, 1, 1, &["E1.deep_copies"])]
#[case::encodes_over_per_message_out(11, 21, 10, 41, 1, 1, &["E1.encodes"])]
#[case::decodes_over_per_request(11, 20, 11, 41, 1, 1, &["E1.decodes"])]
#[case::transactions_over_per_audit_entry(11, 20, 10, 42, 1, 1, &["E2.transactions"])]
#[case::log_opens_over_per_audit_log(11, 20, 10, 41, 2, 1, &["E2.log_opens"])]
fn each_b3_row_divides_by_the_outcome_that_did_its_work(
    #[case] copies: u64,
    #[case] encodes: u64,
    #[case] decodes: u64,
    #[case] transactions: u64,
    #[case] log_opens: u64,
    #[case] code: i32,
    #[case] over: &[&str],
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(MANIFEST, b3_register().as_bytes());
    let path = executable_script(
        &workspace,
        "benchmark.sh",
        &format!(
            "#!/bin/sh\necho '{{\"cell\":\"default\",\"units\":{{\"incoming_messages\":10,\"answers_and_events\":10,\"requests\":5,\"audit_entries\":20,\"audit_logs\":1,\"later_audit_entries\":19}},\"counts\":{{\"E1.deep_copies\":{copies},\"E1.encodes\":{encodes},\"E1.decodes\":{decodes},\"E1.store_reads\":0,\"E2.configuration_reads\":20,\"E2.log_opens\":{log_opens},\"E2.log_transactions\":2,\"E2.log_prepares\":30,\"E2.opens\":20,\"E2.prepares\":266,\"E2.prunes\":0,\"E2.transactions\":{transactions},\"E2.syncs\":104}}}}'\n"
        ),
    );

    let executable = format!("B3={}", path.display());
    let on_path =
        |path: &str| workspace.xtask(&["counts", "--path", path, "--executable", &executable]);
    let (messages, audit) = (on_path("E1"), on_path("E2"));

    assert_eq!(
        messages.code.max(audit.code),
        code,
        "{}\n{}\n{}\n{}",
        messages.stdout,
        messages.stderr,
        audit.stdout,
        audit.stderr
    );
    assert_eq!(
        [messages.findings(), audit.findings()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
        over.iter()
            .map(|row| finding("over-limit", row))
            .collect::<Vec<_>>()
    );
    assert!(
        audit
            .stdout
            .contains("E2.opens [default]: 1 per audit_entry, limit 1 (20 over 20)"),
        "{}",
        audit.stdout
    );
}

/// B3's run holds a row not run yet to its absence: the ticket that builds
/// the path cannot count its work on B3 and leave it saying it has not run.
#[test]
fn a_b3_benchmark_that_counts_a_not_run_row_fails_its_row() {
    let workspace = Workspace::from_fixture("empty");
    // The whole family runs, so the register holds B3's Usage charge and
    // governor sample rows too.
    let register = format!(
        "{}{}",
        b3_register(),
        rows_toml(&[
            ("E3.statements", "B3", Some("0"), "1"),
            ("E3.slice_transactions", "B3", Some("1"), "2.25"),
            ("E3.opens", "B3", Some("0"), "0.125"),
            ("E3.prepares", "B3", Some("0"), "19.75"),
            ("E4.configuration_reads", "B3", Some("0"), "2"),
            ("E4.meminfo_opens", "B3", Some("1"), "3"),
            ("E4.static_opens", "B3", Some("0"), "2"),
            ("E4.cpu_stat_opens", "B3", Some("1"), "not run yet (#1306)"),
            ("E4.process_reads", "B3", Some("1"), "1.5"),
        ])
    );
    workspace.write(MANIFEST, register.as_bytes());
    let path = executable_script(
        &workspace,
        "benchmark.sh",
        "#!/bin/sh\necho '{\"cell\":\"default\",\"units\":{\"incoming_messages\":10,\"answers_and_events\":10,\"requests\":5,\"covered_charges\":4,\"slices\":4,\"charges\":8,\"audit_entries\":20,\"audit_logs\":1,\"later_audit_entries\":19,\"samples\":4,\"process_samples\":8},\"counts\":{\"E1.deep_copies\":11,\"E1.encodes\":20,\"E1.decodes\":10,\"E1.store_reads\":0,\"E2.configuration_reads\":20,\"E2.log_opens\":1,\"E2.log_transactions\":2,\"E2.log_prepares\":30,\"E2.opens\":20,\"E2.prepares\":266,\"E2.prunes\":0,\"E2.transactions\":41,\"E2.syncs\":104,\"E3.statements\":4,\"E3.slice_transactions\":9,\"E3.opens\":1,\"E3.prepares\":79,\"E4.configuration_reads\":8,\"E4.meminfo_opens\":12,\"E4.static_opens\":8,\"E4.cpu_stat_opens\":3,\"E4.process_reads\":12}}'\n",
    );

    let outcome = workspace.xtask(&[
        "counts",
        "--family",
        "B3",
        "--executable",
        &format!("B3={}", path.display()),
    ]);

    assert_eq!(
        (outcome.code, outcome.findings()),
        (
            1,
            vec![finding("row-listed-as-not-run", "E4.cpu_stat_opens")]
        ),
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
}

/// One bench target's gungraun summaries: for each cell, `no_messages` at 500
/// and each scenario `per_message` over it per message of a hundred.
fn summaries(bench: &str, metrics: &[&str], small: u64, large: u64) -> String {
    let mut lines = Vec::new();
    for suffix in ["", "_log_off", "_websocket", "_http_rpc"] {
        for (id, per_message) in [
            ("no_messages", 0),
            ("small_params", small),
            ("large_params", large),
        ] {
            let figures: Vec<String> = metrics
                .iter()
                .map(|metric| {
                    format!(
                        "\"{metric}\":{{\"values\":{{\"new\":{}}}}}",
                        500 + per_message * 100
                    )
                })
                .collect();
            lines.push(format!(
                "{{\"version\":\"7\",\"module_path\":\"{bench}::engine::dispatch_messages\",\"id\":\"{id}{suffix}\",\"package_dir\":\"/x/goodfetch-engine\",\"profiles\":[{{\"data\":{{\"total\":{{\"metrics\":{{{}}}}}}}}}]}}",
                figures.join(",")
            ));
        }
    }
    lines.join("\n")
}

/// A stand-in `cargo` whose `bench` prints each target's summaries, `small`
/// and `large` per message, and `planted` more when told to plant anything.
fn stand_in_cargo(small: u64, large: u64, planted: u64) -> String {
    let target = |bench: &str, metrics: &[&str]| {
        format!(
            "case \"$*\" in *\"--bench {bench}\"*)\n  if [ -n \"$GOODFETCH_COUNTS_PLANT\" ]; then cat <<'END'\n{}\nEND\n  else cat <<'END'\n{}\nEND\n  fi ;;\nesac\n",
            summaries(bench, metrics, small + planted, large + planted),
            summaries(bench, metrics, small, large),
        )
    };
    format!(
        "#!/bin/sh\n{}{}",
        target("instructions", &["Ir"]),
        target("heap", &["TotalBlocks", "TotalBytes"])
    )
}

fn valgrind_workspace(script: &str) -> (Workspace, std::path::PathBuf) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(MANIFEST, b3_register().as_bytes());
    let cargo = executable_script(&workspace, "cargo.sh", script);
    (workspace, cargo)
}

/// Each figure is the difference with the run of no messages over a hundred
/// messages, and may pass its limit by 0.5 % at most.
#[rstest]
#[case::at_its_limit(1000, 5000, 0, &[])]
#[case::within_its_tolerance(1005, 5025, 0, &[])]
#[case::small_over_its_tolerance(
    1006,
    5000,
    1,
    &[
        "E1.instructions",
        "E1.allocations",
        "E1.bytes_allocated",
        "E1.instructions.websocket",
        "E1.allocations.websocket",
        "E1.bytes_allocated.websocket",
        "E1.instructions.http_rpc",
        "E1.allocations.http_rpc",
        "E1.bytes_allocated.http_rpc",
    ]
)]
#[case::large_over_its_tolerance(
    1000,
    5026,
    1,
    &[
        "E1.instructions_large",
        "E1.allocations_large",
        "E1.bytes_allocated_large",
        "E1.instructions_large.websocket",
        "E1.allocations_large.websocket",
        "E1.bytes_allocated_large.websocket",
        "E1.instructions_large.http_rpc",
        "E1.allocations_large.http_rpc",
        "E1.bytes_allocated_large.http_rpc",
    ]
)]
fn a_valgrind_row_is_read_from_its_benchmark_within_its_tolerance(
    #[case] small: u64,
    #[case] large: u64,
    #[case] code: i32,
    #[case] over: &[&str],
) {
    let (workspace, cargo) = valgrind_workspace(&stand_in_cargo(small, large, 0));

    let outcome = workspace.xtask_with_env(
        &["counts", "--family", "B3", "--valgrind"],
        &[("CARGO", cargo.as_os_str())],
    );

    assert_eq!(outcome.code, code, "{}\n{}", outcome.stdout, outcome.stderr);
    assert!(
        outcome.stdout.contains("E1.instructions [log_off]: "),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome
            .stdout
            .contains("E1.instructions.websocket [websocket]: "),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome
            .stdout
            .contains("E1.instructions.http_rpc [http_rpc]: "),
        "{}",
        outcome.stdout
    );
    assert!(
        !outcome.stdout.contains("E1.instructions [websocket]: "),
        "stdio row must not be evaluated against websocket cell:\n{}",
        outcome.stdout
    );
    assert!(
        !outcome.stdout.contains("E1.instructions [http_rpc]: "),
        "stdio row must not be evaluated against http_rpc cell:\n{}",
        outcome.stdout
    );
    assert!(
        !outcome
            .stdout
            .contains("E1.instructions.websocket [http_rpc]: "),
        "websocket row must not be evaluated against http_rpc cell:\n{}",
        outcome.stdout
    );
    assert!(
        !outcome
            .stdout
            .contains("E1.instructions.http_rpc [websocket]: "),
        "http_rpc row must not be evaluated against websocket cell:\n{}",
        outcome.stdout
    );
    let mut found = outcome.findings();
    found.dedup();
    assert_eq!(
        found,
        over.iter()
            .map(|row| finding("over-limit", row))
            .collect::<Vec<_>>()
    );
}

/// A row with no plain number in its Contract and no figure yet has no limit:
/// the `1.10` of `1.10 × the figure` is no count of instructions.
#[test]
fn a_contract_with_no_plain_number_gives_no_limit_until_a_figure() {
    let (workspace, cargo) = valgrind_workspace(&stand_in_cargo(1, 1, 0));
    let register = b3_register().replacen(
        "today = { value = 1000 }",
        "today = { not_run_yet = \"#1583\" }",
        1,
    );
    workspace.write(MANIFEST, register.as_bytes());

    let outcome = workspace.xtask_with_env(
        &["counts", "--family", "B3", "--valgrind"],
        &[("CARGO", cargo.as_os_str())],
    );

    assert_eq!(outcome.code, 2, "{}\n{}", outcome.stdout, outcome.stderr);
    assert!(
        outcome.stderr.contains("no limit for E1.instructions"),
        "{}",
        outcome.stderr
    );
}

#[test]
fn proving_a_valgrind_row_expects_the_planted_unit_to_fail_it() {
    let (workspace, cargo) = valgrind_workspace(&stand_in_cargo(1, 1, 100_000));

    let outcome = workspace.xtask_with_env(
        &["counts", "--family", "B3", "--valgrind", "--prove"],
        &[("CARGO", cargo.as_os_str())],
    );

    assert_eq!(
        (outcome.code, outcome.findings()),
        (0, vec![]),
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert!(
        outcome
            .stdout
            .contains("E1.instructions_large: one planted unit fails"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn proving_fails_a_valgrind_row_blind_to_its_plant() {
    let (workspace, cargo) = valgrind_workspace(&stand_in_cargo(1, 1, 0));

    let outcome = workspace.xtask_with_env(
        &["counts", "--family", "B3", "--valgrind", "--prove"],
        &[("CARGO", cargo.as_os_str())],
    );

    assert!(
        outcome
            .findings()
            .contains(&finding("counter-blind", "E1.allocations")),
        "{}",
        outcome.stdout
    );
}

/// The real register: each row whose code does not exist yet has its
/// limit and a command that says it has not run, with nothing to build. The
/// rows, their limits and their tickets are the register's and `xtask
/// counts`' own, so only their lines' shape is held here; the fixture tests
/// hold their values.
#[rstest]
#[case::relayed_seals("C6.seals")]
#[case::cpu_stat_opens("E4.cpu_stat_opens")]
fn a_path_not_built_yet_reports_its_rows_as_not_run(#[case] row: &str) {
    let repository = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["counts", "--row", row])
        .current_dir(repository)
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // `<row>: not run yet, limit <limit>, until #<ticket> builds its path`
    let not_run = |line: &str| {
        line.strip_prefix(row)
            .and_then(|line| line.split_once(": not run yet, limit "))
            .and_then(|(_, line)| line.split_once(", until #"))
            .is_some_and(|(_, line)| line.ends_with(" builds its path"))
    };
    assert!(
        !stdout.is_empty() && stdout.lines().all(not_run),
        "{stdout}"
    );
}

/// B1's counted rows other than `F1.parses`, at the figures [`whole_b1`]'s
/// benchmark gives them, so a run that names no row holds every counted row.
fn other_b1_rows() -> String {
    rows_toml(&[
        ("F1.selector_compilations", "B1", Some("0"), "0"),
        ("F1.selector_compilations.startup", "B1", Some("1"), "1"),
        ("F1.readability_runs", "B1", Some("1"), "1"),
        ("F1.file_opens", "B1", Some("0"), "0"),
        ("F1.locale_form_builds", "B1", Some("0"), "0"),
        ("F1.plugin_serializations", "B1", Some("1"), "0"),
        ("F1.plugin_answer_parses", "B1", Some("1"), "0"),
        ("F1.tree_copies", "B1", Some("1"), "0"),
        ("F1.share_readability_runs", "B1", Some("0"), "0"),
        ("F1.block_classifications", "B1", Some("1"), "1"),
        (
            "F1.analysis_handoffs",
            "B1, B4",
            Some("1"),
            "{ by_family = { B1 = 2, B4 = 3 } }",
        ),
        ("F1.analysis_handoffs.handler", "B1", None, "0"),
        ("F1.url_parses", "B1", Some("1"), "0"),
        ("F4.declaration_reads", "B1", Some("0"), "0"),
        ("F4.validator_builds", "B1", Some("0"), "0"),
        ("F4.validations", "B1", Some("1"), "1"),
        ("F4.serializations", "B1", Some("1"), "1"),
        ("F4.deep_copies", "B1", Some("0"), "0"),
        ("F4.constant_lookups", "B1", Some("0"), "0"),
        ("F4.transactions", "B1", Some("0"), "0"),
        ("F2.transactions", "B1", Some("1"), "1"),
        ("F2.transactions.run", "B1", Some("4"), "4"),
        ("F2.syncs", "B1", Some("1"), "1"),
        ("F2.syncs.run", "B1", Some("18"), "18"),
        ("F2.prepares", "B1", Some("1"), "0"),
        ("F2.writer_reads", "B1", Some("1"), "0"),
        ("F2.page_waits", "B1", Some("0"), "0"),
        ("F2.page_waits.full", "B1", Some("2"), "2"),
        ("F2.batches", "B1", Some("2"), "2"),
        ("F2.evidence_reads", "B1", Some("1"), "0"),
        ("F2.admission_evidence", "B1", Some("1"), "0"),
        ("F2.page_learning", "B1", Some("0"), "0"),
        ("F2.learning_off_evidence", "B1", Some("0"), "0"),
        ("F2.configuration_reads", "B1", Some("1"), "1"),
        ("F2.configuration_reads.engine", "B1", Some("1"), "1"),
        ("F2.prunes", "B1", Some("1"), "1"),
        ("F2.effect_syncs", "B1", Some("1"), "1"),
        ("F3.invariant_reads", "B1", Some("0"), "1"),
        ("F3.invariant_reads.hop", "B1", Some("0"), "1"),
        ("F3.invariant_reads.sitemap", "B1", Some("0"), "1"),
        ("F3.compilations", "B1", Some("0"), "1"),
        ("F3.compilations.hop", "B1", Some("0"), "1"),
        ("F3.compilations.sitemap", "B1", Some("0"), "1"),
        ("F3.compilations.payload", "B1", Some("0"), "1"),
        ("F3.prepares", "B1", Some("0"), "1"),
        ("F3.prepares.hop", "B1", Some("0"), "1"),
        ("F3.prepares.sitemap", "B1", Some("0"), "1"),
        ("F3.transactions", "B1", Some("0"), "1"),
        ("F3.transactions.hop", "B1", Some("0"), "1"),
        ("F3.transactions.sitemap", "B1", Some("0"), "1"),
        ("F3.payload_serializations", "B1", Some("0"), "1"),
        ("F3.validations", "B1", Some("0"), "1"),
        ("F3.actor_round_trips", "B1", Some("1"), "1"),
        ("F3.second_copy_round_trips", "B1", Some("1"), "1"),
        ("F3.politeness_read_round_trips", "B1", Some("0"), "0"),
        ("F3.hop_round_trips", "B1", Some("1"), "1"),
        ("F3.hop_round_trips.end", "B1", Some("1"), "1"),
        ("F3.in_flight_serializations", "B1", Some("0"), "0"),
        ("F3.lease_reads", "B1", Some("0"), "0"),
        ("F3.lease_reads.spilled", "B1", Some("1"), "1"),
        ("F3.state_reads", "B1", Some("0"), "0"),
        ("F3.revisits_due_window_reads", "B1", Some("1"), "1"),
        ("F3.counted_work_constructions", "B1", Some("0"), "0"),
        ("E5.file_opens", "B1", Some("0"), "0"),
        ("E5.spawns", "B1", Some("0"), "0"),
        ("E5.run_file_opens", "B1", Some("4"), "2"),
        ("E5.run_spawns", "B1", Some("1"), "1"),
        ("E5.formatting_off", "B1", Some("0"), "0"),
        ("E6.transactions", "B1", Some("2"), "2"),
        ("E6.opens", "B1", Some("0"), "0"),
        ("E6.script_sends", "B1", Some("0"), "0"),
        ("E6.robots_parses", "B1", Some("1"), "1"),
        ("E6.robots_reads", "B1", Some("1"), "1"),
        ("E6.off_work", "B1", Some("0"), "0"),
        ("E6.private_transactions", "B1", Some("0"), "0"),
        ("E6.undelegated_transactions", "B1", Some("3"), "6"),
        ("E6.delegations", "B1", Some("1"), "1"),
        ("E6.delegation_transactions", "B1", Some("1"), "1"),
        ("E6.run_transactions", "B1", Some("4"), "4"),
        ("E6.origin_transactions", "B1", Some("2"), "2"),
        ("E6.shared_transactions", "B1", Some("3"), "3"),
        ("F5.messages_no_hook", "B1", Some("0"), "0"),
        ("F5.calls", "B1", Some("1"), "1"),
        ("F5.builds", "B1", Some("0"), "0"),
        ("F6.opens", "B1", Some("0"), "0"),
        ("F6.transactions", "B1", Some("1"), "1"),
        ("F6.writer_reads", "B1", Some("0"), "0"),
        ("F6.postgres_round_trips_per_batch", "B1", Some("3"), "3"),
    ])
}

/// Counts emitted by [`whole_b1`] for every B1 row other than `F1.parses`.
const OTHER_B1_COUNTS: &[(&str, u64)] = &[
    ("F1.selector_compilations", 0),
    ("F1.selector_compilations.startup", 1),
    ("F1.readability_runs", 13),
    ("F1.file_opens", 0),
    ("F1.locale_form_builds", 0),
    ("F1.plugin_serializations", 0),
    ("F1.plugin_answer_parses", 0),
    ("F1.tree_copies", 0),
    ("F1.share_readability_runs", 0),
    ("F1.block_classifications", 13),
    ("F1.analysis_handoffs", 26),
    ("F1.analysis_handoffs.handler", 0),
    ("F1.url_parses", 0),
    ("F4.declaration_reads", 0),
    ("F4.validator_builds", 0),
    ("F4.validations", 13),
    ("F4.serializations", 13),
    ("F4.deep_copies", 0),
    ("F4.constant_lookups", 0),
    ("F4.transactions", 0),
    ("F2.transactions", 1),
    ("F2.transactions.run", 4),
    ("F2.syncs", 1),
    ("F2.syncs.run", 18),
    ("F2.prepares", 0),
    ("F2.writer_reads", 0),
    ("F2.page_waits", 0),
    ("F2.page_waits.full", 0),
    ("F2.batches", 2),
    ("F2.evidence_reads", 0),
    ("F2.admission_evidence", 0),
    ("F2.page_learning", 0),
    ("F2.learning_off_evidence", 0),
    ("F2.configuration_reads", 1),
    ("F2.configuration_reads.engine", 1),
    ("F2.prunes", 0),
    ("F2.effect_syncs", 0),
    ("F3.invariant_reads", 0),
    ("F3.invariant_reads.hop", 0),
    ("F3.invariant_reads.sitemap", 0),
    ("F3.compilations", 0),
    ("F3.compilations.hop", 0),
    ("F3.compilations.sitemap", 0),
    ("F3.compilations.payload", 0),
    ("F3.prepares", 0),
    ("F3.prepares.hop", 0),
    ("F3.prepares.sitemap", 0),
    ("F3.transactions", 0),
    ("F3.transactions.hop", 0),
    ("F3.transactions.sitemap", 0),
    ("F3.payload_serializations", 1),
    ("F3.validations", 1),
    ("F3.actor_round_trips", 1),
    ("F3.second_copy_round_trips", 0),
    ("F3.politeness_read_round_trips", 0),
    ("F3.hop_round_trips", 1),
    ("F3.hop_round_trips.end", 1),
    ("F3.in_flight_serializations", 0),
    ("F3.lease_reads", 0),
    ("F3.lease_reads.spilled", 0),
    ("F3.state_reads", 0),
    ("F3.revisits_due_window_reads", 0),
    ("F3.counted_work_constructions", 0),
    ("E5.file_opens", 0),
    ("E5.spawns", 0),
    ("E5.run_file_opens", 2),
    ("E5.run_spawns", 1),
    ("E5.formatting_off", 0),
    ("E6.transactions", 2),
    ("E6.opens", 0),
    ("E6.script_sends", 0),
    ("E6.robots_parses", 1),
    ("E6.robots_reads", 1),
    ("E6.off_work", 0),
    ("E6.private_transactions", 0),
    ("E6.undelegated_transactions", 0),
    ("E6.delegations", 1),
    ("E6.delegation_transactions", 1),
    ("E6.run_transactions", 4),
    ("E6.origin_transactions", 2),
    ("E6.shared_transactions", 0),
    ("F5.messages_no_hook", 0),
    ("F5.calls", 1),
    ("F5.builds", 0),
    ("F6.opens", 0),
    ("F6.transactions", 1),
    ("F6.writer_reads", 0),
    ("F6.postgres_round_trips_per_batch", 3),
];

/// A workspace whose register holds every counted row of B1, and whose
/// benchmark prints over 13 pages and their 13 Records `parses` parses, one
/// readability run and two analysis hand-offs a page, one validation and one
/// serialization a Record, one Payload serialized and validated over one links batch, one transaction,
/// sync and configuration read over one attempt and one Run, two Politeness
/// transactions an attempt and one robots.txt read and parse an origin, one
/// Hook call over one stage, over 13 Run-trace entries none of their rows'
/// work, none of the other rows' work, then `extra` as it is, and 13 more of
/// the row it is told to plant.
fn whole_b1(parses: u64, extra: &str) -> (Workspace, String) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        MANIFEST,
        format!("{}{}", register("8"), other_b1_rows()).as_bytes(),
    );
    let counts: Vec<String> = std::iter::once(("F1.parses", parses))
        .chain(OTHER_B1_COUNTS.iter().copied())
        .map(|(row, count)| format!("\"{row}\":'$(({count} + $(planted {row})))'"))
        .collect();
    let script = format!(
        "#!/bin/sh\nplant=$2\nplanted() {{ if [ \"$1\" = \"$plant\" ]; then echo 13; else echo 0; fi; }}\n\
         echo '{{\"cell\":\"default\",\"units\":{{\"pages\":13,\"added_pages\":13,\"records\":13,\"links_batches\":1,\"hops\":1,\"chains\":1,\"sitemaps\":1,\"payloads\":1,\"attempts\":1,\"attempts_ended\":1,\"second_copies\":0,\"runs\":1,\"engines\":1,\"effects\":0,\"entries\":13,\"permits\":1,\"requests\":1,\"origins\":1,\"off_attempts\":0,\"private_attempts\":0,\"undelegated_attempts\":0,\"delegations\":1,\"shared_attempts\":0,\"learning_off_pages\":0,\"batched_pages\":13,\"batched_leases\":1,\"spilled_leases\":0,\"held_links_batches\":1,\"revisits\":0,\"full_pages\":0,\"stages\":1,\"hook_calls\":1,\"batches\":1}},\"counts\":{{{}{extra}}}}}'\n",
        counts.join(",")
    );
    let path = executable_script(&workspace, "benchmark.sh", &script);
    let executable = format!("B1={}", path.display());
    (workspace, executable)
}

#[test]
fn a_whole_run_holds_the_counted_rows_and_reports_the_rest_as_not_run() {
    let (workspace, b1_exec) = whole_b1(105, "");
    workspace.write(
        MANIFEST,
        format!(
            "{}{}{}{}",
            register("8"),
            other_b1_rows(),
            b2_rows(),
            c3_rows()
        )
        .as_bytes(),
    );
    let b2_path = executable_script(&workspace, "B2.sh", &b2_benchmark("none", 0));
    let b2_exec = format!("B2={}", b2_path.display());

    let outcome = workspace.xtask(&["counts", "--executable", &b1_exec, "--executable", &b2_exec]);

    assert_eq!(outcome.findings(), vec![finding("over-limit", "F1.parses")]);
    assert!(
        outcome
            .stdout
            .contains("C6.seals: not run yet, limit 1, until #1646 builds its path"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn a_row_not_run_yet_cannot_be_planted() {
    let (workspace, _) = workspace("8", &benchmark(&[("default", 104)], false));
    let b2_path = executable_script(&workspace, "B2.sh", &b2_benchmark("none", 0));
    let b2_exec = format!("B2={}", b2_path.display());

    let outcome = workspace.xtask(&["counts", "--executable", &b2_exec, "--plant", "C6.seals"]);

    assert_eq!(outcome.code, 2, "{}", outcome.stdout);
    assert!(outcome.stderr.contains("#1646"), "{}", outcome.stderr);
}

#[test]
fn a_row_not_run_yet_missing_from_the_register_reaches_no_verdict() {
    let (workspace, _) = workspace("8", &benchmark(&[("default", 104)], false));
    let without = register("8").replace("\"C6.seals\"", "\"C6.renamed\"");
    workspace.write(MANIFEST, without.as_bytes());

    let outcome = workspace.xtask(&["counts", "--row", "C6.seals"]);

    assert_eq!(outcome.code, 2, "{}", outcome.stdout);
    assert!(outcome.stderr.contains("C6.seals"), "{}", outcome.stderr);
}

/// The ticket that builds the path cannot leave its row saying it has not run.
#[test]
fn a_benchmark_that_does_the_work_of_a_row_not_run_yet_fails() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        MANIFEST,
        format!("{}{}{}", register("8"), b2_rows(), c3_rows()).as_bytes(),
    );
    let script = b2_benchmark("none", 0).replace(
        "\"C6.acknowledgements\":'$(",
        "\"C6.seals\":1,\"C6.acknowledgements\":'$(",
    );
    let b2_path = executable_script(&workspace, "B2.sh", &script);
    let executable = format!("B2={}", b2_path.display());

    let outcome = workspace.xtask(&["counts", "--executable", &executable]);

    assert_eq!(
        outcome.findings(),
        vec![finding("row-listed-as-not-run", "C6.seals")]
    );
}

#[test]
fn proving_leaves_a_row_not_run_yet_out() {
    let (workspace, b1_exec) = whole_b1(104, "");
    workspace.write(
        MANIFEST,
        format!(
            "{}{}{}{}",
            register("8"),
            other_b1_rows(),
            b2_rows(),
            c3_rows()
        )
        .as_bytes(),
    );
    let b2_path = executable_script(&workspace, "B2.sh", &b2_benchmark_prove());
    let b2_exec = format!("B2={}", b2_path.display());

    let outcome = workspace.xtask(&[
        "counts",
        "--executable",
        &b1_exec,
        "--executable",
        &b2_exec,
        "--prove",
    ]);

    assert_eq!(
        (outcome.code, outcome.findings()),
        (0, vec![]),
        "{}",
        outcome.stderr
    );
    assert!(
        outcome.stdout.contains("C6.seals: not run yet"),
        "{}",
        outcome.stdout
    );
}

/// B2's rows, as the register holds them: C1's per command or per event, C2's
/// per read or per document read, C2's two rows whose reads are not built yet,
/// C7's walks, opening commands and tasks per page opened, C4's per navigation, and C5's
/// per request, pause or refusal, and C6's per Live view frame.
fn b2_rows() -> String {
    rows_toml(&[
        ("C1.encodes", "B2", Some("1"), "after #1583"),
        ("C1.sends", "B2", Some("1"), "after #1583"),
        ("C1.file_opens", "B2", Some("0"), "2"),
        ("C1.log_sends_off", "B2", Some("0"), "1"),
        ("C1.event_visits", "B2", Some("1"), "1"),
        ("C1.pending_orphans", "B2", Some("0"), "0"),
        ("C1.event_decodes", "B2", Some("1"), "1"),
        ("C1.decodes", "B2", Some("1"), "1"),
        ("C1.page_events_no_listener", "B2", Some("0"), "0"),
        ("C2.commands", "B2", Some("1"), "2"),
        ("C2.world_creations", "B2", Some("0"), "1"),
        ("C2.document_worlds", "B2", Some("1"), "2"),
        ("C2.serialization_commands", "B2", Some("2"), "2"),
        ("C2.read_commands", "B2", Some("1"), "2"),
        ("C2.owner_round_trips", "B2", Some("1"), "1"),
        ("C2.closed_root_commands", "B2", Some("3"), "2"),
        ("C2.live_view_commands", "B2", None, "not run yet (#1683)"),
        ("C7.pool_walks", "B2", Some("0"), "after #1583"),
        ("C7.opening_commands", "B2", None, "12"),
        ("C7.stealth_setup_commands", "B2", None, "0"),
        ("C7.contexts_created", "B2", Some("1"), "1"),
        ("C7.page_tasks", "B2", None, "11"),
        ("C7.runner_registrations", "B2", Some("1"), "1"),
        ("C7.release_commands", "B2", Some("0"), "0"),
        ("C7.hop_pages_opened", "B2", Some("0"), "0"),
        ("C7.hop_commands", "B2", Some("4"), "4"),
        ("C7.hop_pauses", "B2", Some("2"), "2"),
        ("C7.relay_auth_pages", "B2", Some("1"), "1"),
        ("C7.cache_digests", "B2", Some("0"), "0"),
        ("C4.detection_reads", "B2", Some("1"), "4"),
        ("C4.compilations", "B2", Some("0"), "1"),
        ("C4.script_compilations", "B2", Some("0"), "after #1583"),
        ("C4.provenance_entries", "B2", Some("1"), "1.334"),
        ("C5.fetch_messages_no_rule", "B2", Some("0"), "0"),
        ("C5.pauses_at_defaults", "B2", None, "1.5"),
        ("C5.spawns", "B2", Some("0"), "0"),
        ("C5.file_opens", "B2", Some("0"), "2"),
        ("C5.matches", "B2", Some("1"), "after #1583"),
        ("C5.answers", "B2", Some("1"), "after #1583"),
        ("C5.compilations", "B2", Some("0"), "after #1583"),
        ("C5.entries", "B2", Some("1"), "after #1583"),
        ("C5.observed_body_reads", "B2", Some("1"), "1"),
        ("C5.cache_lookups", "B2", Some("1"), "1"),
        ("C5.cache_file_opens", "B2", Some("1"), "1"),
        ("C5.cache_body_writes", "B2", Some("1"), "1"),
        ("C5.body_reads", "B2", Some("1"), "1"),
        ("C5.charset_refetches", "B2", Some("1"), "1"),
        ("C6.file_opens", "B2", Some("0"), "0"),
        ("C6.compilations", "B2", Some("0"), "0"),
        ("C6.spawns", "B2", Some("0"), "0"),
        ("C6.acknowledgements", "B2", Some("1"), "1"),
    ])
}

/// A stand-in of B2 over 20 commands, 4 reads, 2 documents, 2 serializations,
/// 4 fields' reads, 1 page opened in 1 Session,
/// 4 requests paused 6 times, 2 of them refused, one check and attempt of each
/// action kind, 3 navigations, 10 events and 2 Live view frames, each row at
/// its limit, which counts `extra` more of `planted` when told to plant it.
fn b2_benchmark(planted: &str, extra: u64) -> String {
    let counts = [
        ("C1.encodes", 20),
        ("C1.sends", 20),
        ("C1.file_opens", 30),
        ("C1.log_sends_off", 20),
        ("C1.event_visits", 10),
        ("C1.pending_orphans", 0),
        ("C1.event_decodes", 10),
        ("C1.decodes", 20),
        ("C1.page_events_no_listener", 0),
        ("C2.commands", 8),
        ("C2.world_creations", 4),
        ("C2.document_worlds", 4),
        ("C2.serialization_commands", 4),
        ("C2.read_commands", 8),
        ("C2.owner_round_trips", 4),
        ("C7.pool_walks", 0),
        ("C7.opening_commands", 12),
        ("C7.stealth_setup_commands", 0),
        ("C7.contexts_created", 0),
        ("C7.page_tasks", 11),
        ("C7.runner_registrations", 1),
        ("C7.release_commands", 0),
        ("C7.hop_pages_opened", 0),
        ("C7.hop_commands", 4),
        ("C7.hop_pauses", 2),
        ("C7.relay_auth_pages", 1),
        ("C7.cache_digests", 0),
        ("C5.fetch_messages_no_rule", 0),
        ("C5.pauses_at_defaults", 6),
        ("C5.spawns", 0),
        ("C5.file_opens", 4),
        ("C5.matches", 4),
        ("C5.answers", 6),
        ("C5.compilations", 0),
        ("C5.entries", 2),
        ("C5.observed_body_reads", 2),
        ("C2.closed_root_commands", 2),
        ("C5.cache_lookups", 4),
        ("C5.cache_file_opens", 1),
        ("C5.cache_body_writes", 1),
        ("C5.body_reads", 1),
        ("C5.charset_refetches", 2),
        ("C3.script_sends", 1),
        ("C3.check_commands", 1),
        ("C3.commands.click", 6),
        ("C3.commands.fill", 2),
        ("C3.commands.press", 4),
        ("C3.commands.human_input", 0),
        ("C3.commands.human_typing", 0),
        ("C3.commands.scroll_collect", 1),
        ("C3.commands.click_to_enqueue", 5),
        ("C3.owner_round_trips", 5),
        ("C4.detection_reads", 12),
        ("C4.compilations", 0),
        ("C4.script_compilations", 0),
        ("C4.provenance_entries", 4),
        ("C6.file_opens", 0),
        ("C6.compilations", 0),
        ("C6.spawns", 0),
        ("C6.acknowledgements", 2),
    ]
    .iter()
    .map(|(row, count)| format!("\"{row}\":'$(({count} + $(planted {row})))'"))
    .collect::<Vec<_>>()
    .join(",");
    format!(
        "#!/bin/sh\nplant=$2\n\
         planted() {{ if [ \"$1\" = \"$plant\" ] && [ \"$1\" = {planted} ]; then echo {extra}; else echo 0; fi; }}\n\
         echo '{{\"cell\":\"default\",\"units\":{{\"commands\":20,\"reads\":4,\"documents\":2,\"serializations\":2,\"field_reads\":4,\"pages_opened\":1,\"pages_released\":1,\"hops\":1,\"no_listener_pages\":1,\"sessions_opened\":1,\"launches\":1,\"requests\":4,\"no_rule_requests\":4,\"default_requests\":4,\"pauses\":6,\"refusals\":2,\"observed_responses\":2,\"closed_root_reads\":1,\"hits\":1,\"stored_responses\":1,\"recorded_responses\":1,\"checks\":1,\"click_attempts\":1,\"fill_attempts\":1,\"press_attempts\":1,\"human_input_attempts\":0,\"human_typing_chars\":0,\"scroll_collect_attempts\":1,\"click_to_enqueue_attempts\":1,\"attempts\":5,\"navigations\":3,\"events\":10,\"frames\":2}},\"counts\":{{{counts}}}}}'\n"
    )
}

fn b2_benchmark_prove() -> String {
    b2_benchmark("none", 0).replace(
        "if [ \"$1\" = \"$plant\" ] && [ \"$1\" = none ]; then echo 0;",
        "if [ \"$1\" = \"$plant\" ]; then echo 20;",
    )
}

/// Every F3 row, in what a benchmark prints and the register holds.
const FRONTIER_ROWS: [&str; 26] = [
    "F3.invariant_reads",
    "F3.invariant_reads.hop",
    "F3.invariant_reads.sitemap",
    "F3.compilations",
    "F3.compilations.hop",
    "F3.compilations.sitemap",
    "F3.compilations.payload",
    "F3.prepares",
    "F3.prepares.hop",
    "F3.prepares.sitemap",
    "F3.transactions",
    "F3.transactions.hop",
    "F3.transactions.sitemap",
    "F3.payload_serializations",
    "F3.validations",
    "F3.actor_round_trips",
    "F3.second_copy_round_trips",
    "F3.politeness_read_round_trips",
    "F3.hop_round_trips",
    "F3.hop_round_trips.end",
    "F3.in_flight_serializations",
    "F3.lease_reads",
    "F3.lease_reads.spilled",
    "F3.state_reads",
    "F3.revisits_due_window_reads",
    "F3.counted_work_constructions",
];

/// The register's F3 rows, each with the limit 1.
fn frontier_register() -> String {
    let entries: Vec<(&str, &str, Option<&str>, &str)> = FRONTIER_ROWS
        .iter()
        .map(|row| (*row, "B1", Some("99"), "1"))
        .collect();
    format!("version = 1\n\n{}", rows_toml(&entries))
}

/// A benchmark that prints every F3 count, each outcome one unit and each
/// count 1, except `counted`, whose count is 5.
fn frontier_benchmark(counted: &str) -> String {
    let counts: Vec<String> = FRONTIER_ROWS
        .iter()
        .map(|name| format!("\"{name}\":{}", if *name == counted { 5 } else { 1 }))
        .collect();
    format!(
        "#!/bin/sh\necho '{{\"cell\":\"default\",\"units\":{{\"links_batches\":1,\"hops\":1,\"chains\":1,\"sitemaps\":1,\"payloads\":1,\"attempts_ended\":1,\"second_copies\":1,\"added_pages\":1,\"batched_leases\":1,\"spilled_leases\":1,\"held_links_batches\":1,\"revisits\":1}},\"counts\":{{{}}}}}'\n",
        counts.join(",")
    )
}

/// A hop's work is its own row: over its limit it fails, divided by its hops
/// and not by the batches.
#[test]
fn a_hops_work_fails_its_own_row_divided_by_its_hops() {
    let (workspace, executable) = workspace("1", &frontier_benchmark("F3.compilations.hop"));
    workspace.write(MANIFEST, frontier_register().as_bytes());

    let outcome = workspace.xtask(&["counts", "--path", "F3", "--executable", &executable]);

    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    assert_eq!(
        outcome.findings(),
        vec![finding("over-limit", "F3.compilations.hop")]
    );
    assert!(
        outcome
            .stdout
            .contains("F3.compilations.hop [default]: 5 per hop, limit 1 (5 over 1)"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome
            .stdout
            .contains("5 per hop in the cell `default`, over its limit of 1"),
        "{}",
        outcome.stdout
    );
}

/// Every outcome at its limit passes, and each of the six rows is printed.
#[test]
fn the_frontiers_rows_pass_at_their_limit_and_each_is_printed() {
    let (workspace, executable) = workspace("1", &frontier_benchmark("none"));
    workspace.write(MANIFEST, frontier_register().as_bytes());

    let outcome = workspace.xtask(&["counts", "--path", "F3", "--executable", &executable]);

    assert_eq!(
        (outcome.code, outcome.findings()),
        (0, vec![]),
        "{}",
        outcome.stderr
    );
    for row in [
        "F3.invariant_reads [default]: 1 per links batch",
        "F3.compilations [default]",
        "F3.prepares [default]",
        "F3.transactions [default]",
        "F3.payload_serializations [default]",
        "F3.validations [default]",
    ] {
        assert!(outcome.stdout.contains(row), "{row}: {}", outcome.stdout);
    }
}

/// A plant reaches only its own row's family: B1's benchmark knows no plant of
/// B2's row, and fails when asked for one.
#[test]
fn a_plant_goes_to_the_family_of_its_row_alone() {
    let (workspace, _) = whole_b1(104, "");
    workspace.write(
        MANIFEST,
        format!(
            "{}{}{}{}",
            register("8"),
            other_b1_rows(),
            b2_rows(),
            c3_rows()
        )
        .as_bytes(),
    );
    let b1 = "#!/bin/sh\n[ -n \"$1\" ] && exit 3\nexec \"$(dirname \"$0\")/benchmark.sh\"\n";
    let b2 = b2_benchmark("C1.sends", 20);
    let executables: Vec<String> = [("B1", b1), ("B2", b2.as_str())]
        .iter()
        .map(|(family, script)| {
            let path = executable_script(&workspace, &format!("{family}.sh"), script);
            format!("{family}={}", path.display())
        })
        .collect();

    let outcome = workspace.xtask(&[
        "counts",
        "--executable",
        &executables[0],
        "--executable",
        &executables[1],
        "--plant",
        "C1.sends",
    ]);

    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    assert_eq!(outcome.findings(), vec![finding("over-limit", "C1.sends")]);
    assert!(
        outcome
            .stdout
            .contains("C6.seals: not run yet, limit 1, until #1646 builds its path"),
        "{}",
        outcome.stdout
    );
}

/// C6's rows on a stand-in of B2: they divide by the frames the default
/// cell's viewer got, a cell with no viewer has no frame and must do none of
/// a frame's work, and the relayed frame's row is held as not run.
#[rstest]
#[case::each_within_its_limit("none", 0, &[])]
#[case::an_acknowledgement_more_per_frame("C6.acknowledgements", 1, &["C6.acknowledgements"])]
#[case::a_file_opened_with_no_viewer("C6.file_opens", 1, &["C6.file_opens"])]
fn live_view_rows_divide_by_the_frames_its_viewer_got(
    #[case] plant: &str,
    #[case] code: i32,
    #[case] over: &[&str],
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        MANIFEST,
        format!("{}{}", register("8"), b2_rows()).as_bytes(),
    );
    let b2 = executable_script(
        &workspace,
        "B2.sh",
        "#!/bin/sh\nacknowledgements=4\nopens=0\n\
         [ \"$2\" = C6.acknowledgements ] && acknowledgements=5\n\
         [ \"$2\" = C6.file_opens ] && opens=1\n\
         echo '{\"cell\":\"default\",\"units\":{\"frames\":4},\"counts\":{\"C6.file_opens\":0,\"C6.compilations\":0,\"C6.spawns\":0,\"C6.acknowledgements\":'$acknowledgements'}}'\n\
         echo '{\"cell\":\"no_viewer\",\"units\":{\"frames\":0},\"counts\":{\"C6.file_opens\":'$opens',\"C6.compilations\":0,\"C6.spawns\":0,\"C6.acknowledgements\":0}}'\n",
    );
    let executable = format!("B2={}", b2.display());
    let mut arguments = vec!["counts", "--path", "C6", "--executable", &executable];
    if plant != "none" {
        arguments.extend(["--plant", plant]);
    }

    let outcome = workspace.xtask(&arguments);

    assert_eq!(outcome.code, code, "{}\n{}", outcome.stdout, outcome.stderr);
    assert_eq!(
        outcome.findings(),
        over.iter()
            .map(|row| finding("over-limit", row))
            .collect::<Vec<_>>()
    );
    let held = [
        "C6.acknowledgements [default]: 1 per frame, limit 1 (4 over 4)",
        "C6.file_opens [no_viewer]: no frames in this cell",
    ];
    let lines = if plant == "none" { &held[..] } else { &[] };
    for line in lines
        .iter()
        .chain(&["C6.seals: not run yet, limit 1, until #1646 builds its path"])
    {
        assert!(outcome.stdout.contains(line), "{line}\n{}", outcome.stdout);
    }
}

/// C2's rows on a stand-in of B2: its read rows divide by the reads or the
/// documents read, and its rows not run yet are held as they stand, a ratchet
/// with no figure included.
#[test]
fn page_read_rows_divide_by_their_reads_and_a_ratchet_not_run_yet_passes() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(MANIFEST, format!("version = 1\n\n{}", b2_rows()).as_bytes());
    let path = executable_script(&workspace, "B2.sh", &b2_benchmark("C2.document_worlds", 1));
    let executable = format!("B2={}", path.display());

    let held = workspace.xtask(&["counts", "--path", "C2", "--executable", &executable]);
    let planted = workspace.xtask(&[
        "counts",
        "--path",
        "C2",
        "--executable",
        &executable,
        "--plant",
        "C2.document_worlds",
    ]);

    assert_eq!((held.code, held.findings()), (0, vec![]), "{}", held.stderr);
    for line in [
        "C2.commands [default]: 2 per read, limit 2 (8 over 4)",
        "C2.document_worlds [default]: 2 per document, limit 2 (4 over 2)",
        "C2.serialization_commands [default]: 2 per serialization, limit 2 (4 over 2)",
        "C2.read_commands [default]: 2 per field_read, limit 2 (8 over 4)",
        "C2.closed_root_commands [default]: 2 per closed-root read, limit 2 (2 over 1)",
        "C2.live_view_commands: not run yet, a ratchet with no figure yet, until #1683 builds its path",
    ] {
        assert!(held.stdout.contains(line), "{line}\n{}", held.stdout);
    }
    assert_eq!(
        planted.findings(),
        vec![finding("over-limit", "C2.document_worlds")]
    );
}

/// A register of F2's rows, each of contract 1, and a benchmark printing them
/// with no Effect, whose plant of `F2.effect_syncs` counts one each page.
fn effectless() -> (Workspace, String) {
    let rows = [
        "F2.transactions",
        "F2.transactions.run",
        "F2.syncs",
        "F2.syncs.run",
        "F2.prepares",
        "F2.writer_reads",
        "F2.page_waits",
        "F2.page_waits.full",
        "F2.batches",
        "F2.evidence_reads",
        "F2.admission_evidence",
        "F2.page_learning",
        "F2.learning_off_evidence",
        "F2.configuration_reads",
        "F2.configuration_reads.engine",
        "F2.prunes",
        "F2.effect_syncs",
    ];
    let entries: Vec<(&str, &str, Option<&str>, &str)> = rows
        .iter()
        .map(|row| (*row, "B1", Some("1"), "after #1583"))
        .collect();
    let register = format!("version = 1\n\n{}", rows_toml(&entries));
    let line = "{\"cell\":\"default\",\"units\":{\"pages\":13,\"added_pages\":6,\"attempts\":13,\"runs\":1,\"engines\":1,\"effects\":0,\"batched_pages\":13,\"full_pages\":0,\"learning_off_pages\":0},\"counts\":{\"F2.transactions\":13,\"F2.transactions.run\":1,\"F2.syncs\":13,\"F2.syncs.run\":1,\"F2.prepares\":0,\"F2.writer_reads\":0,\"F2.page_waits\":0,\"F2.page_waits.full\":0,\"F2.batches\":1,\"F2.evidence_reads\":0,\"F2.admission_evidence\":0,\"F2.page_learning\":0,\"F2.learning_off_evidence\":0,\"F2.configuration_reads\":1,\"F2.configuration_reads.engine\":1,\"F2.prunes\":0,\"F2.effect_syncs\":'$extra'}}";
    let script =
        format!("#!/bin/sh\nextra=0\n[ \"$2\" = F2.effect_syncs ] && extra=13\necho '{line}'\n");
    let (workspace, executable) = workspace("8", &script);
    workspace.write(MANIFEST, register.as_bytes());
    (workspace, executable)
}

/// A row whose unit the fixture has none of, such as an Effect's until the
/// Effect journal lands: nothing done passes and says so, and a planted unit
/// still fails, naming the row.
#[test]
fn a_row_with_no_units_passes_at_zero_and_fails_when_planted() {
    let (workspace, executable) = effectless();

    let clean = workspace.xtask(&["counts", "--path", "F2", "--executable", &executable]);
    let planted = workspace.xtask(&[
        "counts",
        "--path",
        "F2",
        "--plant",
        "F2.effect_syncs",
        "--executable",
        &executable,
    ]);

    assert_eq!(
        (clean.code, clean.findings()),
        (0, vec![]),
        "{}",
        clean.stderr
    );
    assert!(
        clean
            .stdout
            .contains("F2.effect_syncs [default]: no effects in this cell"),
        "{}",
        clean.stdout
    );
    assert_eq!(planted.code, 1, "{}", planted.stderr);
    assert_eq!(
        planted.findings(),
        vec![finding("over-limit", "F2.effect_syncs")]
    );
    assert!(
        planted
            .stdout
            .contains("13 with no effects in the cell `default`, over its limit of 1"),
        "{}",
        planted.stdout
    );
}

/// A feature off may take a row's whole outcome away: it has no figure then,
/// and fails nothing.
#[test]
fn a_feature_off_that_removes_the_outcome_has_no_figure() {
    let script = "#!/bin/sh\n\
         echo '{\"cell\":\"default\",\"units\":{\"pages\":13},\"counts\":{\"F1.parses\":104}}'\n\
         echo '{\"cell\":\"a_feature_off\",\"units\":{\"pages\":0},\"counts\":{\"F1.parses\":0}}'\n";
    let (workspace, executable) = workspace("8", script);

    let outcome = workspace.xtask(&["counts", "--row", "F1.parses", "--executable", &executable]);

    assert_eq!(
        (outcome.code, outcome.findings()),
        (0, vec![]),
        "{}",
        outcome.stderr
    );
    assert!(
        outcome
            .stdout
            .contains("F1.parses [a_feature_off]: no pages"),
        "{}",
        outcome.stdout
    );
}

/// C3's rows as the register holds them: `C3.commands` carries a figure per
/// action kind, each its own limit.
fn c3_rows() -> String {
    rows_toml(&[
        ("C3.script_sends", "B2", Some("0"), "1"),
        ("C3.check_commands", "B2", Some("1"), "after #1583"),
        (
            "C3.commands",
            "B2",
            None,
            "{ by_kind = { click = 6, click_to_enqueue = 5, fill = 2, press = 4, human_input = 15, human_typing = 4, scroll_collect = 1 } }",
        ),
        ("C3.owner_round_trips", "B2", Some("1"), "1"),
    ])
}

/// A B2 benchmark over 3 checks and one attempt of each kind, its click's
/// commands `click`.
fn c3_benchmark(workspace: &Workspace, click: u64) -> String {
    let path = executable_script(
        workspace,
        "B2.sh",
        &format!(
            "#!/bin/sh\necho '{{\"cell\":\"default\",\"units\":{{\"commands\":20,\"checks\":3,\"click_attempts\":1,\"fill_attempts\":1,\"press_attempts\":1,\"human_input_attempts\":0,\"human_typing_chars\":0,\"scroll_collect_attempts\":1,\"click_to_enqueue_attempts\":1}},\"counts\":{{\"C3.script_sends\":3,\"C3.check_commands\":3,\"C3.commands.click\":{click},\"C3.commands.fill\":2,\"C3.commands.press\":4,\"C3.commands.human_input\":0,\"C3.commands.human_typing\":0,\"C3.commands.scroll_collect\":1,\"C3.commands.click_to_enqueue\":5}}}}'\n"
        ),
    );
    format!("B2={}", path.display())
}

/// Each action kind's figure of `C3.commands` is held to its own first
/// figure, and named by its kind.
#[rstest]
#[case::each_kind_at_its_figure(6, 0, &[])]
#[case::a_click_over_its_figure(7, 1, &["C3.commands.click"])]
fn each_action_kind_is_held_to_its_own_figure(
    #[case] click: u64,
    #[case] code: i32,
    #[case] over: &[&str],
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        MANIFEST,
        format!("{}{}", register("8"), c3_rows()).as_bytes(),
    );
    let executable = c3_benchmark(&workspace, click);

    let outcome = workspace.xtask(&[
        "counts",
        "--row",
        "C3.commands",
        "--executable",
        &executable,
    ]);

    assert_eq!(outcome.code, code, "{}\n{}", outcome.stdout, outcome.stderr);
    assert_eq!(
        outcome.findings(),
        over.iter()
            .map(|row| finding("over-limit", row))
            .collect::<Vec<_>>()
    );
    assert!(
        outcome
            .stdout
            .contains("C3.commands.fill [default]: 2 per fill_attempt, limit 2 (2 over 1)"),
        "{}",
        outcome.stdout
    );
}

/// The rows of the extraction path (spec #2164): its hand-offs, which the
/// register puts on two families with a figure for each, its clean-up's
/// instructions, its selectors' compilations' and its generic set's build's.
fn extraction_rows() -> String {
    let mut out = rows_toml(&[
        (
            "F1.analysis_handoffs",
            "B1, B4",
            Some("1"),
            "{ by_family = { B1 = 2, B4 = 3 } }",
        ),
        ("F1.analysis_handoffs.handler", "B1", None, "0"),
    ]);
    for id in [
        "F1.clean_up_instructions",
        "F1.selector_compilation_instructions",
        "F1.generic_set_instructions",
    ] {
        out.push_str(&row_toml(
            id,
            "B4",
            "{ text = \"no cap (ratchet)\" }",
            "{ value = 1000 }",
            "enforced",
            "0.005",
        ));
    }
    out
}

/// A benchmark of `family` whose default cell counts `handoffs` hand-offs
/// over 13 pages, and `instructions` in the clean-up over one page and in
/// the selectors' compilations and the generic set's build over one crawl.
fn extraction_benchmark(
    workspace: &Workspace,
    family: &str,
    handoffs: u64,
    instructions: u64,
) -> String {
    // B1 also counts a handler's own hand-offs, a row of B1's alone.
    let handler = if family == "B1" {
        ",\"F1.analysis_handoffs.handler\":0"
    } else {
        ""
    };
    let path = executable_script(
        workspace,
        &format!("{family}.sh"),
        &format!(
            "#!/bin/sh\necho '{{\"cell\":\"default\",\"units\":{{\"pages\":13,\"callgrind_pages\":1,\"callgrind_crawls\":1}},\"counts\":{{\"F1.analysis_handoffs\":{handoffs},\"F1.clean_up_instructions\":{instructions},\"F1.selector_compilation_instructions\":{instructions},\"F1.generic_set_instructions\":{instructions}{handler}}}}}'\n"
        ),
    );
    format!("{family}={}", path.display())
}

/// A row the register puts on two families, with a figure for each, is
/// counted on both, each held to its own family's figure: B1's two
/// hand-offs a page pass B1's 2, B4's three its 3, and B1 at B4's figure
/// fails.
#[rstest]
#[case::each_at_its_figure(26, 0, &[])]
#[case::b1_at_b4s_figure(39, 1, &["F1.analysis_handoffs"])]
fn a_row_two_families_count_is_held_on_each_to_its_own_figure(
    #[case] b1: u64,
    #[case] code: i32,
    #[case] over: &[&str],
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        MANIFEST,
        format!("{}{}", register("8"), extraction_rows()).as_bytes(),
    );
    let on_b1 = extraction_benchmark(&workspace, "B1", b1, 0);
    let on_b4 = extraction_benchmark(&workspace, "B4", 39, 0);

    let outcome = workspace.xtask(&[
        "counts",
        "--row",
        "F1.analysis_handoffs",
        "--executable",
        &on_b1,
        "--executable",
        &on_b4,
    ]);

    assert_eq!(outcome.code, code, "{}\n{}", outcome.stdout, outcome.stderr);
    assert_eq!(
        outcome.findings(),
        over.iter()
            .map(|row| finding("over-limit", row))
            .collect::<Vec<_>>()
    );
    assert!(
        outcome
            .stdout
            .contains("F1.analysis_handoffs [default]: 3 per page, limit 3 (39 over 13)"),
        "{}",
        outcome.stdout
    );
    assert_eq!(
        outcome
            .stdout
            .contains("F1.analysis_handoffs [default]: 2 per page, limit 2 (26 over 13)"),
        over.is_empty(),
        "{}",
        outcome.stdout
    );
}

/// A row whose register figure names one cell of a family (#2639): B1 and
/// B4 copy the tree once a page, and B4's `single_attempt` cell twice.
fn tree_copies_row() -> String {
    row_toml(
        "F1.tree_copies",
        "B1, B4",
        "{ max = 1 }",
        "{ by_family = { B1 = 1, B4 = 1 }, by_cell = { \"B4/single_attempt\" = 2 } }",
        "enforced",
        "0",
    )
}

/// A benchmark of `family` that counts each `(cell, copies)` over 13 pages.
fn tree_copies_benchmark(workspace: &Workspace, family: &str, cells: &[(&str, u64)]) -> String {
    let lines: Vec<String> = cells
        .iter()
        .map(|(cell, copies)| {
            format!(
                "echo '{{\"cell\":\"{cell}\",\"units\":{{\"pages\":13}},\"counts\":{{\"F1.tree_copies\":{copies}}}}}'"
            )
        })
        .collect();
    let path = executable_script(
        workspace,
        &format!("{family}.sh"),
        &format!("#!/bin/sh\n{}\n", lines.join("\n")),
    );
    format!("{family}={}", path.display())
}

/// A cell the register names is held to its own figure, and every other
/// cell of its family to the family's: B4's `single_attempt` passes at two
/// copies a page and fails at three, and its default cell fails at two.
#[rstest]
#[case::each_at_its_figure(13, 26, 0)]
#[case::the_named_cell_past_its_figure(13, 39, 1)]
#[case::the_default_cell_at_the_named_cells_figure(26, 26, 1)]
fn a_cell_the_register_names_is_held_to_its_own_figure(
    #[case] default: u64,
    #[case] single_attempt: u64,
    #[case] code: i32,
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        MANIFEST,
        format!("{}{}", register("8"), tree_copies_row()).as_bytes(),
    );
    let on_b1 = tree_copies_benchmark(&workspace, "B1", &[("default", 13)]);
    let on_b4 = tree_copies_benchmark(
        &workspace,
        "B4",
        &[("default", default), ("single_attempt", single_attempt)],
    );

    let outcome = workspace.xtask(&[
        "counts",
        "--row",
        "F1.tree_copies",
        "--executable",
        &on_b1,
        "--executable",
        &on_b4,
    ]);

    assert_eq!(outcome.code, code, "{}\n{}", outcome.stdout, outcome.stderr);
    assert_eq!(
        outcome.findings(),
        if code == 0 {
            Vec::new()
        } else {
            vec![finding("over-limit", "F1.tree_copies")]
        }
    );
    if code == 0 {
        assert!(
            outcome
                .stdout
                .contains("F1.tree_copies [single_attempt]: 2 per page, limit 2 (26 over 13)"),
            "{}",
            outcome.stdout
        );
    }
}

/// The clean-up's instructions, the selectors' compilations' and the generic
/// set's build's are read under Callgrind by B4's own run, and vary a little from run to run: each
/// row is held within the 0.5 % of a figure read under Valgrind (the
/// register's ratchet), and fails past it.
#[rstest]
#[case::within_the_tolerance(1005, 0, false)]
#[case::past_it(1006, 1, true)]
fn b4s_instructions_are_held_within_the_valgrind_tolerance(
    #[case] instructions: u64,
    #[case] code: i32,
    #[case] past: bool,
    #[values(
        "F1.clean_up_instructions",
        "F1.selector_compilation_instructions",
        "F1.generic_set_instructions"
    )]
    row: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        MANIFEST,
        format!("{}{}", register("8"), extraction_rows()).as_bytes(),
    );
    let executable = extraction_benchmark(&workspace, "B4", 39, instructions);

    let outcome = workspace.xtask(&["counts", "--row", row, "--executable", &executable]);

    assert_eq!(outcome.code, code, "{}\n{}", outcome.stdout, outcome.stderr);
    assert_eq!(
        outcome.findings(),
        if past {
            vec![finding("over-limit", row)]
        } else {
            Vec::new()
        }
    );
}

/// A stand-in for B1 under `strace` (ADR 0140's cross-check): it creates a
/// Run-trace folder twice and opens two of its files, the work it counts,
/// syncs twice the file its counting VFS holds, reads a trace file and writes
/// a file outside the trace, which no row counts, then does the bypass it is
/// told to plant, unless `blind`.
#[cfg(target_os = "linux")]
fn traced_benchmark(blind: bool) -> String {
    let bypass = if blind {
        ""
    } else {
        "case \"$3\" in\n\
         open) : >> \"$d/trace/requests.jsonl\" ;;\n\
         directory) mkdir \"$d/trace\" 2>/dev/null ;;\n\
         sync) sync \"$d/run.sqlite\" ;;\n\
         esac\n"
    };
    format!(
        "#!/bin/sh\n\
         [ \"$1\" = --strace ] || exit 3\n\
         d=$(mktemp -d)\n\
         mkdir \"$d/trace\"\n\
         : >> \"$d/trace/requests.jsonl\"\n\
         mkdir \"$d/trace\" 2>/dev/null\n\
         : >> \"$d/trace/provenance.jsonl\"\n\
         : > \"$d/run.sqlite\"\n\
         sync \"$d/run.sqlite\"\n\
         sync --data \"$d/run.sqlite\"\n\
         cat \"$d/trace/requests.jsonl\" > /dev/null\n\
         {bypass}\
         echo '{{\"cell\":\"default\",\"units\":{{\"pages\":13}},\"counts\":{{\"E5.run_file_opens\":2,\"E5.file_opens\":1,\"C1.file_opens\":1,\"F2.syncs\":2}},\"vfs_files\":[\"'$d'/run.sqlite\"]}}'\n\
         rm -rf \"$d\"\n"
    )
}

#[cfg(target_os = "linux")]
fn traced_workspace(blind: bool) -> (Workspace, String) {
    let workspace = Workspace::from_fixture("empty");
    let path = executable_script(&workspace, "benchmark.sh", &traced_benchmark(blind));
    (workspace, format!("B1={}", path.display()))
}

/// What `strace` sees of the Run trace's folders and files and of the counted
/// files' syncs is what the counters counted: the cell passes, printing both.
#[cfg(target_os = "linux")]
#[test]
fn the_strace_cell_passes_when_strace_sees_what_the_counters_count() {
    let (workspace, executable) = traced_workspace(false);

    let outcome = workspace.xtask(&["counts", "--strace", "--executable", &executable]);

    assert_eq!(
        (outcome.code, outcome.findings()),
        (0, vec![]),
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    for line in [
        "B1 opens and folders: strace 4, counted 4 (E5.run_file_opens, E5.file_opens, C1.file_opens)",
        "B1 syncs: strace 2, counted 2 (F2.syncs)",
    ] {
        assert!(outcome.stdout.contains(line), "{line}: {}", outcome.stdout);
    }
}

/// A sync the benchmark's own setup does, such as its Limit's, through a
/// counting VFS of its own, is counted beside the row's: no row's work, and
/// still no bypass.
#[cfg(target_os = "linux")]
#[test]
fn the_fixtures_own_counted_syncs_are_no_bypass() {
    let workspace = Workspace::from_fixture("empty");
    let script = "#!/bin/sh\n\
         d=$(mktemp -d)\n\
         : > \"$d/usage-ledger.sqlite\"\n\
         sync \"$d/usage-ledger.sqlite\"\n\
         sync \"$d/usage-ledger.sqlite\"\n\
         echo '{\"cell\":\"default\",\"units\":{},\"counts\":{\"F2.syncs\":1},\"setup_syncs\":1,\"vfs_files\":[\"'$d'/usage-ledger.sqlite\"]}'\n\
         rm -rf \"$d\"\n";
    let path = executable_script(&workspace, "benchmark.sh", script);

    let outcome = workspace.xtask(&[
        "counts",
        "--strace",
        "--executable",
        &format!("B1={}", path.display()),
    ]);

    assert_eq!(
        (outcome.code, outcome.findings()),
        (0, vec![]),
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert!(
        outcome
            .stdout
            .contains("B1 syncs: strace 2, counted 2 (F2.syncs, and 1 of the fixture's setup)"),
        "{}",
        outcome.stdout
    );
}

/// A raw open, folder creation or sync beside what the counters see fails
/// the cell, naming the family and the work strace saw more of.
#[cfg(target_os = "linux")]
#[rstest]
#[case::a_raw_open(
    "open",
    "B1.opens",
    "strace saw 5 Run-trace opens and folder creations, the counters 4"
)]
#[case::a_raw_folder_creation(
    "directory",
    "B1.opens",
    "strace saw 5 Run-trace opens and folder creations, the counters 4"
)]
#[case::a_raw_sync(
    "sync",
    "B1.syncs",
    "strace saw 3 syncs of the counted files, the counters 2"
)]
fn a_planted_bypass_fails_the_strace_cell(
    #[case] bypass: &str,
    #[case] subject: &str,
    #[case] message: &str,
) {
    let (workspace, executable) = traced_workspace(false);

    let outcome = workspace.xtask(&[
        "counts",
        "--strace",
        "--executable",
        &executable,
        "--bypass",
        bypass,
    ]);

    assert_eq!(outcome.code, 1, "{}\n{}", outcome.stdout, outcome.stderr);
    assert_eq!(outcome.findings(), vec![finding("strace-differs", subject)]);
    assert!(outcome.stdout.contains(message), "{}", outcome.stdout);
}

/// Proving plants each bypass in turn and passes only when each fails the
/// cell; a benchmark blind to its bypasses fails, naming each.
#[cfg(target_os = "linux")]
#[rstest]
#[case::each_bypass_caught(false, 0, &[])]
#[case::a_benchmark_blind_to_its_bypasses(true, 1, &["B1.open", "B1.directory", "B1.sync"])]
fn proving_the_strace_cell_plants_each_bypass(
    #[case] blind: bool,
    #[case] code: i32,
    #[case] blind_to: &[&str],
) {
    let (workspace, executable) = traced_workspace(blind);

    let outcome = workspace.xtask(&["counts", "--strace", "--prove", "--executable", &executable]);

    assert_eq!(outcome.code, code, "{}\n{}", outcome.stdout, outcome.stderr);
    let expected: Vec<_> = blind_to
        .iter()
        .map(|subject| finding("strace-blind", subject))
        .collect();
    assert_eq!(outcome.findings(), expected);
    if !blind {
        assert!(
            outcome.stdout.contains("B1 sync: one planted bypass fails"),
            "{}",
            outcome.stdout
        );
    }
}

/// Without `strace` a local run lists the cell as skipped, with its reason,
/// as ADR 0061 asks; CI runs every part, so there it fails.
#[cfg(target_os = "linux")]
#[rstest]
#[case::locally(None, 0)]
#[case::in_ci(Some("true"), 2)]
fn without_strace_the_cell_lists_itself_as_skipped(#[case] ci: Option<&str>, #[case] code: i32) {
    let (workspace, executable) = traced_workspace(false);
    let empty = workspace.path().join("no-tools");
    std::fs::create_dir(&empty).unwrap();
    let mut variables = vec![("PATH", empty.as_os_str())];
    if let Some(ci) = ci {
        variables.push(("CI", std::ffi::OsStr::new(ci)));
    }

    let outcome = workspace.xtask_with_env(
        &["counts", "--strace", "--executable", &executable],
        &variables,
    );

    assert_eq!(outcome.code, code, "{}\n{}", outcome.stdout, outcome.stderr);
    if ci.is_some() {
        assert!(
            outcome
                .stderr
                .contains("strace is not installed on this host, and CI runs every part"),
            "{}",
            outcome.stderr
        );
    } else {
        assert!(
            outcome
                .stderr
                .contains("skipped: xtask counts --strace (strace is not installed on this host)"),
            "{}",
            outcome.stderr
        );
        assert!(
            workspace
                .read_text("target/skipped.txt")
                .contains("xtask counts --strace: skipped, strace is not installed on this host"),
        );
    }
}

/// Control #7 (`X-09`): in Linux `quiet-window` T3 (or when
/// `GOODFETCH_COUNTS_REQUIRE_STRACE=1` is set), missing `strace` must fail
/// closed instead of silently skipping with exit 0.
#[cfg(target_os = "linux")]
#[rstest]
#[case::explicit_require("GOODFETCH_COUNTS_REQUIRE_STRACE", "1")]
#[case::t3_quiet_window("GOODFETCH_T3_MODE", "quiet-window")]
fn without_strace_strict_t3_enforcement_fails_closed_on_linux(
    #[case] env_key: &str,
    #[case] env_val: &str,
) {
    let (workspace, executable) = traced_workspace(false);
    let empty = workspace.path().join("no-tools");
    std::fs::create_dir(&empty).unwrap();
    let variables = vec![
        ("PATH", empty.as_os_str()),
        (env_key, std::ffi::OsStr::new(env_val)),
    ];

    let outcome = workspace.xtask_with_env(
        &["counts", "--strace", "--executable", &executable],
        &variables,
    );

    assert_ne!(
        outcome.code, 0,
        "missing strace under {env_key}={env_val} must fail closed:\n{}\n{}",
        outcome.stdout, outcome.stderr
    );
    assert!(
        outcome
            .stderr
            .contains("strace is not installed on this host"),
        "{}",
        outcome.stderr
    );
}

/// Off Linux there is no `strace`: the cell lists itself as skipped and
/// passes; the merge gate runs it in the Linux CI image.
#[cfg(not(target_os = "linux"))]
#[test]
fn off_linux_the_strace_cell_lists_itself_as_skipped() {
    let workspace = Workspace::from_fixture("empty");

    let outcome = workspace.xtask(&["counts", "--strace"]);

    assert_eq!(outcome.code, 0, "{}\n{}", outcome.stdout, outcome.stderr);
    assert!(
        outcome
            .stderr
            .contains("skipped: xtask counts --strace (strace runs on Linux only)"),
        "{}",
        outcome.stderr
    );
}

/// `cargo bench` runs a benchmark in its package's folder, so gungraun's
/// folder is given as an absolute path under the root's `target/`: a
/// relative one would land in the package's own `target/`, outside every
/// build folder Git ignores, and leave the gate's tree unclean.
#[test]
fn gungraun_writes_under_the_roots_target_folder() {
    let script = stand_in_cargo(1000, 5000, 0).replacen(
        "#!/bin/sh\n",
        "#!/bin/sh\necho \"$GUNGRAUN_HOME\" >>\"$PWD/gungraun-homes\"\n",
        1,
    );
    let (workspace, cargo) = valgrind_workspace(&script);

    let outcome = workspace.xtask_with_env(
        &["counts", "--family", "B3", "--valgrind"],
        &[("CARGO", cargo.as_os_str())],
    );

    assert_eq!(outcome.code, 0, "{}\n{}", outcome.stdout, outcome.stderr);
    let homes = workspace.read_text("gungraun-homes");
    let canonical_root = std::fs::canonicalize(workspace.path()).unwrap();
    let expected = canonical_root.join("target/counts/gungraun");
    assert!(!homes.trim().is_empty(), "{homes}");
    assert!(
        homes.lines().all(|home| Path::new(home) == expected),
        "expected {expected:?}, got:\n{homes}"
    );
}

/// `script`, writing first the Callgrind cap it was given, or `unset`, to
/// `at-once` beside itself.
fn writing_its_callgrind_cap(script: &str) -> String {
    script.replacen(
        "#!/bin/sh\n",
        "#!/bin/sh\nprintf '%s' \"${GOODFETCH_COUNTS_CALLGRIND_AT_ONCE-unset}\" > \"$(dirname \"$0\")/at-once\"\n",
        1,
    )
}

/// The cap reaches the benchmark in each mode, by the option or by the
/// variable alone, the option first; without either, the benchmark gets
/// none and keeps its own bound.
#[rstest]
#[case::by_option(&["--callgrind-at-once", "2"], None, "2")]
#[case::by_variable(&[], Some("2"), "2")]
#[case::the_option_over_the_variable(&["--callgrind-at-once", "1"], Some("3"), "1")]
#[case::planted(&["--callgrind-at-once", "2", "--plant", "F1.parses"], None, "2")]
#[case::proving(&["--callgrind-at-once", "2", "--prove"], None, "2")]
#[case::neither(&[], None, "unset")]
fn the_callgrind_cap_reaches_the_benchmark_by_option_or_variable(
    #[case] options: &[&str],
    #[case] variable: Option<&str>,
    #[case] seen: &str,
) {
    let script = writing_its_callgrind_cap(&benchmark(&[("default", 104)], false));
    let (workspace, executable) = workspace("8", &script);
    let mut args = vec!["counts", "--row", "F1.parses", "--executable", &executable];
    args.extend(options);
    let variables: Vec<(&str, &std::ffi::OsStr)> = variable
        .map(|value| ("GOODFETCH_COUNTS_CALLGRIND_AT_ONCE", value.as_ref()))
        .into_iter()
        .collect();

    let outcome = workspace.xtask_with_env(&args, &variables);

    assert_eq!(
        workspace.read_text("at-once"),
        seen,
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
}

/// A cap that is no whole number of 1 or more is refused, by the option or
/// by the variable, before any benchmark runs.
#[rstest]
#[case::zero_by_option(&["--callgrind-at-once", "0"], None, "--callgrind-at-once")]
#[case::zero_by_variable(&[], Some("0"), "GOODFETCH_COUNTS_CALLGRIND_AT_ONCE is `0`, not a whole number of 1 or more")]
#[case::a_word_by_variable(&[], Some("two"), "GOODFETCH_COUNTS_CALLGRIND_AT_ONCE is `two`, not a whole number of 1 or more")]
fn a_callgrind_cap_that_is_no_whole_number_of_one_or_more_is_refused_before_anything_runs(
    #[case] options: &[&str],
    #[case] variable: Option<&str>,
    #[case] said: &str,
) {
    let script = writing_its_callgrind_cap(&benchmark(&[("default", 104)], false));
    let (workspace, executable) = workspace("8", &script);
    let mut args = vec!["counts", "--row", "F1.parses", "--executable", &executable];
    args.extend(options);
    let variables: Vec<(&str, &std::ffi::OsStr)> = variable
        .map(|value| ("GOODFETCH_COUNTS_CALLGRIND_AT_ONCE", value.as_ref()))
        .into_iter()
        .collect();

    let outcome = workspace.xtask_with_env(&args, &variables);

    assert_ne!(outcome.code, 0, "{}", outcome.stdout);
    assert!(outcome.stderr.contains(said), "{}", outcome.stderr);
    assert!(!workspace.path().join("at-once").exists());
}

/// Under `strace` too, the benchmark gets the cap.
#[cfg(target_os = "linux")]
#[test]
fn under_strace_the_callgrind_cap_reaches_the_benchmark() {
    let workspace = Workspace::from_fixture("empty");
    let script = writing_its_callgrind_cap(&traced_benchmark(false));
    let path = executable_script(&workspace, "benchmark.sh", &script);
    let executable = format!("B1={}", path.display());

    let outcome = workspace.xtask(&[
        "counts",
        "--strace",
        "--callgrind-at-once",
        "2",
        "--executable",
        &executable,
    ]);

    assert_eq!(
        workspace.read_text("at-once"),
        "2",
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
}

/// Affine marginal-slope rows (`scaling = "marginal_slope"`) evaluate
/// `(C(N2) - C(N1)) / (N2 - N1)` when the benchmark reports baseline counts
/// and units: a fixed startup intercept `a` does not cause false failures,
/// while a slope `b` over the limit fails cleanly.
#[rstest]
#[case::fixed_intercept_passes(1, 1, 5, 13, 0, &[])]
#[case::slope_over_limit_fails(1, 9, 5, 13, 1, &["F1.selector_compilations"])]
fn marginal_slope_separates_fixed_intercept_from_per_unit_slope(
    #[case] base_count: u64,
    #[case] full_count: u64,
    #[case] base_pages: u64,
    #[case] full_pages: u64,
    #[case] code: i32,
    #[case] over: &[&str],
) {
    let workspace = Workspace::from_fixture("empty");
    let manifest = format!(
        "version = 1\n\n{}",
        rows_toml(&[
            ("F1.selector_compilations", "B1", Some("0"), "0"),
            ("F1.selector_compilations.startup", "B1", Some("1"), "1"),
        ])
    );
    workspace.write(MANIFEST, manifest.as_bytes());
    let script = format!(
        "#!/bin/sh\necho '{{\"cell\":\"default\",\"units\":{{\"pages\":{full_pages},\"engines\":1}},\"counts\":{{\"F1.selector_compilations\":{full_count},\"F1.selector_compilations.startup\":1}},\"baseline_units\":{{\"pages\":{base_pages}}},\"baseline_counts\":{{\"F1.selector_compilations\":{base_count}}}}}'\n"
    );
    let path = executable_script(&workspace, "benchmark.sh", &script);
    let executable = format!("B1={}", path.display());

    let outcome = workspace.xtask(&[
        "counts",
        "--row",
        "F1.selector_compilations",
        "--executable",
        &executable,
    ]);

    assert_eq!(
        (outcome.code, outcome.findings()),
        (
            code,
            over.iter()
                .map(|row| finding("over-limit", row))
                .collect::<Vec<_>>()
        ),
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert!(
        outcome.stdout.contains("marginal slope:"),
        "{}",
        outcome.stdout
    );
}

/// Dedicated `E1.*.websocket` rows hold the `websocket` cell to its own
/// ceiling independently from the `stdio` (`default`, `log_off`) ceiling.
#[test]
fn dedicated_websocket_ceilings_are_checked_independently_from_stdio() {
    let (workspace, cargo) = valgrind_workspace(&stand_in_cargo(1500, 5000, 0));
    let base = b3_register();
    let register = base.replace(
        "id = \"E1.instructions.websocket\"\npath = \"E1\"\nfamily = \"B3\"\nunit = \"units\"\nmetric = \"test metric\"\ntier = \"enforced\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = { text = \"1.10 × the figure after #1577 (ADR 0134)\" }\ntoday = { value = 1000 }",
        "id = \"E1.instructions.websocket\"\npath = \"E1\"\nfamily = \"B3\"\nunit = \"units\"\nmetric = \"test metric\"\ntier = \"enforced\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = { text = \"1.10 × the figure after #1577 (ADR 0134)\" }\ntoday = { value = 2000 }",
    );
    assert_ne!(register, base, "replacement must update websocket ceiling");
    workspace.write(MANIFEST, register.as_bytes());

    let outcome = workspace.xtask_with_env(
        &[
            "counts",
            "--family",
            "B3",
            "--valgrind",
            "--row",
            "E1.instructions",
        ],
        &[("CARGO", cargo.as_os_str())],
    );

    assert_eq!(outcome.code, 1, "{}\n{}", outcome.stdout, outcome.stderr);
    let mut found = outcome.findings();
    found.dedup();
    assert_eq!(
        found,
        vec![
            finding("over-limit", "E1.instructions"),
            finding("over-limit", "E1.instructions.http_rpc"),
        ],
        "only stdio and http_rpc E1.instructions should fail when websocket ceiling is 2000:\n{}",
        outcome.stdout
    );
}

/// Dedicated `E1.*.http_rpc` rows hold the `http_rpc` cell to its own
/// ceiling independently from `stdio` (`default`, `log_off`) and `websocket`.
#[test]
fn dedicated_http_rpc_ceilings_are_checked_independently_from_stdio_and_websocket() {
    let (workspace, cargo) = valgrind_workspace(&stand_in_cargo(1500, 5000, 0));
    let base = b3_register();
    let register = base.replace(
        "id = \"E1.instructions.http_rpc\"\npath = \"E1\"\nfamily = \"B3\"\nunit = \"units\"\nmetric = \"test metric\"\ntier = \"enforced\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = { text = \"1.10 × the figure after #1577 (ADR 0134)\" }\ntoday = { value = 1000 }",
        "id = \"E1.instructions.http_rpc\"\npath = \"E1\"\nfamily = \"B3\"\nunit = \"units\"\nmetric = \"test metric\"\ntier = \"enforced\"\nruns_at = \"counts_fast\"\nscaling = \"marginal_slope\"\ncontract = { text = \"1.10 × the figure after #1577 (ADR 0134)\" }\ntoday = { value = 2000 }",
    );
    assert_ne!(register, base, "replacement must update http_rpc ceiling");
    workspace.write(MANIFEST, register.as_bytes());

    let outcome = workspace.xtask_with_env(
        &[
            "counts",
            "--family",
            "B3",
            "--valgrind",
            "--row",
            "E1.instructions",
        ],
        &[("CARGO", cargo.as_os_str())],
    );

    assert_eq!(outcome.code, 1, "{}\n{}", outcome.stdout, outcome.stderr);
    let mut found = outcome.findings();
    found.dedup();
    assert_eq!(
        found,
        vec![
            finding("over-limit", "E1.instructions"),
            finding("over-limit", "E1.instructions.websocket"),
        ],
        "only stdio and websocket E1.instructions should fail when http_rpc ceiling is 2000:\n{}",
        outcome.stdout
    );
}

/// `xtask counts --fast` runs only `runs_at = "counts_fast"` rows, passes
/// `--fast` to the benchmark executable, and invokes neither Valgrind nor
/// `--prove`.
#[test]
fn fast_mode_passes_fast_flag_and_skips_valgrind_and_prove() {
    let workspace = Workspace::from_fixture("empty");
    let manifest = format!(
        "version = 1\n\n{}{}",
        row_toml(
            "F1.parses",
            "B1",
            "{ max = 1 }",
            "{ value = 1 }",
            "enforced",
            "0"
        ),
        row_toml(
            "F2.prepares",
            "B1",
            "{ max = 0 }",
            "{ value = 0 }",
            "enforced",
            "0"
        )
        .replace("runs_at = \"counts_fast\"", "runs_at = \"counts_deep\""),
    );
    workspace.write(MANIFEST, manifest.as_bytes());
    let log = workspace.path().join("args.log");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\necho '{{\"cell\":\"default\",\"units\":{{\"pages\":10}},\"counts\":{{\"F1.parses\":10}}}}'\n",
        log.display()
    );
    let path = executable_script(&workspace, "b1.sh", &script);
    let executable = format!("B1={}", path.display());

    let outcome = workspace.xtask(&[
        "counts",
        "--fast",
        "--row",
        "F1.parses",
        "--executable",
        &executable,
    ]);

    assert_eq!(outcome.code, 0, "{}\n{}", outcome.stdout, outcome.stderr);
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(logged.contains("--fast"), "args: {logged}");
    assert!(!logged.contains("--valgrind"), "args: {logged}");
    assert!(!logged.contains("--plant"), "args: {logged}");
    assert!(
        outcome.stdout.contains("F1.parses [default]:"),
        "{}",
        outcome.stdout
    );
}

/// `xtask counts --deep --family B4` compiles `counts-extraction` under the
/// unified `--profile bench` profile and judges `adblock`-seeded rows by the
/// median of 3 Callgrind samples (rejecting single outliers while failing when
/// the median exceeds tolerance).
#[rstest]
#[case::outlier_ignored_by_median("[1000, 999999, 1004]", 0, &[])]
#[case::median_over_tolerance_fails("[1000, 1020, 1030]", 1, &["F1.clean_up_instructions"])]
fn deep_mode_compiles_b4_in_bench_profile_and_judges_median_of_three(
    #[case] samples_json: &str,
    #[case] code: i32,
    #[case] expected: &[&str],
) {
    let workspace = Workspace::from_fixture("empty");
    let manifest = format!(
        "version = 1\n\n{}",
        row_toml(
            "F1.clean_up_instructions",
            "B4",
            "{ text = \"1.10 × baseline\" }",
            "{ value = 100 }",
            "enforced",
            "0.005"
        )
        .replace("runs_at = \"counts_fast\"", "runs_at = \"counts_deep\""),
    );
    workspace.write(MANIFEST, manifest.as_bytes());
    let b4_bin = executable_script(
        &workspace,
        "fake-b4.sh",
        &format!(
            "#!/bin/sh\necho '{{\"cell\":\"default\",\"units\":{{\"callgrind_pages\":10}},\"counts\":{{\"F1.clean_up_instructions\":999999}},\"samples\":{{\"F1.clean_up_instructions\":{samples_json}}}}}'\n"
        ),
    );
    let cargo_log = workspace.path().join("cargo-args.log");
    let cargo = executable_script(
        &workspace,
        "fake-cargo.sh",
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\necho '{{\"reason\":\"compiler-artifact\",\"executable\":\"{}\"}}'\n",
            cargo_log.display(),
            b4_bin.display()
        ),
    );

    let outcome = workspace.xtask_with_env(
        &[
            "counts",
            "--deep",
            "--family",
            "B4",
            "--row",
            "F1.clean_up_instructions",
        ],
        &[("CARGO", cargo.as_os_str())],
    );

    assert_eq!(
        (outcome.code, outcome.findings()),
        (
            code,
            expected
                .iter()
                .map(|row| finding("over-limit", row))
                .collect::<Vec<_>>()
        ),
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    let logged = std::fs::read_to_string(&cargo_log).unwrap();
    assert!(
        logged.contains("--profile bench"),
        "B4 must compile in bench profile: {logged}"
    );
    assert!(
        logged.contains("--example counts-extraction"),
        "B4 must build counts-extraction: {logged}"
    );
    assert!(
        outcome.stdout.contains("median of 3 runs:"),
        "{}",
        outcome.stdout
    );
}

/// `--prove-if-changed` skips `--prove` when only non-counter-infrastructure
/// files changed, and executes `--prove` when a counter-infrastructure file
/// changed.
#[rstest]
#[case::non_infra_skips("README.md", false)]
#[case::counter_infra_proves("crates/goodfetch-counted-work/src/lib.rs", true)]
fn prove_if_changed_runs_only_on_counter_infra_edits(
    #[case] touched: &str,
    #[case] expects_prove: bool,
) {
    let workspace = Workspace::from_fixture("empty");
    let manifest = format!(
        "version = 1\n\n{}",
        row_toml(
            "F1.parses",
            "B1",
            "{ max = 1 }",
            "{ value = 1 }",
            "enforced",
            "0"
        )
    );
    workspace.write(MANIFEST, manifest.as_bytes());
    let run_marker = workspace.path().join("ran.marker");
    let script = format!(
        "#!/bin/sh\ntouch '{}'\ncase \"$*\" in *\"--plant F1.parses\"*)\n  echo '{{\"cell\":\"default\",\"units\":{{\"pages\":10}},\"counts\":{{\"F1.parses\":20}}}}' ;;\n*)\n  echo '{{\"cell\":\"default\",\"units\":{{\"pages\":10}},\"counts\":{{\"F1.parses\":10}}}}' ;;\nesac\n",
        run_marker.display()
    );
    let path = executable_script(&workspace, "b1.sh", &script);
    let executable = format!("B1={}", path.display());

    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(workspace.path())
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "base"]);
    workspace.write(touched, b"changed\n");
    git(&["add", touched]);
    git(&["commit", "-q", "-m", "edit"]);

    let outcome = workspace.xtask(&[
        "counts",
        "--fast",
        "--row",
        "F1.parses",
        "--executable",
        &executable,
        "--prove-if-changed",
        "HEAD~1",
    ]);

    assert_eq!(outcome.code, 0, "{}\n{}", outcome.stdout, outcome.stderr);
    assert_eq!(run_marker.exists(), expects_prove, "{}", outcome.stdout);
    if expects_prove {
        assert!(
            outcome.stdout.contains("F1.parses: one planted unit fails"),
            "{}",
            outcome.stdout
        );
    } else {
        assert!(
            outcome.stdout.contains("skipping --prove"),
            "{}",
            outcome.stdout
        );
    }
}

/// Pre-0.1.0 tier split (#4159): a `tier = "telemetry"` row over `today.value`
/// emits a non-blocking note and exits 0 in normal runs (while still failing on
/// `--prove`), whereas a `tier = "enforced"` row fails with exit code 1.
#[rstest]
#[case::telemetry_is_non_blocking("telemetry", 0)]
#[case::enforced_blocks_gate("enforced", 1)]
fn telemetry_row_over_limit_is_non_blocking_while_enforced_fails(
    #[case] tier: &str,
    #[case] expected_code: i32,
) {
    let workspace = Workspace::from_fixture("empty");
    let manifest = format!(
        "version = 1\n\n{}",
        row_toml("F1.parses", "B1", "{ max = 1 }", "{ value = 1 }", tier, "0")
    );
    workspace.write(MANIFEST, manifest.as_bytes());
    let script = "#!/bin/sh\necho '{\"cell\":\"default\",\"units\":{\"pages\":10},\"counts\":{\"F1.parses\":20}}'\n";
    let path = executable_script(&workspace, "b1.sh", script);
    let executable = format!("B1={}", path.display());

    let outcome = workspace.xtask(&[
        "counts",
        "--fast",
        "--row",
        "F1.parses",
        "--executable",
        &executable,
    ]);

    assert_eq!(
        outcome.code, expected_code,
        "{}\n{}",
        outcome.stdout, outcome.stderr
    );
    if tier == "telemetry" {
        assert_eq!(outcome.findings(), vec![]);
        assert_eq!(outcome.notes(), vec![finding("over-limit", "F1.parses")]);
    } else {
        assert_eq!(outcome.findings(), vec![finding("over-limit", "F1.parses")]);
    }

    // `--plant` and `--prove` both catch an exceedance even on `tier = "telemetry"`.
    let planted = workspace.xtask(&[
        "counts",
        "--fast",
        "--row",
        "F1.parses",
        "--plant",
        "F1.parses",
        "--executable",
        &executable,
    ]);
    assert_eq!(planted.code, 1, "{}\n{}", planted.stdout, planted.stderr);
    assert_eq!(planted.findings(), vec![finding("over-limit", "F1.parses")]);

    let proved = workspace.xtask(&[
        "counts",
        "--fast",
        "--row",
        "F1.parses",
        "--executable",
        &executable,
        "--prove",
    ]);
    assert_eq!(proved.code, 0, "{}\n{}", proved.stdout, proved.stderr);
    assert!(
        proved.stdout.contains("F1.parses: one planted unit fails"),
        "{}",
        proved.stdout
    );
}

/// `C1.page_events_no_listener` passes at 0 across no-listener pages (and skips
/// `route_and_listener` whose `no_listener_pages` unit is 0), fails under
/// `--plant C1.page_events_no_listener`, and passes `--prove` (#2374).
#[test]
fn page_events_no_listener_row_passes_at_zero_and_is_proved_by_its_plant() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(MANIFEST, format!("version = 1\n\n{}", b2_rows()).as_bytes());
    let b2 = executable_script(
        &workspace,
        "B2.sh",
        "#!/bin/sh\nextra=0\n\
         [ \"$2\" = C1.page_events_no_listener ] && extra=1\n\
         echo '{\"cell\":\"default\",\"units\":{\"no_listener_pages\":1},\"counts\":{\"C1.page_events_no_listener\":'$extra'}}'\n\
         echo '{\"cell\":\"route_and_listener\",\"units\":{\"no_listener_pages\":0},\"counts\":{\"C1.page_events_no_listener\":0}}'\n",
    );
    let executable = format!("B2={}", b2.display());

    let clean = workspace.xtask(&[
        "counts",
        "--row",
        "C1.page_events_no_listener",
        "--executable",
        &executable,
    ]);
    assert_eq!(
        (clean.code, clean.findings()),
        (0, vec![]),
        "{}\n{}",
        clean.stdout,
        clean.stderr
    );
    assert!(
        clean.stdout.contains(
            "C1.page_events_no_listener [default]: 0 per page with no listener, limit 0 (0 over 1)"
        ),
        "{}",
        clean.stdout
    );

    let planted = workspace.xtask(&[
        "counts",
        "--row",
        "C1.page_events_no_listener",
        "--executable",
        &executable,
        "--plant",
        "C1.page_events_no_listener",
    ]);
    assert_eq!(planted.code, 1, "{}\n{}", planted.stdout, planted.stderr);
    assert_eq!(
        planted.findings(),
        vec![finding("over-limit", "C1.page_events_no_listener")]
    );

    let proved = workspace.xtask(&[
        "counts",
        "--row",
        "C1.page_events_no_listener",
        "--executable",
        &executable,
        "--prove",
    ]);
    assert_eq!(
        (proved.code, proved.findings()),
        (0, vec![]),
        "{}\n{}",
        proved.stdout,
        proved.stderr
    );
}

/// `C5.observed_body_reads` passes at 1 per observed response on
/// `gated_observer` and at 0 on cells without an observer (`observed_responses`
/// = 0), fails when a cell with no observer reads a body or when planted, and
/// passes `--prove` (#2381).
#[test]
fn observed_body_reads_row_enforces_zero_without_observer_and_is_proved_by_its_plant() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(MANIFEST, format!("version = 1\n\n{}", b2_rows()).as_bytes());
    let b2 = executable_script(
        &workspace,
        "B2.sh",
        "#!/bin/sh\nextra=0\n\
         [ \"$2\" = C5.observed_body_reads ] && extra=1\n\
         echo '{\"cell\":\"default\",\"units\":{\"observed_responses\":0},\"counts\":{\"C5.observed_body_reads\":'$extra'}}'\n\
         echo '{\"cell\":\"gated_observer\",\"units\":{\"observed_responses\":4},\"counts\":{\"C5.observed_body_reads\":'$((4 + extra))'}}'\n",
    );
    let executable = format!("B2={}", b2.display());

    let clean = workspace.xtask(&[
        "counts",
        "--row",
        "C5.observed_body_reads",
        "--executable",
        &executable,
    ]);
    assert_eq!(
        (clean.code, clean.findings()),
        (0, vec![]),
        "{}\n{}",
        clean.stdout,
        clean.stderr
    );
    assert!(
        clean.stdout.contains(
            "C5.observed_body_reads [gated_observer]: 1 per observed response, limit 1 (4 over 4)"
        ),
        "{}",
        clean.stdout
    );
    assert!(
        clean
            .stdout
            .contains("C5.observed_body_reads [default]: no observed_responses in this cell"),
        "{}",
        clean.stdout
    );

    let planted = workspace.xtask(&[
        "counts",
        "--row",
        "C5.observed_body_reads",
        "--executable",
        &executable,
        "--plant",
        "C5.observed_body_reads",
    ]);
    assert_eq!(planted.code, 1, "{}\n{}", planted.stdout, planted.stderr);
    assert_eq!(
        planted.findings(),
        vec![
            finding("over-limit", "C5.observed_body_reads"),
            finding("over-limit", "C5.observed_body_reads"),
        ]
    );

    let proved = workspace.xtask(&[
        "counts",
        "--row",
        "C5.observed_body_reads",
        "--executable",
        &executable,
        "--prove",
    ]);
    assert_eq!(
        (proved.code, proved.findings()),
        (0, vec![]),
        "{}\n{}",
        proved.stdout,
        proved.stderr
    );
}

/// `xtask counts --deep` across multiple `Bench` families (`F1.parses` spans
/// both `B1` and `B4`) emits a single `cargo build --profile bench` command
/// with distinct example names rather than sequential per-family builds.
#[cfg(unix)]
#[test]
fn deep_mode_builds_all_bench_families_in_one_cargo_invocation() {
    let workspace = Workspace::from_fixture("empty");
    let manifest = format!(
        "version = 1\n\n{}",
        row_toml(
            "F1.parses",
            "B1",
            "{ max = 1 }",
            "{ value = 1 }",
            "enforced",
            "0"
        )
        .replace("family = \"B1\"", "family = [\"B1\", \"B4\"]")
        .replace("runs_at = \"counts_fast\"", "runs_at = \"counts_deep\""),
    );
    workspace.write(MANIFEST, manifest.as_bytes());

    let b1_marker = workspace.path().join("b1-ran.marker");
    let b4_marker = workspace.path().join("b4-ran.marker");
    let b1 = executable_script(
        &workspace,
        "fake-b1.sh",
        &format!(
            "#!/bin/sh\ntouch '{}'\necho '{{\"cell\":\"default\",\"units\":{{\"pages\":10}},\"counts\":{{\"F1.parses\":10}}}}'\n",
            b1_marker.display(),
        ),
    );
    let b4 = executable_script(
        &workspace,
        "fake-b4.sh",
        &format!(
            "#!/bin/sh\ntouch '{}'\necho '{{\"cell\":\"default\",\"units\":{{\"pages\":10}},\"counts\":{{\"F1.parses\":10}}}}'\n",
            b4_marker.display(),
        ),
    );
    let cargo_log = workspace.path().join("cargo-args.log");
    let cargo = executable_script(
        &workspace,
        "fake-cargo-batch.sh",
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n\
echo '{{\"reason\":\"compiler-artifact\",\"target\":{{\"name\":\"counts-foxhound\",\"kind\":[\"example\"]}},\"executable\":\"{}\"}}'\n\
echo '{{\"reason\":\"compiler-artifact\",\"target\":{{\"name\":\"counts-extraction\",\"kind\":[\"example\"]}},\"executable\":\"{}\"}}'\n",
            cargo_log.display(),
            b1.display(),
            b4.display(),
        ),
    );

    let outcome = workspace.xtask_with_env(
        &["counts", "--deep", "--row", "F1.parses"],
        &[("CARGO", cargo.as_os_str())],
    );

    assert_eq!(outcome.code, 0, "{}\n{}", outcome.stdout, outcome.stderr);
    let logged = std::fs::read_to_string(&cargo_log).unwrap();
    let invocations: Vec<&str> = logged.lines().collect();
    assert_eq!(
        invocations.len(),
        1,
        "expected a single unified cargo build --profile bench invocation, got:\n{logged}"
    );
    for expected in [
        "--profile bench",
        "-p goodfetch-foxhound",
        "-p goodfetch-crawl",
        "--example counts-foxhound",
        "--example counts-extraction",
    ] {
        assert!(
            invocations[0].contains(expected),
            "unified bench build missing `{expected}` in: {}",
            invocations[0]
        );
    }
    assert!(
        b1_marker.is_file(),
        "expected fake B1 executable to have run"
    );
    assert!(
        b4_marker.is_file(),
        "expected fake B4 executable to have run"
    );
}
