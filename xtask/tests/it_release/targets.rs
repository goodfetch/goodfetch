//! The Performance targets report (ADR 0134): `xtask targets report` reads
//! what `just targets` measured on the owner's machine, each Product's
//! startup to `hello` as hyperfine exports it and each resident-memory
//! scenario's peaks as `xtask rss measure` writes them. The `just bench
//! compare` report supplies steady rates, first requests and Spider's
//! median tree PSS peaks at each size. Each target shows a figure,
//! verdict and any gap. A miss never fails a change.

use rstest::rstest;
use serde_json::{Value, json};

use crate::common::workspace::{Outcome, Workspace};

const MIB: u64 = 1024 * 1024;
const MEASURED: &str = "target/targets";
const SPIDER: &str = "target/bench/compare-report.json";
const REPORT: &str = "target/targets/report.json";

/// A hyperfine export of one command whose median took `seconds`.
fn startup(workspace: &Workspace, product: &str, seconds: f64) {
    let export = json!({
        "results": [{
            "command": format!("{product} attached-engine"),
            "mean": seconds,
            "median": seconds,
            "min": seconds,
            "max": seconds,
            "times": [seconds, seconds, seconds],
            "exit_codes": [0, 0, 0],
        }],
    });
    workspace.write(
        &format!("{MEASURED}/startup-{product}.json"),
        export.to_string().as_bytes(),
    );
}

/// A hyperfine 2 export (its schema 2) of one command whose median took
/// `seconds` over `runs` runs.
fn startup_v2(workspace: &Workspace, product: &str, seconds: f64, runs: u32) {
    let summary = |unit: &str, value: f64| {
        json!({
            "unit": unit, "count": runs, "mean": value, "stddev": 0.0,
            "median": value, "min": value, "max": value,
        })
    };
    let export = json!({
        "schema_version": 2,
        "metadata": { "hyperfine_version": "2.0.0" },
        "primary_metric": "time_wall_clock",
        "results": [{
            "command": format!("{product} attached-engine"),
            "name": format!("{product} attached engine to hello"),
            "measurements": [],
            "summary": {
                "time_wall_clock": summary("second", seconds),
                "time_cpu": summary("second", seconds / 2.0),
                "memory_peak_resident": summary("byte", 30_000_000.0),
            },
        }],
    });
    workspace.write(
        &format!("{MEASURED}/startup-{product}.json"),
        export.to_string().as_bytes(),
    );
}

/// Peaks of the resident-memory check's scenarios, one line per run.
fn peaks(workspace: &Workspace, peaks: &[(&str, &str, u64)]) {
    let lines: Vec<String> = peaks
        .iter()
        .map(|(product, scenario, bytes)| {
            json!({
                "product": product,
                "platform": "linux-x64",
                "metric": "sum_pss",
                "scenario": scenario,
                "bytes": bytes,
            })
            .to_string()
        })
        .collect();
    let lines = lines.join("\n");
    workspace.write(&format!("{MEASURED}/peaks.jsonl"), lines.as_bytes());
}

/// The Layer 3 figures with both tools' peaks so a test can distinguish
/// Foxhound's comparison figure from its resident-memory check.
fn spider_report(
    workspace: &Workspace,
    foxhound: (f64, u64),
    spider: (f64, u64),
    sizes: &[(u64, u64)],
) {
    let size_points: Vec<Value> = sizes
        .iter()
        .map(|(pages, peak)| {
            json!({
                "site_pages": *pages,
                "concurrency": 16,
                "spider_peak_memory_bytes": { "status": "measured", "data": *peak },
                "spider_median_peak_sum_pss_bytes": { "status": "measured", "data": *peak },
            })
        })
        .collect();
    let median_peak = sizes
        .iter()
        .find(|(size, _)| *size == 1_000)
        .map_or(spider.1, |(_, peak)| *peak);
    let report = json!({
        "schema_version": "goodfetch-bench.layer3.report.v1",
        "commit": "0123456789abcdef0123456789abcdef01234567",
        "execution_class": "strict-exclusive",
        "publishable": true,
        "targets_summary": {
            "cell": {
                "family": "raw",
                "compile_axis": "peak",
                "guarantee_axis": "matched",
                "lifecycle": "cold",
                "network_profile": "none",
                "spider_allocator": "jemalloc",
                "site_pages": 1000,
                "concurrency": 16,
            },
            "foxhound_pages_per_sec": { "status": "measured", "data": foxhound.0 },
            "spider_pages_per_sec": { "status": "measured", "data": spider.0 },
            "steady_pages_per_sec": {
                "status": "measured",
                "data": {
                    "foxhound": foxhound.0, "rival": "spider", "rival_allocator": "jemalloc", "rival_value": spider.0
                }
            },
            "first_request_ms": { "status": "missing", "data": {"reason": "no_samples_collected"} },
            "spider_peak_memory_bytes": { "status": "measured", "data": spider.1 },
            "spider_median_peak_sum_pss_bytes": { "status": "measured", "data": median_peak },
            "foxhound_peak_memory_bytes": { "status": "measured", "data": foxhound.1 },
            "spider_size_points": size_points,
        },
    });
    workspace.write(SPIDER, report.to_string().as_bytes());
}

fn change_summary(workspace: &Workspace, update: impl FnOnce(&mut Value)) {
    let mut input: Value = serde_json::from_slice(&workspace.read(SPIDER).unwrap()).unwrap();
    update(&mut input["targets_summary"]);
    workspace.write(SPIDER, input.to_string().as_bytes());
}

fn report(workspace: &Workspace) -> (Outcome, Value) {
    let outcome = workspace.xtask(&[
        "targets",
        "report",
        "--measured",
        MEASURED,
        "--spider",
        SPIDER,
    ]);
    let report = workspace
        .read(REPORT)
        .map_or(Value::Null, |bytes| serde_json::from_slice(&bytes).unwrap());
    (outcome, report)
}

/// The row of `target` for `product`: its verdict and gap.
fn row(report: &Value, target: &str, product: &str) -> (String, Value) {
    let row = report["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("no rows in {report}"))
        .iter()
        .find(|row| row["target"] == target && row["product"] == product)
        .unwrap_or_else(|| panic!("no row of {target} for {product} in {report}"));
    (
        row["verdict"].as_str().unwrap().to_owned(),
        row["gap"].clone(),
    )
}

#[test]
fn a_figure_over_its_target_is_missed_with_its_gap_and_one_at_or_under_is_met() {
    let workspace = Workspace::from_fixture("empty");
    startup(&workspace, "collie", 0.010);
    startup(&workspace, "foxhound", 0.0125);
    // Foxhound's median of 7, 9 and 10 MiB is 9 MiB; each scenario's
    // figure is the median of its own peaks only.
    peaks(
        &workspace,
        &[
            ("collie", "idle-attached-engine", 8 * MIB),
            ("foxhound", "idle-attached-engine", 7 * MIB),
            ("foxhound", "idle-attached-engine", 10 * MIB),
            ("foxhound", "idle-attached-engine", 9 * MIB),
            ("collie", "idle-daemon", 16 * MIB),
            ("foxhound", "idle-daemon", 18 * MIB),
            ("foxhound", "crawl-1000", 33 * MIB),
            ("foxhound", "crawl-1000", 34 * MIB),
            ("foxhound", "crawl-1000", 32 * MIB),
        ],
    );
    // The crawl's peak is the resident-memory check's, not the
    // comparison's; its target, the tighter of 32 MiB and Spider's peak
    // at its size.
    spider_report(
        &workspace,
        (30.0, 20 * MIB),
        (40.0, 25 * MIB),
        &[(1000, 32 * MIB)],
    );

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(report["label"], "local-controlled");
    assert_eq!(report["published"], false);
    assert_eq!(
        [
            row(&report, "startup-to-hello", "collie"),
            row(&report, "startup-to-hello", "foxhound"),
            row(&report, "idle-attached-engine", "collie"),
            row(&report, "idle-attached-engine", "foxhound"),
            row(&report, "idle-daemon", "collie"),
            row(&report, "idle-daemon", "foxhound"),
            row(&report, "crawl-peak-1000", "foxhound"),
            row(&report, "crawl-pages-per-second", "foxhound"),
        ],
        [
            ("met".to_owned(), Value::Null),
            ("missed".to_owned(), json!("2.5 ms")),
            ("met".to_owned(), Value::Null),
            ("missed".to_owned(), json!("1.0 MiB")),
            ("met".to_owned(), Value::Null),
            ("missed".to_owned(), json!("2.0 MiB")),
            ("missed".to_owned(), json!("1.0 MiB")),
            ("missed".to_owned(), json!("10.0 pages per second")),
        ]
    );
}

#[rstest]
#[case::short_crawl("site_pages", json!(10))]
#[case::worker_limit("concurrency", json!(4))]
#[case::shaped("network_profile", json!("rtt0"))]
#[case::different_allocator("spider_allocator", json!("mimalloc"))]
#[case::persistent_worker("lifecycle", json!("warm"))]
fn throughput_never_borrows_a_rate_from_a_different_job(
    #[case] coordinate: &str,
    #[case] setting: Value,
) {
    let workspace = Workspace::from_fixture("empty");
    spider_report(&workspace, (120.0, 40 * MIB), (100.0, 25 * MIB), &[]);
    change_summary(&workspace, |summary| summary["cell"][coordinate] = setting);

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        row(&report, "crawl-pages-per-second", "foxhound"),
        ("not-measured".to_owned(), Value::Null)
    );
}

#[test]
fn the_fastest_eligible_rival_can_differ_between_startup_and_steady_delivery() {
    let workspace = Workspace::from_fixture("empty");
    spider_report(&workspace, (120.0, 40 * MIB), (100.0, 25 * MIB), &[]);
    change_summary(&workspace, |summary| {
        summary["steady_pages_per_sec"] = json!({
            "status": "measured",
            "data": {"foxhound": 105.0, "rival": "colly", "rival_allocator": "go-runtime", "rival_value": 125.0}
        });
        summary["first_request_ms"] = json!({
            "status": "measured",
            "data": {"foxhound": 21.5, "rival": "spider", "rival_allocator": "jemalloc", "rival_value": 20.0}
        });
    });

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        row(&report, "crawl-pages-per-second", "foxhound"),
        ("missed".to_owned(), json!("20.0 pages per second"))
    );
    assert_eq!(
        row(&report, "crawl-first-request", "foxhound"),
        ("missed".to_owned(), json!("1.5 ms"))
    );
    let markdown = workspace.read_text("target/targets/report.md");
    assert!(markdown.contains("colly (go-runtime)"), "{markdown}");
    assert!(markdown.contains("spider (jemalloc)"), "{markdown}");
}

#[test]
fn as_many_pages_per_second_as_spider_meets_its_target() {
    let workspace = Workspace::from_fixture("empty");
    peaks(&workspace, &[("foxhound", "crawl-1000", 32 * MIB)]);
    spider_report(
        &workspace,
        (40.0, 40 * MIB),
        (40.0, 25 * MIB),
        &[(1000, 32 * MIB)],
    );

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        [
            row(&report, "crawl-peak-1000", "foxhound"),
            row(&report, "crawl-pages-per-second", "foxhound"),
        ],
        [
            ("met".to_owned(), Value::Null),
            ("met".to_owned(), Value::Null),
        ]
    );
}

#[test]
fn a_miss_carries_the_optimization_pass_write_up_for_it() {
    let workspace = Workspace::from_fixture("empty");
    startup(&workspace, "collie", 0.012);
    startup(&workspace, "foxhound", 0.012);
    workspace.write(
        "ci/performance-target-gaps.toml",
        b"[startup-to-hello.collie]\nwrite-up = \"The dynamic loader relocates 9,046 relative relocations.\"\n",
    );

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let write_up = |product: &str| {
        report["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["target"] == "startup-to-hello" && row["product"] == product)
            .unwrap()["write_up"]
            .clone()
    };
    assert_eq!(
        [write_up("collie"), write_up("foxhound")],
        [
            json!("The dynamic loader relocates 9,046 relative relocations."),
            Value::Null
        ]
    );
    let markdown = workspace.read_text("target/targets/report.md");
    assert!(
        markdown.contains("The dynamic loader relocates 9,046 relative relocations."),
        "{markdown}"
    );
}

/// A write-up under a target or Product the file does not take would never
/// reach its miss: the report refuses the file, naming the key.
#[rstest]
#[case::a_mistyped_target("[crawl-peaks.foxhound]", "crawl-peaks")]
#[case::a_mistyped_product("[crawl-peak-1000.foxhoud]", "foxhoud")]
fn a_write_up_under_a_name_the_file_does_not_take_is_refused(
    #[case] table: &str,
    #[case] name: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    startup(&workspace, "collie", 0.012);
    workspace.write(
        "ci/performance-target-gaps.toml",
        format!("{table}\nwrite-up = \"A write-up.\"\n").as_bytes(),
    );

    let (outcome, _) = report(&workspace);

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert!(
        outcome.stderr.contains(&format!("`{name}` is no name")),
        "{}",
        outcome.stderr
    );
}

#[test]
fn a_target_with_no_measurement_is_reported_as_not_measured_and_nothing_fails() {
    let workspace = Workspace::from_fixture("empty");

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let verdicts: Vec<(String, String, String)> = report["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("no rows in {report}"))
        .iter()
        .map(|row| {
            (
                row["target"].as_str().unwrap().to_owned(),
                row["product"].as_str().unwrap().to_owned(),
                row["verdict"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let not_measured = |target: &str, product: &str| {
        (
            target.to_owned(),
            product.to_owned(),
            "not-measured".to_owned(),
        )
    };
    assert_eq!(
        verdicts,
        vec![
            not_measured("startup-to-hello", "collie"),
            not_measured("startup-to-hello", "foxhound"),
            not_measured("idle-attached-engine", "collie"),
            not_measured("idle-attached-engine", "foxhound"),
            not_measured("idle-daemon", "collie"),
            not_measured("idle-daemon", "foxhound"),
            not_measured("crawl-peak-100", "foxhound"),
            not_measured("crawl-peak-1000", "foxhound"),
            not_measured("crawl-peak-10000", "foxhound"),
            not_measured("crawl-pages-per-second", "foxhound"),
            not_measured("crawl-first-request", "foxhound"),
        ]
    );
}

#[test]
fn startup_is_read_from_hyperfine_two_s_export_too() {
    let workspace = Workspace::from_fixture("empty");
    startup_v2(&workspace, "collie", 0.009, 100);
    startup_v2(&workspace, "foxhound", 0.0112, 100);

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        [
            row(&report, "startup-to-hello", "collie"),
            row(&report, "startup-to-hello", "foxhound"),
        ],
        [
            ("met".to_owned(), Value::Null),
            ("missed".to_owned(), json!("1.2 ms")),
        ]
    );
}

/// Each resident-memory row shows how much of its figure is the
/// executable's own file-backed pages: the median of its peaks' samples,
/// none where the peaks sampled none (outside Linux), and none on a row
/// that measures no memory.
#[test]
fn each_memory_row_shows_its_executables_pages_beside_its_figure() {
    let workspace = Workspace::from_fixture("empty");
    let peak = |product: &str, scenario: &str, bytes: u64, executable: Option<u64>| {
        let mut peak = json!({
            "product": product,
            "platform": "linux-x64",
            "scenario": scenario,
            "bytes": bytes,
        });
        if let Some(executable) = executable {
            peak["executable_bytes"] = json!(executable);
        }
        peak.to_string()
    };
    let lines = [
        peak("foxhound", "crawl-1000", 40 * MIB, Some(9 * MIB)),
        peak("foxhound", "crawl-1000", 41 * MIB, Some(11 * MIB)),
        peak("foxhound", "crawl-1000", 42 * MIB, Some(10 * MIB)),
        peak("collie", "idle-daemon", 16 * MIB, None),
    ];
    workspace.write(
        &format!("{MEASURED}/peaks.jsonl"),
        lines.join("\n").as_bytes(),
    );
    startup(&workspace, "collie", 0.009);
    spider_report(
        &workspace,
        (40.0, 40 * MIB),
        (40.0, 25 * MIB),
        &[(1000, 54 * MIB)],
    );

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let executable_pages = |target: &str, product: &str| {
        report["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["target"] == target && row["product"] == product)
            .unwrap()["executable_pages"]
            .clone()
    };
    assert_eq!(
        [
            executable_pages("crawl-peak-1000", "foxhound"),
            executable_pages("idle-daemon", "collie"),
            executable_pages("startup-to-hello", "collie"),
        ],
        [json!("10.0 MiB"), Value::Null, Value::Null]
    );
    let markdown = workspace.read_text("target/targets/report.md");
    assert!(
        markdown.contains("| 41.0 MiB | 10.0 MiB | 32.0 MiB | missed | 9.0 MiB |"),
        "{markdown}"
    );
}

#[rstest]
#[case::unlabelled(None)]
#[case::kernel_peak(Some("cgroup_memory_peak"))]
#[case::physical_footprint(Some("phys_footprint"))]
fn a_different_memory_metric_keeps_only_the_absolute_bar(#[case] metric: Option<&str>) {
    let workspace = Workspace::from_fixture("empty");
    let mut peak = json!({
        "product": "foxhound", "platform": "linux-x64",
        "scenario": "crawl-1000", "bytes": 28 * MIB
    });
    if let Some(label) = metric {
        peak["metric"] = json!(label);
    }
    workspace.write(
        &format!("{MEASURED}/peaks.jsonl"),
        peak.to_string().as_bytes(),
    );
    spider_report(
        &workspace,
        (120.0, 40 * MIB),
        (100.0, 20 * MIB),
        &[(1_000, 20 * MIB)],
    );

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        row(&report, "crawl-peak-1000", "foxhound"),
        ("met".to_owned(), Value::Null)
    );
}

#[test]
fn a_mixture_of_memory_metrics_cannot_supply_a_median() {
    let workspace = Workspace::from_fixture("empty");
    let samples = concat!(
        r#"{"product":"foxhound","platform":"linux-x64","scenario":"crawl-1000","bytes":30408704,"metric":"cgroup_memory_peak"}"#,
        "\n",
        r#"{"product":"foxhound","platform":"linux-x64","scenario":"crawl-1000","bytes":27262976,"metric":"getrusage_max_rss"}"#
    );
    workspace.write(&format!("{MEASURED}/peaks.jsonl"), samples.as_bytes());
    let (outcome, report) = report(&workspace);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        row(&report, "crawl-peak-1000", "foxhound"),
        ("not-measured".to_owned(), Value::Null)
    );
}

#[test]
fn memory_compares_median_tree_pss_at_the_reported_size_without_promoting_its_rate() {
    let workspace = Workspace::from_fixture("empty");
    peaks(
        &workspace,
        &[
            ("foxhound", "crawl-100", 21 * MIB),
            ("foxhound", "crawl-100", 110 * MIB),
            ("foxhound", "crawl-100", 22 * MIB),
        ],
    );
    spider_report(
        &workspace,
        (120.0, 60 * MIB),
        (100.0, 70 * MIB),
        &[(100, 18 * MIB)],
    );
    change_summary(&workspace, |summary| {
        summary["cell"]["site_pages"] = json!(100);
        summary["spider_median_peak_sum_pss_bytes"]["data"] = json!(18 * MIB);
        summary["spider_size_points"][0]["spider_peak_memory_bytes"]["data"] = json!(70 * MIB);
    });

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        row(&report, "crawl-peak-100", "foxhound"),
        ("missed".to_owned(), json!("4.0 MiB"))
    );
    let markdown = workspace.read_text("target/targets/report.md");
    assert!(markdown.contains("| sum_pss | 22.0 MiB |"), "{markdown}");
    assert_eq!(
        row(&report, "crawl-pages-per-second", "foxhound"),
        ("not-measured".to_owned(), Value::Null)
    );
}

/// The bar (spec #2165): each crawl peak is held to the tighter of its
/// scenario's target, 32 MiB, and Spider's peak at its own size and 16 in
/// flight in the latest `just bench compare` report. A size with no Spider figure
/// there is held to its target alone.
#[test]
fn each_crawl_peak_is_held_to_the_tighter_of_its_target_and_spiders_peak() {
    let workspace = Workspace::from_fixture("empty");
    peaks(
        &workspace,
        &[
            ("foxhound", "crawl-100", 21 * MIB),
            ("foxhound", "crawl-1000", 22 * MIB),
            ("foxhound", "crawl-10000", 40 * MIB),
        ],
    );
    spider_report(
        &workspace,
        (40.0, 40 * MIB),
        (40.0, 25 * MIB),
        &[(100, 18 * MIB), (1000, 25 * MIB)],
    );

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let held = |target: &str| {
        let row = report["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["target"] == target && row["product"] == "foxhound")
            .unwrap();
        (
            row["value"].clone(),
            row["verdict"].clone(),
            row["gap"].clone(),
        )
    };
    assert_eq!(
        [
            held("crawl-peak-100"),
            held("crawl-peak-1000"),
            held("crawl-peak-10000"),
        ],
        [
            (
                json!("at most Spider's 18.0 MiB"),
                json!("missed"),
                json!("3.0 MiB")
            ),
            (
                json!("at most Spider's 25.0 MiB"),
                json!("met"),
                Value::Null
            ),
            (json!("32.0 MiB"), json!("missed"), json!("8.0 MiB")),
        ]
    );
}

/// On Linux the report measures the static musl build the Products ship
/// (ADR 0024), and says so; elsewhere the host's own build.
#[test]
fn the_report_names_the_rust_target_it_measured() {
    let workspace = Workspace::from_fixture("empty");

    let (outcome, report) = report(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let expected = if cfg!(target_os = "linux") {
        json!(format!("{}-unknown-linux-musl", std::env::consts::ARCH))
    } else {
        Value::Null
    };
    assert_eq!(report["build_target"], expected);
}

#[test]
fn report_reads_default_compare_report_path_without_explicit_spider_flag() {
    let workspace = Workspace::from_fixture("empty");
    peaks(&workspace, &[("foxhound", "crawl-1000", 24 * MIB)]);
    spider_report(
        &workspace,
        (45.0, 24 * MIB),
        (40.0, 25 * MIB),
        &[(1000, 25 * MIB)],
    );

    let outcome = workspace.xtask(&["targets", "report", "--measured", MEASURED]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let report: Value = serde_json::from_slice(&workspace.read(REPORT).unwrap()).unwrap();
    assert_eq!(
        [
            row(&report, "crawl-peak-1000", "foxhound"),
            row(&report, "crawl-pages-per-second", "foxhound"),
        ],
        [
            ("met".to_owned(), Value::Null),
            ("met".to_owned(), Value::Null),
        ]
    );
}

#[test]
fn startup_fails_closed_when_unified_host_lock_is_held() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        "target/test-tools.json",
        b"{\"collie\":\"/nonexistent/collie\",\"foxhound\":\"/nonexistent/foxhound\"}\n",
    );
    let lock_path = workspace.path().join("quiet-share.lock");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    lock_file.try_lock().unwrap();
    std::fs::write(
        workspace.path().join("quiet-share.lock.holder"),
        b"pid=4242 owner=competing-bench\n",
    )
    .unwrap();

    let outcome = workspace.xtask_with_env(
        &[
            "targets",
            "startup",
            "--tools",
            "target/test-tools.json",
            "--out",
            MEASURED,
            "--allow-dev-slot",
        ],
        &[("GOODFETCH_QUIET_SHARE_LOCK", lock_path.as_os_str())],
    );

    assert_eq!(
        outcome.code, 2,
        "stdout={}\nstderr={}",
        outcome.stdout, outcome.stderr
    );
    assert!(
        outcome.stderr.contains("exclusive host lock")
            && outcome.stderr.contains("competing-bench"),
        "expected host-lock refusal with holder label, got: {}",
        outcome.stderr
    );
}
