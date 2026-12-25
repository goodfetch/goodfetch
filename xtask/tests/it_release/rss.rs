//! The resident-memory check (ADRs 0071, 0094 and 0134): `xtask rss check`
//! holds each scenario's peak, measured on one Product's executable on one
//! platform, to the committed ceiling for that Product, platform and
//! scenario, and reports without gating while no ceilings file exists;
//! `xtask rss propose` turns 20 runs into ceilings at 1.5 times the highest
//! peak, rounded up to a whole MiB. Peaks and ceilings are fixtures here.

use std::process::Stdio;
#[cfg(unix)]
use std::time::{Duration, Instant};

use goodfetch_test_support::Tool;
use rstest::rstest;

use crate::common::workspace::{Outcome, Workspace, finding};

const MIB: u64 = 1024 * 1024;

/// The ceilings file the check reads by default.
const CEILINGS: &str = "ci/rss-ceilings.toml";

/// One peak of the peaks file, as `xtask rss measure` writes it.
fn peak(product: &str, platform: &str, scenario: &str, bytes: u64) -> String {
    format!(
        "{{\"product\":\"{product}\",\"platform\":\"{platform}\",\"scenario\":\"{scenario}\",\"bytes\":{bytes}}}\n"
    )
}

fn write_peaks(workspace: &Workspace, peaks: &[String]) {
    workspace.write("target/rss/peaks.jsonl", peaks.concat().as_bytes());
}

fn check(workspace: &Workspace) -> Outcome {
    workspace.xtask(&["rss", "check", "--peaks", "target/rss/peaks.jsonl"])
}

#[rstest]
#[case::under_its_ceiling(5 * MIB)]
#[case::at_its_ceiling(6 * MIB)]
fn a_peak_at_or_under_its_ceiling_passes(#[case] bytes: u64) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        CEILINGS,
        b"[collie.macos-arm64]\nidle-attached-engine = 6\n",
    );
    write_peaks(
        &workspace,
        &[peak("collie", "macos-arm64", "idle-attached-engine", bytes)],
    );

    let outcome = check(&workspace);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[test]
fn a_peak_over_its_ceiling_fails() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        CEILINGS,
        b"[collie.macos-arm64]\nidle-attached-engine = 6\n",
    );
    write_peaks(
        &workspace,
        &[peak(
            "collie",
            "macos-arm64",
            "idle-attached-engine",
            6 * MIB + 1,
        )],
    );

    let outcome = check(&workspace);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "rss-ceiling",
            "collie idle-attached-engine macos-arm64"
        )],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}

#[test]
fn with_no_ceilings_file_the_check_reports_and_gates_nothing() {
    let workspace = Workspace::from_fixture("empty");
    write_peaks(
        &workspace,
        &[
            peak("collie", "linux-x64", "idle-attached-engine", 3 * MIB),
            peak("foxhound", "linux-x64", "idle-attached-engine", 9 * MIB),
        ],
    );

    let outcome = check(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    insta::assert_snapshot!(outcome.stdout, @"
    ## Resident memory

    No ceilings file at `ci/rss-ceilings.toml`: the check reports and gates nothing until the owner approves the ceilings (ADR 0071).

    | Product | Scenario | Platform | Peak | Ceiling | Verdict | Performance target |
    |---|---|---|---:|---:|---|---|
    | collie | idle-attached-engine | linux-x64 | 3.00 MiB | none | not gated | 8.00 MiB: met |
    | foxhound | idle-attached-engine | linux-x64 | 9.00 MiB | none | not gated | 8.00 MiB: missed by 1.00 MiB |

    A Performance target informs the owner test and never fails a change (ADR 0134).
    ");
}

#[rstest]
#[case::collie_under_its_own_ceiling("collie", vec![])]
#[case::foxhound_over_its_own_ceiling(
    "foxhound",
    vec![finding("rss-ceiling", "foxhound idle-attached-engine macos-arm64")]
)]
fn each_peak_is_held_to_its_own_products_ceiling(
    #[case] product: &str,
    #[case] expected: Vec<crate::common::workspace::Finding>,
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        CEILINGS,
        b"[collie.macos-arm64]\nidle-attached-engine = 20\n\n[foxhound.macos-arm64]\nidle-attached-engine = 4\n",
    );
    write_peaks(
        &workspace,
        &[peak(
            product,
            "macos-arm64",
            "idle-attached-engine",
            10 * MIB,
        )],
    );

    let outcome = check(&workspace);

    assert_eq!(outcome.findings(), expected, "{}", outcome.stderr);
}

#[test]
fn a_collie_peak_is_never_judged_against_foxhounds_ceiling() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        CEILINGS,
        b"[foxhound.macos-arm64]\nidle-attached-engine = 4\n",
    );
    write_peaks(
        &workspace,
        &[peak(
            "collie",
            "macos-arm64",
            "idle-attached-engine",
            10 * MIB,
        )],
    );

    let outcome = check(&workspace);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[test]
fn a_peak_is_held_to_the_ceiling_of_the_platform_it_was_measured_on() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        CEILINGS,
        b"[collie.linux-x64]\nidle-attached-engine = 4\n\n[collie.windows-x64]\nidle-attached-engine = 20\n",
    );
    write_peaks(
        &workspace,
        &[peak(
            "collie",
            "windows-x64",
            "idle-attached-engine",
            10 * MIB,
        )],
    );

    let outcome = check(&workspace);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
}

#[test]
fn the_check_saves_each_peak_with_its_ceiling_for_the_drift_check() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(CEILINGS, b"[collie.linux-x64]\nidle-attached-engine = 6\n");
    write_peaks(
        &workspace,
        &[
            peak("collie", "linux-x64", "idle-attached-engine", 3 * MIB),
            peak("foxhound", "linux-x64", "idle-attached-engine", 5 * MIB),
        ],
    );

    let outcome = check(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let figures: serde_json::Value =
        serde_json::from_str(&workspace.read_text("target/junit/rss/perf-figures.json")).unwrap();
    assert_eq!(
        figures,
        serde_json::json!({
            "figures": [
                {
                    "subject": "rss/collie/idle-attached-engine",
                    "figure": "resident-memory",
                    "value": 3_145_728,
                    "ceiling": 6_291_456,
                },
                {
                    "subject": "rss/foxhound/idle-attached-engine",
                    "figure": "resident-memory",
                    "value": 5_242_880,
                },
            ],
        })
    );
}

#[test]
fn the_check_writes_each_peak_as_a_junit_test_case_with_its_figures() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(CEILINGS, b"[collie.linux-x64]\nidle-attached-engine = 6\n");
    write_peaks(
        &workspace,
        &[
            peak("collie", "linux-x64", "idle-attached-engine", 7 * MIB),
            peak("foxhound", "linux-x64", "idle-attached-engine", 5 * MIB),
        ],
    );

    let outcome = check(&workspace);

    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    insta::assert_snapshot!(workspace.read_text("target/junit/rss.xml"), @r#"
    <?xml version="1.0" encoding="UTF-8"?>
    <testsuites name="rss" tests="2" failures="1">
      <testsuite name="rss" tests="2" failures="1">
        <testcase classname="rss" name="collie idle-attached-engine" time="0">
          <properties>
            <property name="platform" value="linux-x64"/>
            <property name="peak-bytes" value="7340032"/>
            <property name="ceiling-bytes" value="6291456"/>
            <property name="target-bytes" value="8388608"/>
          </properties>
          <failure message="peak of 7.00 MiB over its ceiling of 6.00 MiB">peak of 7.00 MiB over its ceiling of 6.00 MiB</failure>
        </testcase>
        <testcase classname="rss" name="foxhound idle-attached-engine" time="0">
          <properties>
            <property name="platform" value="linux-x64"/>
            <property name="peak-bytes" value="5242880"/>
            <property name="target-bytes" value="8388608"/>
          </properties>
        </testcase>
      </testsuite>
    </testsuites>
    "#);
}

#[rstest]
#[case::cgroup_peak_first(false, Some(20 * MIB))]
#[case::pss_peak_first(true, Some(20 * MIB))]
#[case::no_cgroup_reading_on_the_pss_peak(false, None)]
fn the_check_gates_on_tree_pss_and_reports_the_highest_cgroup_peak_across_runs(
    #[case] reverse: bool,
    #[case] cgroup_at_pss_peak: Option<u64>,
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(CEILINGS, b"[collie.linux-x64]\nidle-attached-engine = 16\n");
    let trial = |pss, cgroup: Option<u64>| {
        let record = serde_json::json!({
            "product": "collie",
            "platform": "linux-x64",
            "scenario": "idle-attached-engine",
            "metric": "sum_pss",
            "bytes": pss,
            "cgroup_peak_bytes": cgroup,
        });
        format!("{record}\n")
    };
    let mut peaks = [
        trial(8 * MIB, Some(96 * MIB)),
        trial(16 * MIB, cgroup_at_pss_peak),
    ];
    if reverse {
        peaks.reverse();
    }
    write_peaks(&workspace, &peaks);

    let outcome = check(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let summary = outcome.stdout;
    assert!(
        summary.contains("| 16.00 MiB | 16.00 MiB | under |"),
        "{summary}"
    );
    assert!(summary.contains("max-cgroup-peak=96.00 MiB"), "{summary}");
    let junit = workspace.read_text("target/junit/rss.xml");
    assert!(
        junit.contains(r#"name="peak-bytes" value="16777216""#),
        "{junit}"
    );
    assert!(
        junit.contains(r#"name="max-cgroup-peak-bytes" value="100663296""#),
        "{junit}"
    );
}

fn pss_trial() -> String {
    let trial = serde_json::json!({
        "product": "collie", "platform": "linux-x64", "scenario": "idle-attached-engine",
        "metric": "sum_pss", "bytes": 16 * MIB, "cgroup_peak_bytes": 20 * MIB,
    });
    format!("{trial}\n")
}

fn cgroup_trial(product: &str, platform: &str, scenario: &str) -> String {
    let trial = serde_json::json!({
        "product": product, "platform": platform, "scenario": scenario,
        "metric": "cgroup_memory_peak", "bytes": 96 * MIB, "cgroup_peak_bytes": 96 * MIB,
        "fallback_metric": "cgroup_memory_peak", "fallback_reason": "no live sample",
        "invalid_samples": 1,
    });
    format!("{trial}\n")
}

#[rstest]
#[case::pss_first(false)]
#[case::fallback_first(true)]
fn mixed_linux_trials_check_and_record_pss_while_disclosing_the_kernel_peak(
    #[case] fallback_first: bool,
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(CEILINGS, b"[collie.linux-x64]\nidle-attached-engine = 16\n");
    let mut peaks = [
        pss_trial(),
        cgroup_trial("collie", "linux-x64", "idle-attached-engine"),
    ];
    if fallback_first {
        peaks.reverse();
    }
    write_peaks(&workspace, &peaks);

    let outcome = check(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let summary = outcome.stdout;
    assert!(
        summary.contains("| 16.00 MiB | 16.00 MiB | under |"),
        "{summary}"
    );
    assert!(summary.contains("metric=`sum_pss`"), "{summary}");
    assert!(summary.contains("max-cgroup-peak=96.00 MiB"), "{summary}");
    assert!(
        summary.contains("trials-without-pss=1 (not compared)"),
        "{summary}"
    );
    let junit = workspace.read_text("target/junit/rss.xml");
    assert!(
        junit.contains(r#"name="metric" value="sum_pss""#),
        "{junit}"
    );
    assert!(
        junit.contains(r#"name="trials-without-pss" value="1""#),
        "{junit}"
    );
    assert!(
        junit.contains(r#"name="cgroup-peak-bytes" value="20971520""#),
        "{junit}"
    );
    assert!(
        junit.contains(r#"name="max-cgroup-peak-bytes" value="100663296""#),
        "{junit}"
    );
    let figures: serde_json::Value =
        serde_json::from_str(&workspace.read_text("target/junit/rss/perf-figures.json")).unwrap();
    assert_eq!(figures["figures"][0]["value"], 16_777_216);
}

#[rstest]
#[case::product("foxhound", "linux-x64", "idle-attached-engine")]
#[case::platform("collie", "linux-arm64", "idle-attached-engine")]
#[case::scenario("collie", "linux-x64", "idle-daemon")]
fn mixed_linux_trials_keep_the_fallback_for_a_different_ceiling(
    #[case] product: &str,
    #[case] platform: &str,
    #[case] scenario: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        CEILINGS,
        format!("[{product}.{platform}]\n{scenario} = 16\n").as_bytes(),
    );
    write_peaks(
        &workspace,
        &[pss_trial(), cgroup_trial(product, platform, scenario)],
    );

    let outcome = check(&workspace);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "rss-ceiling",
            &format!("{product} {scenario} {platform}")
        )]
    );
    assert!(outcome.stdout.contains("fallback=`cgroup_memory_peak`"));
    assert!(
        !outcome.stdout.contains("trials-without-pss"),
        "every trial of a group without PSS is compared: {}",
        outcome.stdout
    );
}

#[rstest]
#[case::pss_and_fallback(20, 1, "idle-attached-engine = 24")]
#[case::only_fallback(0, 20, "idle-attached-engine = 144")]
fn mixed_linux_trials_propose_from_the_available_metric(
    #[case] pss: usize,
    #[case] fallback: usize,
    #[case] proposed: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    let mut peaks = vec![cgroup_trial("collie", "linux-x64", "idle-attached-engine"); fallback];
    peaks.extend(vec![pss_trial(); pss]);
    write_peaks(&workspace, &peaks);

    let outcome = workspace.xtask(&["rss", "propose", "--peaks", "target/rss/peaks.jsonl"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome.stdout.lines().any(|line| line == proposed),
        "{}",
        outcome.stdout
    );
}

#[test]
fn mixed_linux_trials_need_twenty_pss_readings_before_proposing_a_pss_ceiling() {
    let workspace = Workspace::from_fixture("empty");
    let mut peaks = vec![pss_trial(); 19];
    peaks.push(cgroup_trial("collie", "linux-x64", "idle-attached-engine"));
    write_peaks(&workspace, &peaks);

    let outcome = workspace.xtask(&["rss", "propose", "--peaks", "target/rss/peaks.jsonl"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("rss-runs", "collie idle-attached-engine linux-x64")]
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}

/// Collie's 20 runs on macOS arm64, the highest 3,500,000 bytes and not the
/// last.
const COLLIE_RUNS: [u64; 20] = [
    3_100_000, 3_200_000, 3_150_000, 3_300_000, 3_500_000, 3_120_000, 3_180_000, 3_220_000,
    3_260_000, 3_240_000, 3_110_000, 3_190_000, 3_230_000, 3_270_000, 3_210_000, 3_130_000,
    3_170_000, 3_250_000, 3_160_000, 3_140_000,
];

/// Foxhound's 20 runs on macOS arm64, the highest exactly 10 MiB.
const FOXHOUND_RUNS: [u64; 20] = [
    9_000_000, 9_100_000, 9_200_000, 9_300_000, 9_400_000, 9_500_000, 9_600_000, 9_700_000,
    9_800_000, 9_900_000, 10_000_000, 10_100_000, 10_200_000, 10_300_000, 10_400_000, 10_485_760,
    10_000_000, 9_000_000, 9_500_000, 9_900_000,
];

fn runs(product: &str, bytes: &[u64]) -> Vec<String> {
    bytes
        .iter()
        .map(|bytes| peak(product, "macos-arm64", "idle-attached-engine", *bytes))
        .collect()
}

#[test]
fn propose_gives_one_and_a_half_times_the_highest_of_twenty_peaks_rounded_up() {
    let workspace = Workspace::from_fixture("empty");
    write_peaks(
        &workspace,
        &[
            runs("collie", &COLLIE_RUNS),
            runs("foxhound", &FOXHOUND_RUNS),
        ]
        .concat(),
    );

    let outcome = workspace.xtask(&["rss", "propose", "--peaks", "target/rss/peaks.jsonl"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    insta::assert_snapshot!(outcome.stdout, @"
    # Proposed by `xtask rss propose`: 1.5 times the highest peak of 20 runs, rounded up to a whole MiB (ADR 0071).

    [collie.macos-arm64]
    idle-attached-engine = 6

    [foxhound.macos-arm64]
    idle-attached-engine = 15
    ");
}

#[test]
fn propose_refuses_fewer_than_twenty_runs() {
    let workspace = Workspace::from_fixture("empty");
    write_peaks(
        &workspace,
        &[
            runs("collie", &COLLIE_RUNS),
            runs("foxhound", &FOXHOUND_RUNS[..19]),
        ]
        .concat(),
    );

    let outcome = workspace.xtask(&["rss", "propose", "--peaks", "target/rss/peaks.jsonl"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "rss-runs",
            "foxhound idle-attached-engine macos-arm64"
        )],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
}

/// The probe samples live mappings when the child accepts hello and before
/// closing its input. The stand-in holds each allocation until that EOF.
#[cfg(target_os = "linux")]
fn probe_linux_tree(bytes: u64, child_bytes: Option<u64>) -> Outcome {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("allocation.rs", include_bytes!("rss/allocation.rs"));
    let built = workspace
        .rustc()
        .args(["--edition=2024", "-Dwarnings", "allocation.rs"])
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let executable = workspace.path().join("allocation");
    let root = bytes.to_string();
    let descendant = child_bytes.map(|size| size.to_string());
    let mut arguments = vec![
        "rss",
        "probe",
        "--scenario",
        "idle-attached-engine",
        "--needs",
        "collie",
        "--",
        executable.to_str().unwrap(),
        &root,
    ];
    arguments.extend(descendant.as_deref());
    xtask_with_systemd_user_env(&workspace, &arguments)
}

#[cfg(target_os = "linux")]
fn probe_allocation(bytes: u64) -> Outcome {
    probe_linux_tree(bytes, None)
}

/// Non-Linux (macOS and Windows): compiles and runs a native child that fills
/// `bytes` with incompressible `SplitMix64` bytes (preventing macOS's VM
/// compressor from shrinking `ri_phys_footprint` on zero/uniform pages and
/// avoiding Windows PowerShell's ~280 MiB .NET CLR baseline) and holds it live
/// past multiple 5 ms sampler ticks before exiting.
#[cfg(not(target_os = "linux"))]
fn probe_allocation(bytes: u64) -> Outcome {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        "incompressible_allocation.rs",
        include_bytes!("rss/incompressible_allocation.rs"),
    );
    let built = workspace
        .rustc()
        .args([
            "--edition=2024",
            "-O",
            "-Dwarnings",
            "incompressible_allocation.rs",
        ])
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let executable = workspace.path().join(format!(
        "incompressible_allocation{}",
        std::env::consts::EXE_SUFFIX
    ));
    let size = bytes.to_string();
    workspace.xtask(&["rss", "probe", "--", executable.to_str().unwrap(), &size])
}

/// Seam B: the peak reader, through the probe that runs one child.
#[rstest]
#[case::a_quarter_gibibyte(256 * MIB, 256 * MIB, 1024 * MIB)]
#[case::one_kibibyte(1024, 0, 256 * MIB)]
fn the_peak_reader_returns_a_known_allocations_order_of_magnitude(
    #[case] allocated: u64,
    #[case] at_least: u64,
    #[case] under: u64,
) {
    let outcome = probe_allocation(allocated);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let peak = probed(&outcome, "peak-bytes").unwrap();
    assert!(
        (at_least..under).contains(&peak),
        "{peak} bytes, outside {at_least}..{under}"
    );
    #[cfg(target_os = "linux")]
    assert!(
        probed(&outcome, "first-exchange-bytes").is_some_and(|bytes| bytes >= allocated),
        "{}",
        outcome.stdout
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_plain_probe_measures_the_command_as_workload_without_a_protocol_exchange() {
    let workspace = Workspace::from_fixture("empty");

    let outcome = workspace.xtask(&["rss", "probe", "--", "cat"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let peak = probed(&outcome, "peak-bytes").unwrap();
    assert_eq!(probed(&outcome, "workload-peak-bytes"), Some(peak));
    assert_eq!(probed(&outcome, "first-exchange-bytes"), None);
}

/// The figure the probe printed as `<name>=<n>`.
fn probed(outcome: &Outcome, name: &str) -> Option<u64> {
    outcome
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
        .map(|figure| figure.parse().unwrap())
}

/// Seam B on Linux: beside the peak, the probe reads the executable's own
/// file-backed pages from the child's mappings while it runs: some, and
/// far fewer than a peak that allocated 64 MiB.
#[cfg(target_os = "linux")]
#[test]
fn the_probe_reads_the_executables_own_pages_apart_from_the_peak() {
    let outcome = probe_allocation(64 * MIB);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let peak = probed(&outcome, "peak-bytes").unwrap();
    let executable = probed(&outcome, "executable-bytes").unwrap();
    assert!(
        executable > 0 && executable < 8 * MIB && peak >= 64 * MIB,
        "{executable} of {peak} bytes\n{}",
        outcome.stdout
    );
}

/// `cat` answers `hello` with `hello` itself, which no engine sends.
#[cfg(unix)]
#[test]
fn the_idle_attached_engine_scenario_fails_on_a_child_that_does_not_accept_hello() {
    let workspace = Workspace::from_fixture("empty");

    let outcome = workspace.xtask(&[
        "rss",
        "probe",
        "--scenario",
        "idle-attached-engine",
        "--needs",
        "collie",
        "--",
        "cat",
    ]);

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert_eq!(outcome.stdout, "");
}

/// An engine stops on a Goodfetch variable it does not know, so a stray one
/// of the shell running the check never reaches it. The child here answers
/// `hello` only when no such variable reached it.
#[cfg(unix)]
#[test]
fn the_idle_attached_engine_scenario_runs_the_engine_without_the_shell_s_goodfetch_variables() {
    let workspace = Workspace::from_fixture("empty");
    let engine = r#"test -z "$GOODFETCH_TEST_STRAY" || exit 3; read hello; echo '{"jsonrpc":"2.0","id":0,"result":{}}'; cat > /dev/null"#;

    let outcome = workspace.xtask_with_env(
        &[
            "rss",
            "probe",
            "--scenario",
            "idle-attached-engine",
            "--needs",
            "collie",
            "--",
            "sh",
            "-c",
            engine,
        ],
        &[("GOODFETCH_TEST_STRAY", std::ffi::OsStr::new("1"))],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome.stdout.starts_with("peak-bytes="),
        "{}",
        outcome.stdout
    );
}

#[test]
fn measure_fails_closed_when_unified_host_lock_is_held() {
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
        b"pid=5151 owner=competing-gate\n",
    )
    .unwrap();

    let outcome = workspace.xtask_with_env(
        &[
            "rss",
            "measure",
            "idle-attached-engine",
            "--tools",
            "target/test-tools.json",
            "--out",
            "target/rss/peaks.jsonl",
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
        outcome.stderr.contains("exclusive host lock") && outcome.stderr.contains("competing-gate"),
        "expected host-lock refusal with holder label, got: {}",
        outcome.stderr
    );
    assert_eq!(workspace.read("target/rss/peaks.jsonl"), None);
}

#[test]
fn measure_refuses_a_manifest_without_an_executable_the_scenario_runs_on() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        "target/test-tools.json",
        b"{\"collie\": \"/nonexistent/goodfetch-collie\"}\n",
    );
    let lock_path = workspace.path().join("rss-test.lock");

    let outcome = workspace.xtask_with_env(
        &[
            "rss",
            "measure",
            "--tools",
            "target/test-tools.json",
            "--out",
            "target/rss/peaks.jsonl",
            "--allow-dev-slot",
        ],
        &[("GOODFETCH_QUIET_SHARE_LOCK", lock_path.as_os_str())],
    );

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert_eq!(workspace.read("target/rss/peaks.jsonl"), None);
}

/// The test tool manifest of the commit's executables the scenarios run,
/// which `just test` builds, as `xtask rss measure` reads it.
fn real_tools(workspace: &Workspace) {
    let tools = goodfetch_test_support::tools().unwrap();
    let manifest = serde_json::json!({
        "collie": tools.path(Tool::Collie).unwrap(),
        "foxhound": tools.path(Tool::Foxhound).unwrap(),
        "proving_ground": tools.path(Tool::ProvingGround).unwrap(),
    });
    workspace.write("target/test-tools.json", manifest.to_string().as_bytes());
}

fn measure(workspace: &Workspace, scenario: &str) -> Outcome {
    let lock_path = workspace.path().join("rss-test.lock");
    workspace.xtask_with_env(
        &[
            "rss",
            "measure",
            scenario,
            "--tools",
            "target/test-tools.json",
            "--out",
            "target/rss/peaks.jsonl",
            "--allow-dev-slot",
        ],
        &[("GOODFETCH_QUIET_SHARE_LOCK", lock_path.as_os_str())],
    )
}

/// The peaks file's lines as (Product, scenario, bytes).
fn measured(workspace: &Workspace) -> Vec<(String, String, u64)> {
    workspace
        .read_text("target/rss/peaks.jsonl")
        .lines()
        .map(|line| {
            let peak: serde_json::Value = serde_json::from_str(line).unwrap();
            (
                peak["product"].as_str().unwrap().to_owned(),
                peak["scenario"].as_str().unwrap().to_owned(),
                peak["bytes"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn subjects(peaks: &[(String, String, u64)]) -> Vec<(&str, &str)> {
    peaks
        .iter()
        .map(|(product, scenario, _)| (product.as_str(), scenario.as_str()))
        .collect()
}

/// Each Product's Daemon is started, waited for until it prints its
/// runtime file, stopped over its own endpoint and measured once it exited:
/// the probe fails on a Daemon that is not stopped cleanly.
#[test]
fn the_idle_daemon_scenario_measures_each_products_daemon_once_stopped() {
    let workspace = Workspace::from_fixture("empty");
    real_tools(&workspace);

    let outcome = measure(&workspace, "idle-daemon");

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let peaks = measured(&workspace);
    assert_eq!(
        subjects(&peaks),
        [("collie", "idle-daemon"), ("foxhound", "idle-daemon")]
    );
    // A running Daemon holds well over a mebibyte.
    assert!(peaks.iter().all(|(_, _, bytes)| *bytes > MIB), "{peaks:?}");
}

/// A child that prints no runtime file is no Daemon to measure.
#[cfg(unix)]
#[test]
fn the_idle_daemon_scenario_fails_on_a_child_that_prints_no_runtime_file() {
    let workspace = Workspace::from_fixture("empty");

    let outcome = workspace.xtask(&[
        "rss",
        "probe",
        "--scenario",
        "idle-daemon",
        "--needs",
        "collie",
        "--",
        "sh",
        "-c",
        "echo not-a-runtime-file",
    ]);

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert_eq!(outcome.stdout, "");
}

/// How long a probe whose step failed may take to return: well under the
/// stand-in Daemon's own life, so a probe that waits for the Daemon to end
/// by itself fails here, and well over the scenario's idle time and the
/// Daemon's stop deadline.
#[cfg(unix)]
const PROBE_RETURNS_WITHIN: Duration = Duration::from_secs(60);

/// How long a stand-in Daemon lives, in seconds, unless it is killed.
#[cfg(unix)]
const STAND_IN_LIFE: u64 = 120;

/// Runs `xtask rss probe` of the idle-Daemon scenario on a stand-in that
/// prints `runtime_file` and then lives on, as a keep-alive Daemon does,
/// and returns its outcome and how long it took.
#[cfg(unix)]
fn probe_a_live_stand_in(
    workspace: &Workspace,
    runtime_file: &serde_json::Value,
) -> (Outcome, Duration) {
    let script = format!("printf '%s\\n' '{runtime_file}'; exec sleep {STAND_IN_LIFE}");
    let started = Instant::now();
    let outcome = workspace.xtask(&[
        "rss",
        "probe",
        "--scenario",
        "idle-daemon",
        "--needs",
        "collie",
        "--",
        "sh",
        "-c",
        &script,
    ]);
    (outcome, started.elapsed())
}

/// A stand-in's runtime file: its endpoint the Unix socket at `socket`.
#[cfg(unix)]
fn runtime_file(socket: &std::path::Path) -> serde_json::Value {
    serde_json::json!({
        "endpoint": { "unix": socket },
        "token": "t",
        "version": "0.0.0",
        "pid": 1,
    })
}

/// A Daemon whose endpoint refuses the probe's connection is still running:
/// the probe stops it and reports the failure, rather than wait for it to
/// end by itself, which a keep-alive Daemon never does.
#[cfg(unix)]
#[test]
fn the_idle_daemon_probe_stops_a_live_daemon_whose_connection_failed() {
    let workspace = Workspace::from_fixture("empty");

    let (outcome, took) = probe_a_live_stand_in(
        &workspace,
        &runtime_file(&workspace.path().join("absent.sock")),
    );

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert!(
        outcome.stderr.contains("connecting to the Daemon"),
        "{}",
        outcome.stderr
    );
    assert!(took < PROBE_RETURNS_WITHIN, "the probe took {took:?}");
}

/// A Daemon that answers `daemon.stop` but never exits fails the probe once
/// the stop deadline passed, and is killed.
#[cfg(unix)]
#[test]
fn the_idle_daemon_probe_fails_on_a_daemon_that_does_not_exit_once_stopped() {
    let workspace = Workspace::from_fixture("empty");
    let socket = workspace.path().join("daemon.sock");
    let _answering = answer_every_line(&socket);

    let (outcome, took) = probe_a_live_stand_in(&workspace, &runtime_file(&socket));

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert!(
        outcome.stderr.contains("did not exit"),
        "{}",
        outcome.stderr
    );
    assert!(took < PROBE_RETURNS_WITHIN, "the probe took {took:?}");
}

/// A stand-in Daemon's endpoint at `socket`, which answers each line of
/// each connection with a success, `hello` and `daemon.stop` alike.
#[cfg(unix)]
#[expect(
    clippy::disallowed_types,
    reason = "a test's stand-in for the Daemon binds its own Unix socket; ADR 0060's sockets govern product code"
)]
fn answer_every_line(socket: &std::path::Path) -> std::os::unix::net::UnixListener {
    use std::io::{BufRead as _, BufReader, Write as _};

    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    let serving = listener.try_clone().unwrap();
    std::thread::spawn(move || {
        for stream in serving.incoming() {
            let Ok(mut stream) = stream else { return };
            let reader = BufReader::new(stream.try_clone().unwrap());
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                let answer = serde_json::json!({
                    "jsonrpc": "2.0", "id": request["id"], "result": {},
                });
                if writeln!(stream, "{answer}").is_err() {
                    break;
                }
            }
        }
    });
    listener
}

/// Two idle-Daemon scenarios run at once, each Daemon in a home of its own:
/// neither holds anything the other needs.
#[test]
fn two_idle_daemon_scenarios_run_at_once() {
    let workspace = Workspace::from_fixture("empty");
    let tools = goodfetch_test_support::tools().unwrap();
    let collie = tools.path(Tool::Collie).unwrap();
    let probe = || {
        workspace
            .command(env!("CARGO_BIN_EXE_xtask"))
            .args([
                "rss",
                "probe",
                "--scenario",
                "idle-daemon",
                "--needs",
                "collie",
                "--",
            ])
            .arg(collie)
            .args(["daemon", "launched", "--keep-alive"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };

    let probes = [probe(), probe()];

    for probe in probes {
        let output = probe.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(
            String::from_utf8_lossy(&output.stdout).starts_with("peak-bytes="),
            "{stderr}"
        );
    }
}

/// A crawl that ends complete having fetched fewer pages than the site
/// holds measures no 1,000-page crawl: the probe fails.
#[test]
fn the_crawl_probe_fails_on_a_crawl_that_fetched_fewer_pages_than_the_site_holds() {
    let workspace = Workspace::from_fixture("empty");
    let tools = goodfetch_test_support::tools().unwrap();
    let foxhound = tools.path(Tool::Foxhound).unwrap();
    let address = serve_one_page();

    let outcome = workspace.xtask(&[
        "rss",
        "probe",
        "--scenario",
        "crawl-1000",
        "--needs",
        "foxhound",
        "--address",
        &address,
        "--",
        foxhound.to_str().unwrap(),
        "attached-engine",
    ]);

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert!(outcome.stderr.contains("1000 pages"), "{}", outcome.stderr);
}

/// A crawl that ends `complete` after all URLs were already admitted, yet
/// silently learned a `trap_path` rule over the site, must fail the probe
/// instead of masking a schedule-dependent completeness failure.
#[test]
fn the_crawl_probe_fails_when_foxhound_learns_an_unexpected_rule_on_the_site() {
    let workspace = Workspace::from_fixture("empty");
    let tools = goodfetch_test_support::tools().unwrap();
    let foxhound = tools.path(Tool::Foxhound).unwrap();
    let address = serve_identical_trap_pages();

    let outcome = workspace.xtask(&[
        "rss",
        "probe",
        "--scenario",
        "crawl-100",
        "--needs",
        "foxhound",
        "--address",
        &address,
        "--",
        foxhound.to_str().unwrap(),
        "attached-engine",
    ]);

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert!(
        outcome.stderr.contains("unexpected rules"),
        "{}",
        outcome.stderr
    );
}

/// A stand-in site whose first page links 105 identical sibling pages under
/// `/sites/100/2`..=`/sites/100/106`: every URL is admitted on page 1 so the
/// crawl finishes `complete` with 106 requests, yet the >100 duplicate leaf
/// pages in a row still teach a `trap_path` rule on `/sites/{number}/{number}`.
#[expect(
    clippy::disallowed_types,
    reason = "a test's stand-in site binds its own loopback socket; ADR 0060's sockets govern product code"
)]
fn serve_identical_trap_pages() -> String {
    use std::fmt::Write as _;
    use std::io::{BufRead as _, BufReader, Write as _};

    let mut root_links = String::new();
    for page in 2..=106 {
        let _ = writeln!(root_links, "<a href=\"/sites/100/{page}\">Page {page}</a>");
    }
    let root_body = format!(
        "<!doctype html><html><head><title>Same</title></head><body>\
         <main><article><h1>Same</h1></article><nav>{root_links}</nav></main></body></html>"
    );
    let leaf_body = "<!doctype html><html><head><title>Same</title></head><body>\
         <main><article><h1>Same</h1></article><nav><a href=\"/sites/100/1\">Home</a></nav></main></body></html>";

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            if reader.read_line(&mut request).is_err() {
                continue;
            }
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                line.clear();
            }
            let path = request.split(' ').nth(1).unwrap_or_default();
            let (status, body) = if path == "/sites/100/1" {
                ("200 OK", root_body.as_str())
            } else if path
                .strip_prefix("/sites/100/")
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|n| (2..=106).contains(&n))
            {
                ("200 OK", leaf_body)
            } else {
                ("404 Not Found", "")
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    address
}

/// A stand-in site whose first page, the 1,000-page site's, links nowhere,
/// every other path not found; returns its `<ip>:<port>`.
#[expect(
    clippy::disallowed_types,
    reason = "a test's stand-in site binds its own loopback socket; ADR 0060's sockets govern product code"
)]
fn serve_one_page() -> String {
    use std::io::{BufRead as _, BufReader, Write as _};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            if reader.read_line(&mut request).is_err() {
                continue;
            }
            // The rest of the head, up to its blank line.
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                line.clear();
            }
            let path = request.split(' ').nth(1).unwrap_or_default();
            let (status, body) = if path == "/sites/1000/1" {
                (
                    "200 OK",
                    "<!doctype html><html><body><p>One page.</p></body></html>",
                )
            } else {
                ("404 Not Found", "")
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    address
}

/// Foxhound's executable crawls the 1,000-page site of a Proving ground
/// `measure` serves outside the probe, so the peak is the engine's alone;
/// the probe fails on a crawl that does not finish complete.
#[test]
fn the_crawl_scenario_measures_foxhounds_crawl_of_the_proving_ground() {
    let workspace = Workspace::from_fixture("empty");
    real_tools(&workspace);

    let outcome = measure(&workspace, "crawl-1000");

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let peaks = measured(&workspace);
    assert_eq!(subjects(&peaks), [("foxhound", "crawl-1000")]);
    assert!(peaks[0].2 > MIB, "{peaks:?}");
}

/// A huge-pages row's home turns `governor.huge_pages` on through its user
/// configuration, which Foxhound's engine reads and runs with: on Linux
/// the row's crawl is measured; elsewhere, whose allocator the setting
/// does not change, the row is not run and says so.
#[test]
fn a_huge_pages_row_runs_its_crawl_with_the_setting_on_linux_alone() {
    let workspace = Workspace::from_fixture("empty");
    real_tools(&workspace);

    let outcome = measure(&workspace, "crawl-100-huge-pages");

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    if cfg!(target_os = "linux") {
        let peaks = measured(&workspace);
        assert_eq!(subjects(&peaks), [("foxhound", "crawl-100-huge-pages")]);
        assert!(peaks[0].2 > MIB, "{peaks:?}");
    } else {
        assert!(outcome.stdout.contains("Linux alone"), "{}", outcome.stdout);
        assert_eq!(workspace.read("target/rss/peaks.jsonl"), None);
    }
}

#[test]
fn the_crawl_scenario_refuses_a_manifest_without_the_proving_ground() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        "target/test-tools.json",
        b"{\"collie\": \"/nonexistent/goodfetch-collie\", \"foxhound\": \"/nonexistent/goodfetch-foxhound\"}\n",
    );

    let outcome = measure(&workspace, "crawl-1000");

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert!(
        outcome.stderr.contains("Proving ground"),
        "{}",
        outcome.stderr
    );
    assert_eq!(workspace.read("target/rss/peaks.jsonl"), None);
}

/// The string value the probe printed as `<name>=<value>`.
#[cfg(target_os = "linux")]
fn probed_str<'a>(outcome: &'a Outcome, name: &str) -> Option<&'a str> {
    outcome
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
}

#[cfg(target_os = "linux")]
fn xtask_with_systemd_user_env(workspace: &Workspace, args: &[&str]) -> Outcome {
    let forwarded_owned: Vec<(&str, std::ffi::OsString)> =
        ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"]
            .into_iter()
            .filter_map(|name| std::env::var_os(name).map(|value| (name, value)))
            .collect();
    let forwarded: Vec<(&str, &std::ffi::OsStr)> = forwarded_owned
        .iter()
        .map(|(name, value)| (*name, value.as_os_str()))
        .collect();
    workspace.xtask_with_env(args, &forwarded)
}

/// On Linux, `xtask rss probe` runs the child tree inside a rootless `cgroup v2`
/// leaf, captures a descendant's memory in simultaneous `sum(PSS)`
/// plus working-set bytes, and distinguishes the child's individual peak from
/// the whole-group maximum (#4727).
#[cfg(target_os = "linux")]
#[test]
fn linux_rootless_cgroup_v2_probe_captures_forked_child_sum_pss_and_distinguishes_group_max() {
    let outcome = probe_linux_tree(20 * MIB, Some(48 * MIB));

    assert_eq!(
        outcome.code, 0,
        "stdout={}\nstderr={}",
        outcome.stdout, outcome.stderr
    );
    assert!(
        outcome.stdout.starts_with("peak-bytes="),
        "peak-bytes must remain the first stdout line:\n{}",
        outcome.stdout
    );
    assert_eq!(
        probed_str(&outcome, "metric"),
        Some("sum_pss"),
        "stdout={}",
        outcome.stdout
    );
    let peak = probed(&outcome, "peak-bytes").expect("peak-bytes emitted");
    let working_set = probed(&outcome, "working-set-bytes").expect("working-set-bytes emitted");
    let child_peak = probed(&outcome, "child-peak-bytes").expect("child-peak-bytes emitted");
    let descendants =
        probed(&outcome, "descendants-observed").expect("descendants-observed emitted");

    assert!(
        descendants >= 1,
        "expected at least 1 forked descendant, got {descendants}\n{}",
        outcome.stdout
    );
    assert!(
        child_peak >= 40 * MIB,
        "expected forked child peak >= 40 MiB, got {child_peak}\n{}",
        outcome.stdout
    );
    // Both allocations are live at the first exchange and stay live through idle.
    assert!(
        probed(&outcome, "first-exchange-bytes").is_some_and(|bytes| bytes >= 64 * MIB)
            && probed(&outcome, "idle-bytes").is_some_and(|bytes| bytes >= 64 * MIB),
        "{}",
        outcome.stdout
    );
    assert!(
        peak >= 64 * MIB && peak > child_peak,
        "expected simultaneous group peak >= 64 MiB and > child peak ({child_peak}), got {peak}\n{}",
        outcome.stdout
    );
    assert!(
        working_set >= 48 * MIB,
        "expected working-set-bytes >= 48 MiB, got {working_set}\n{}",
        outcome.stdout
    );
    if host_has_delegated_cgroup_v2() {
        let cgroup_peak = probed(&outcome, "cgroup-peak-bytes").unwrap_or_else(|| {
            panic!(
                "delegated cgroup v2 is available on this host, so cgroup-peak-bytes must be present:\n{}",
                outcome.stdout
            )
        });
        assert!(
            cgroup_peak >= child_peak,
            "expected cgroup-peak-bytes ({cgroup_peak}) >= child-peak-bytes ({child_peak})\n{}",
            outcome.stdout
        );
        assert_eq!(
            probed_str(&outcome, "fallback-metric"),
            None,
            "delegated cgroup v2 probe must not silently fall back:\n{}",
            outcome.stdout
        );
        assert_eq!(
            probed_str(&outcome, "fallback-reason"),
            None,
            "delegated cgroup v2 probe must not report fallback-reason:\n{}",
            outcome.stdout
        );
    } else {
        assert_eq!(
            probed_str(&outcome, "fallback-metric"),
            Some("sum_pss"),
            "without delegated cgroup v2, probe must disclose fallback-metric=sum_pss:\n{}",
            outcome.stdout
        );
        assert!(
            probed_str(&outcome, "fallback-reason").is_some(),
            "without delegated cgroup v2, probe must disclose fallback-reason:\n{}",
            outcome.stdout
        );
    }
}

#[cfg(target_os = "linux")]
fn host_has_delegated_cgroup_v2() -> bool {
    if !std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
        return false;
    }
    if let Ok(raw) = std::fs::read_to_string("/proc/self/cgroup")
        && let Some(rel) = raw
            .lines()
            .find_map(|line| line.strip_prefix("0::").map(str::trim))
            .filter(|p| !p.is_empty())
    {
        let self_dir = std::path::PathBuf::from(format!("/sys/fs/cgroup{rel}"));
        let mut dirs = vec![self_dir.clone()];
        if let Some(parent) = self_dir.parent()
            && parent.starts_with("/sys/fs/cgroup")
            && parent != std::path::Path::new("/sys/fs/cgroup")
        {
            dirs.push(parent.to_path_buf());
        }
        for dir in dirs {
            if std::fs::read_to_string(dir.join("cgroup.subtree_control"))
                .is_ok_and(|s| s.split_whitespace().any(|c| c == "memory"))
            {
                let probe_dir = dir.join(format!("goodfetch-it-probe-{}", std::process::id()));
                if std::fs::create_dir(&probe_dir).is_ok() {
                    let has_memory = probe_dir.join("memory.current").is_file()
                        && probe_dir.join("memory.peak").is_file();
                    let _ = std::fs::remove_dir(&probe_dir);
                    if has_memory {
                        return true;
                    }
                }
            }
        }
    }
    let scope_probe = concat!(
        "rel=\"\"; ",
        "while IFS= read -r line; do ",
        "case \"$line\" in 0::*) rel=${line#0::}; break ;; esac; ",
        "done < /proc/self/cgroup; ",
        "case \"$rel\" in *.scope) ;; *) exit 1 ;; esac; ",
        "[ -r \"/sys/fs/cgroup$rel/memory.current\" ] && [ -r \"/sys/fs/cgroup$rel/memory.peak\" ]",
    );
    std::process::Command::new("systemd-run")
        .args([
            "--user",
            "--scope",
            "--quiet",
            "-p",
            "MemoryAccounting=yes",
            "--",
            "/bin/sh",
            "-c",
            scope_probe,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(unix)]
fn write_standin_attached_engine(workspace: &Workspace) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let engine_script = workspace.path().join("standin-engine.sh");
    std::fs::write(
        &engine_script,
        "#!/bin/sh\nread hello\necho '{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{}}'\ncat > /dev/null\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&engine_script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&engine_script, perms).unwrap();
    engine_script
}

/// The additive probe stdout protocol (`peak-bytes`, `metric=sum_pss`,
/// `working-set-bytes`, and phase figures) round-trips cleanly through
/// `xtask rss measure`, `peaks.jsonl`, `xtask rss check`, and `xtask targets report` (#4727).
#[cfg(unix)]
#[test]
fn stdout_protocol_round_trips_through_measure_check_and_targets_reader() {
    let workspace = Workspace::from_fixture("empty");
    let engine_script = write_standin_attached_engine(&workspace);
    let manifest = serde_json::json!({ "collie": engine_script, "foxhound": engine_script });
    workspace.write("target/test-tools.json", manifest.to_string().as_bytes());
    let lock_path = workspace.path().join("rss-roundtrip.lock");

    let measured = workspace.xtask_with_env(
        &[
            "rss",
            "measure",
            "idle-attached-engine",
            "--tools",
            "target/test-tools.json",
            "--out",
            "target/rss/peaks.jsonl",
            "--allow-dev-slot",
        ],
        &[("GOODFETCH_QUIET_SHARE_LOCK", lock_path.as_os_str())],
    );
    assert_eq!(
        measured.code, 0,
        "stdout={}\nstderr={}",
        measured.stdout, measured.stderr
    );

    let peaks_text = workspace.read_text("target/rss/peaks.jsonl");
    let records: Vec<serde_json::Value> = peaks_text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 2, "{peaks_text}");
    for record in &records {
        assert!(record["bytes"].as_u64().unwrap() > 0, "{record}");
        if cfg!(target_os = "linux") {
            assert_eq!(record["metric"].as_str(), Some("sum_pss"), "{record}");
        } else {
            assert!(record["metric"].as_str().is_some(), "{record}");
        }
        assert!(
            record["working_set_bytes"].as_u64().unwrap() > 0,
            "{record}"
        );
        assert!(
            record["first_exchange_bytes"].as_u64().unwrap() > 0,
            "{record}"
        );
        assert!(record["idle_bytes"].as_u64().unwrap() > 0, "{record}");
    }

    let checked = check(&workspace);
    assert_eq!(checked.code, 0, "{}", checked.stderr);
    assert!(
        checked.stdout.contains("### Probe metrics and disclosures")
            && checked.stdout.contains("working-set=")
            && checked.stdout.contains("first-exchange=")
            && checked.stdout.contains("idle="),
        "{}",
        checked.stdout
    );
    let junit = workspace.read_text("target/junit/rss.xml");
    assert!(
        junit.contains("name=\"metric\"")
            && junit.contains("name=\"working-set-bytes\"")
            && junit.contains("name=\"first-exchange-bytes\"")
            && junit.contains("name=\"idle-bytes\""),
        "{junit}"
    );

    workspace.write("target/targets/peaks.jsonl", peaks_text.as_bytes());
    let targets = workspace.xtask(&[
        "targets",
        "report",
        "--measured",
        "target/targets",
        "--spider",
        "target/bench/absent-compare.json",
    ]);
    assert_eq!(targets.code, 0, "{}", targets.stderr);
    let report: serde_json::Value =
        serde_json::from_str(&workspace.read_text("target/targets/report.json")).unwrap();
    let collie_idle = report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["target"] == "idle-attached-engine" && r["product"] == "collie")
        .unwrap();
    if cfg!(target_os = "linux") {
        assert_eq!(collie_idle["metric"].as_str(), Some("sum_pss"));
    } else {
        assert!(collie_idle["metric"].as_str().is_some());
    }
    assert!(
        collie_idle["working_set"].as_str().is_some(),
        "{collie_idle}"
    );
}

/// `xtask rss check` discloses fallback metrics and invalid samples in both
/// its Markdown summary and its JUnit XML properties (#4727).
#[test]
fn check_discloses_fallback_metric_and_invalid_samples_in_summary_and_junit() {
    let workspace = Workspace::from_fixture("empty");
    let peak_line = serde_json::json!({
        "product": "collie",
        "platform": "linux-x64",
        "scenario": "idle-attached-engine",
        "bytes": 4 * MIB,
        "metric": "cgroup_memory_peak",
        "working_set_bytes": 3 * MIB,
        "fallback_metric": "cgroup_memory_peak",
        "fallback_reason": "sum_pss collected no live sample before process exit",
        "invalid_samples": 1,
        "invalid_sample_reason": "process exited before live sum_pss sample",
    })
    .to_string();
    write_peaks(&workspace, &[format!("{peak_line}\n")]);

    let outcome = check(&workspace);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome.stdout.contains("fallback=`cgroup_memory_peak`")
            && outcome.stdout.contains("invalid-samples=1")
            && outcome
                .stdout
                .contains("process exited before live sum_pss sample"),
        "{}",
        outcome.stdout
    );
    let junit = workspace.read_text("target/junit/rss.xml");
    assert!(
        junit.contains("name=\"fallback-metric\" value=\"cgroup_memory_peak\"")
            && junit.contains("name=\"invalid-samples\" value=\"1\"")
            && junit.contains(
                "name=\"invalid-sample-reason\" value=\"process exited before live sum_pss sample\""
            ),
        "{junit}"
    );
}

/// Under decision D3 (Two-Speed Operating Model), RSS ceiling enforcement runs
/// strictly on demand (`just rss`, `just rss-check`), at milestone `#1933`, and
/// in Release-suite checkpoints (`just release`, `ci/release/cell.sh rss`),
/// never inside fast PR merge gates (`quick`, `t2`), while leaving owner
/// ceiling approval intact under `#440` and `#1932` (#4727).
#[test]
fn rss_ceilings_stay_out_of_fast_pr_merge_gates_and_preserve_owner_approval_checkpoints() {
    let workspace = Workspace::from_fixture("empty");
    for form in ["quick", "t2"] {
        let steps = workspace.xtask(&["gate", "steps", "--form", form]);
        assert_eq!(steps.code, 0, "form={form}: {}", steps.stderr);
        assert!(
            !steps.stdout.contains("rss"),
            "fast PR merge gate form `{form}` must never invoke RSS checks:\n{}",
            steps.stdout
        );
    }

    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let quick_sh = std::fs::read_to_string(repo_root.join("ci/quick.sh")).unwrap();
    assert!(
        !quick_sh.contains("rss"),
        "ci/quick.sh must never invoke RSS checks"
    );
    let perf_just = std::fs::read_to_string(repo_root.join("ci/just/perf.just")).unwrap();
    assert!(
        perf_just.contains("rss *scenarios:") && perf_just.contains("rss-check "),
        "ci/just/perf.just must expose on-demand rss and rss-check recipes"
    );
    let release_just = std::fs::read_to_string(repo_root.join("ci/just/release.just")).unwrap();
    assert!(
        release_just.contains("\"$just\" rss"),
        "ci/just/release.just must wire rss into Release checkpoints"
    );
    let cell_sh = std::fs::read_to_string(repo_root.join("ci/release/cell.sh")).unwrap();
    assert!(
        cell_sh.contains("rss check --peaks"),
        "ci/release/cell.sh must wire rss check into Release cells"
    );
    assert!(
        !repo_root.join(CEILINGS).exists(),
        "ci/rss-ceilings.toml must remain uncommitted until owner approval under #440/#1932"
    );
}
