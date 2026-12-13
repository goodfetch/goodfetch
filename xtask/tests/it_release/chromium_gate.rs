//! Seam A (`xtask chromium gate`, ADR 0074, ticket #400):
//! two Git tree hashes (build inputs vs test inputs, outputs excluded),
//! build and verdict attestations, HTTP profile check (spec #600), empty
//! manifest fast pass, and merge-queue mismatch refusal.
//! Declares no Feature (#325, Out of Scope, ambiguity 9).

use serde_json::json;

use crate::common::workspace::{Workspace, finding};

fn init_git(workspace: &Workspace) {
    let run = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .current_dir(workspace.path())
            .args(args)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
}

fn fixture_chromium_workspace() -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    init_git(&workspace);
    // Build inputs under chromium/
    workspace.write(
        "chromium/version.toml",
        b"version = \"136.0.7103.0\"\nungoogled_tag = \"136.0.7103.0-1\"\n",
    );
    workspace.write("chromium/patches/0001-seed.patch", b"--- a\n+++ b\n");
    workspace.write("chromium/args.gn", b"is_official_build = true\n");
    // Test inputs
    workspace.write("chromium/wpt.toml", b"commit = \"aaaa1111\"\n");
    workspace.write("chromium/khronos.toml", b"commit = \"bbbb2222\"\n");
    workspace.write(
        "chromium/expectations/gtest/unit_tests-linux.filter",
        b"# clean\n",
    );
    workspace.write("chromium/launch-args.json", b"[\"--headless=new\"]\n");
    workspace.write(
        ".github/workflows/chromium-build-gate.yml",
        b"name: Chromium build gate\n",
    );
    // Outputs (must be in neither hash)
    workspace.write("chromium/manifest.json", b"{\"builds\": []}\n");
    workspace.write("chromium/protocol.json", b"{\"domains\": []}\n");
    workspace.write(
        "chromium/http-profiles/linux-x64.json",
        b"{\"ja4\": \"t13d\"}\n",
    );
    workspace
}

pub(crate) fn parse_hashes(stdout: &str) -> (String, String) {
    let mut build = None;
    let mut test = None;
    for line in stdout.lines() {
        if let Some(value) = line.strip_prefix("build_inputs=") {
            build = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("test_inputs=") {
            test = Some(value.to_owned());
        }
    }
    (
        build.expect("build_inputs= line"),
        test.expect("test_inputs= line"),
    )
}

#[test]
fn build_and_test_hashes_track_their_inputs_and_ignore_outputs() {
    let workspace = fixture_chromium_workspace();
    let initial = workspace.xtask(&["chromium", "gate", "hashes"]);
    assert_eq!(initial.code, 0, "{}{}", initial.stdout, initial.stderr);
    let (build_0, test_0) = parse_hashes(&initial.stdout);
    assert_eq!(
        build_0.len(),
        40,
        "Git tree hash is 40 hex chars: {build_0}"
    );
    assert_eq!(test_0.len(), 40, "Git tree hash is 40 hex chars: {test_0}");

    // Changing outputs (manifest, protocol JSON, HTTP profile) changes NEITHER hash.
    workspace.write(
        "chromium/manifest.json",
        b"{\"builds\": [{\"platform\": \"linux-x64\", \"digest\": \"sha256:abc\"}]}\n",
    );
    workspace.write(
        "chromium/protocol.json",
        b"{\"domains\": [{\"domain\": \"Page\"}]}\n",
    );
    workspace.write(
        "chromium/http-profiles/linux-x64.json",
        b"{\"ja4\": \"changed\"}\n",
    );
    let after_outputs = workspace.xtask(&["chromium", "gate", "hashes"]);
    assert_eq!(
        after_outputs.code, 0,
        "{}{}",
        after_outputs.stdout, after_outputs.stderr
    );
    assert_eq!(
        parse_hashes(&after_outputs.stdout),
        (build_0.clone(), test_0.clone())
    );

    // Changing a build input changes ONLY build_inputs.
    workspace.write(
        "chromium/patches/0001-seed.patch",
        b"--- a\n+++ b\n+changed\n",
    );
    let after_build = workspace.xtask(&["chromium", "gate", "hashes"]);
    assert_eq!(after_build.code, 0);
    let (build_1, test_1) = parse_hashes(&after_build.stdout);
    assert_ne!(build_1, build_0);
    assert_eq!(test_1, test_0);

    // Changing a test input (workflow file) changes ONLY test_inputs.
    workspace.write(
        ".github/workflows/chromium-build-gate.yml",
        b"name: Chromium build gate v2\n",
    );
    let after_test = workspace.xtask(&["chromium", "gate", "hashes"]);
    assert_eq!(after_test.code, 0);
    let (build_2, test_2) = parse_hashes(&after_test.stdout);
    assert_eq!(build_2, build_1);
    assert_ne!(test_2, test_1);
}

#[test]
fn an_empty_manifest_passes_and_builds_nothing() {
    let workspace = fixture_chromium_workspace();
    let outcome = workspace.xtask(&[
        "chromium",
        "gate",
        "check",
        "--event",
        "pull_request",
        "--junit",
        "target/junit/chromium-build.xml",
    ]);
    assert_eq!(outcome.code, 0, "{}{}", outcome.stdout, outcome.stderr);
    assert!(
        outcome.stdout.contains("verdict=pass"),
        "{}",
        outcome.stdout
    );
    assert!(
        workspace
            .path()
            .join("target/junit/chromium-build.xml")
            .is_file(),
        "JUnit file written"
    );
}

fn setup_attested_workspace() -> (Workspace, String, String, String) {
    let workspace = fixture_chromium_workspace();
    let hashes = workspace.xtask(&["chromium", "gate", "hashes"]);
    let (build_hash, test_hash) = parse_hashes(&hashes.stdout);

    let digest =
        "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned();
    let manifest = json!({
        "builds": [{
            "platform": "linux-x64",
            "digest": digest,
            "http_profile": "chromium/http-profiles/linux-x64.json"
        }]
    });
    workspace.write("chromium/manifest.json", manifest.to_string().as_bytes());
    (workspace, digest, build_hash, test_hash)
}

#[test]
fn fast_path_passes_when_attestations_and_http_profile_match() {
    let (workspace, digest, build_hash, test_hash) = setup_attested_workspace();
    let good_attestations = json!({
        "builds": [{ "digest": digest, "build_inputs": build_hash }],
        "verdicts": [{ "digest": digest, "build_inputs": build_hash, "test_inputs": test_hash }]
    });
    workspace.write(
        "attestations.json",
        good_attestations.to_string().as_bytes(),
    );

    let ok = workspace.xtask(&[
        "chromium",
        "gate",
        "check",
        "--event",
        "merge_group",
        "--attestations",
        "attestations.json",
    ]);
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);
    assert!(ok.stdout.contains("fast_path=hit"), "{}", ok.stdout);

    // Missing HTTP profile in repository -> fails (spec #600 comment on #400).
    workspace.remove("chromium/http-profiles/linux-x64.json");
    let missing_profile = workspace.xtask(&[
        "chromium",
        "gate",
        "check",
        "--event",
        "pull_request",
        "--attestations",
        "attestations.json",
    ]);
    assert_eq!(
        missing_profile.code, 1,
        "{}{}",
        missing_profile.stdout, missing_profile.stderr
    );
    assert!(
        missing_profile
            .findings()
            .contains(&finding("missing-http-profile", "linux-x64")),
        "{:?}",
        missing_profile.findings()
    );
}

#[test]
fn fast_path_fails_when_verdict_or_build_attestation_mismatches() {
    let (workspace, digest, build_hash, test_hash) = setup_attested_workspace();

    // Verdict naming another head's test hash -> fails fast path (and merge queue).
    let wrong_verdict = json!({
        "builds": [{ "digest": digest, "build_inputs": build_hash }],
        "verdicts": [{ "digest": digest, "build_inputs": build_hash, "test_inputs": "0000000000000000000000000000000000000000" }]
    });
    workspace.write("attestations.json", wrong_verdict.to_string().as_bytes());
    let bad_verdict = workspace.xtask(&[
        "chromium",
        "gate",
        "check",
        "--event",
        "merge_group",
        "--attestations",
        "attestations.json",
    ]);
    assert_eq!(
        bad_verdict.code, 1,
        "{}{}",
        bad_verdict.stdout, bad_verdict.stderr
    );
    assert!(
        bad_verdict
            .findings()
            .contains(&finding("verdict-attestation-mismatch", "linux-x64")),
        "{:?}",
        bad_verdict.findings()
    );

    // Build attestation naming other build inputs -> fails.
    let wrong_build = json!({
        "builds": [{ "digest": digest, "build_inputs": "1111111111111111111111111111111111111111" }],
        "verdicts": [{ "digest": digest, "build_inputs": build_hash, "test_inputs": test_hash }]
    });
    workspace.write("attestations.json", wrong_build.to_string().as_bytes());
    let bad_build = workspace.xtask(&[
        "chromium",
        "gate",
        "check",
        "--event",
        "pull_request",
        "--attestations",
        "attestations.json",
    ]);
    assert_eq!(
        bad_build.code, 1,
        "{}{}",
        bad_build.stdout, bad_build.stderr
    );
    assert!(
        bad_build
            .findings()
            .contains(&finding("build-attestation-mismatch", "linux-x64")),
        "{:?}",
        bad_build.findings()
    );
}

#[test]
#[expect(
    clippy::disallowed_types,
    reason = "loopback stand-in for GitHub's attestations REST API in integration test"
)]
fn fetches_github_attestations_via_api_when_attestations_flag_is_omitted() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    let (workspace, digest, build_hash, test_hash) = setup_attested_workspace();
    let build_stmt = serde_json::json!({
        "predicate": { "build_inputs": build_hash }
    })
    .to_string();
    let verdict_stmt = serde_json::json!({
        "predicate": { "build_inputs": build_hash, "test_inputs": test_hash }
    })
    .to_string();
    let api_body = serde_json::json!({
        "attestations": [
            { "bundle": { "dsseEnvelope": { "payload": data_encoding::BASE64.encode(build_stmt.as_bytes()) } } },
            { "bundle": { "dsseEnvelope": { "payload": data_encoding::BASE64.encode(verdict_stmt.as_bytes()) } } }
        ]
    })
    .to_string();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let expected_digest = digest.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]);
        assert!(req.contains(&expected_digest), "unexpected request: {req}");
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            api_body.len(),
            api_body
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(workspace.path())
        .env("GITHUB_API_URL", format!("http://{addr}"))
        .env("GITHUB_REPOSITORY", "goodfetch/goodfetch")
        .args(["chromium", "gate", "check", "--event", "pull_request"])
        .output()
        .unwrap();
    server.join().unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stdout}{stderr}");
    assert!(stdout.contains("fast_path=hit"), "{stdout}");
}

fn synthetic_pairs(count: usize, control: f64, ratio: f64) -> Vec<serde_json::Value> {
    (0..count)
        .map(|idx| {
            let jitter = if idx % 2 == 0 { 1.001 } else { 0.999 };
            json!({
                "pair_index": idx,
                "control": control * jitter,
                "goodfetch": control * jitter * ratio,
            })
        })
        .collect()
}

fn write_perf_delta_fixture(
    workspace: &Workspace,
    rel: &str,
    speedometer_ratio: f64,
    crossbench_pairs: usize,
    tool_license_override: Option<&str>,
) {
    let license = tool_license_override.unwrap_or("BSD-3-Clause");
    let fixture = json!({
        "tools": [
            { "name": "crossbench", "license_spdx": license },
            { "name": "browsertime", "license_spdx": "MIT" },
            { "name": "playwright", "license_spdx": "Apache-2.0" }
        ],
        "crossbench": {
            "speedometer_3_1": synthetic_pairs(crossbench_pairs, 25.0, speedometer_ratio),
            "jetstream_3": synthetic_pairs(crossbench_pairs, 320.0, 1.002),
            "motionmark_1_3": synthetic_pairs(crossbench_pairs, 1800.0, 0.998)
        },
        "page_loads": {
            "lcp_ms": synthetic_pairs(12, 420.0, 1.003),
            "loaf_ge_50ms_ms": synthetic_pairs(12, 65.0, 1.002)
        },
        "multi_page_pss_kib": {
            "pages_1": synthetic_pairs(6, 180_000.0, 1.004),
            "pages_8": synthetic_pairs(6, 520_000.0, 1.003),
            "pages_16": synthetic_pairs(6, 940_000.0, 1.005)
        }
    });
    workspace.write(rel, fixture.to_string().as_bytes());
}

fn workspace_with_allowlist() -> Workspace {
    let workspace = fixture_chromium_workspace();
    workspace.write(
        "license-allowlist.toml",
        include_bytes!("../../../license-allowlist.toml"),
    );
    workspace
}

#[test]
fn chromium_perf_delta_flags_3pct_speedometer_regression_informational_vs_blocking_and_preserves_empty_manifest_fast_pass()
 {
    let workspace = workspace_with_allowlist();
    write_perf_delta_fixture(&workspace, "target/perf-equivalent.json", 0.999, 12, None);
    write_perf_delta_fixture(&workspace, "target/perf-regressed.json", 0.97, 12, None);

    // 1. Equivalent fixture passes in blocking mode.
    let eq = workspace.xtask(&[
        "chromium",
        "gate",
        "perf-delta",
        "--input",
        "target/perf-equivalent.json",
        "--mode",
        "blocking",
        "--out",
        "target/eq-report.json",
    ]);
    assert_eq!(eq.code, 0, "stdout={}\nstderr={}", eq.stdout, eq.stderr);
    let eq_report: serde_json::Value =
        serde_json::from_str(&workspace.read_text("target/eq-report.json")).unwrap();
    assert_eq!(eq_report["regressions_count"], 0);

    // 2. 3% Speedometer regression against ±2% D1 TOST exits 0 in default informational mode
    // with a clear structured regression report.
    let info = workspace.xtask(&[
        "chromium",
        "gate",
        "perf-delta",
        "--input",
        "target/perf-regressed.json",
        "--out",
        "target/info-report.json",
    ]);
    assert_eq!(
        info.code, 0,
        "informational mode must exit 0:\nstdout={}\nstderr={}",
        info.stdout, info.stderr
    );
    let info_report: serde_json::Value =
        serde_json::from_str(&workspace.read_text("target/info-report.json")).unwrap();
    assert_eq!(info_report["mode"], "informational");
    assert_eq!(info_report["regressions_count"], 1);
    let speedo = info_report["suites"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "crossbench/speedometer_3_1")
        .unwrap();
    assert_eq!(speedo["standing"], "behind");
    assert_eq!(speedo["regression_flagged"], true);

    // 3. Blocking mode fails closed (exit 1) on the same 3% Speedometer regression.
    let blocking = workspace.xtask(&[
        "chromium",
        "gate",
        "perf-delta",
        "--input",
        "target/perf-regressed.json",
        "--mode",
        "blocking",
    ]);
    assert_eq!(
        blocking.code, 1,
        "blocking mode must fail closed on 3% regression:\nstdout={}\nstderr={}",
        blocking.stdout, blocking.stderr
    );
    assert_eq!(
        blocking.findings(),
        vec![finding(
            "chromium-perf-regression",
            "crossbench/speedometer_3_1"
        )]
    );

    // 4. Empty manifest still fast-passes even when --perf-delta and --perf-delta-mode blocking are passed.
    let fast_pass = workspace.xtask(&[
        "chromium",
        "gate",
        "check",
        "--event",
        "pull_request",
        "--perf-delta",
        "target/perf-regressed.json",
        "--perf-delta-mode",
        "blocking",
    ]);
    assert_eq!(
        fast_pass.code, 0,
        "empty manifest must preserve fast-pass:\nstdout={}\nstderr={}",
        fast_pass.stdout, fast_pass.stderr
    );
    assert!(fast_pass.stdout.contains("fast_path=empty-manifest"));
}

#[test]
fn chromium_perf_delta_fails_closed_on_disallowed_license_or_missing_paired_samples() {
    let workspace = workspace_with_allowlist();

    // Disallowed SPDX license (`GPL-3.0-only`) fails closed.
    write_perf_delta_fixture(
        &workspace,
        "target/bad-license.json",
        1.0,
        12,
        Some("GPL-3.0-only"),
    );
    let bad_license = workspace.xtask(&[
        "chromium",
        "gate",
        "perf-delta",
        "--input",
        "target/bad-license.json",
    ]);
    assert_eq!(
        bad_license.code, 2,
        "disallowed license must fail closed:\nstdout={}\nstderr={}",
        bad_license.stdout, bad_license.stderr
    );
    assert!(bad_license.stderr.contains("GPL-3.0-only"));

    // Fewer than 12 Crossbench pairs fails closed.
    write_perf_delta_fixture(&workspace, "target/too-few-pairs.json", 1.0, 11, None);
    let too_few = workspace.xtask(&[
        "chromium",
        "gate",
        "perf-delta",
        "--input",
        "target/too-few-pairs.json",
    ]);
    assert_eq!(
        too_few.code, 2,
        "< 12 Crossbench pairs must fail closed:\nstdout={}\nstderr={}",
        too_few.stdout, too_few.stderr
    );
    assert!(too_few.stderr.contains("12"));
}

#[test]
fn chromium_gate_check_prints_informational_perf_delta_regression_summary_and_exits_zero() {
    let (workspace, digest, build_hash, test_hash) = setup_attested_workspace();
    let good_attestations = json!({
        "builds": [{ "digest": digest, "build_inputs": build_hash }],
        "verdicts": [{ "digest": digest, "build_inputs": build_hash, "test_inputs": test_hash }]
    });
    workspace.write(
        "attestations.json",
        good_attestations.to_string().as_bytes(),
    );
    workspace.write(
        "license-allowlist.toml",
        include_bytes!("../../../license-allowlist.toml"),
    );
    write_perf_delta_fixture(&workspace, "target/perf-regressed.json", 0.97, 12, None);

    let outcome = workspace.xtask(&[
        "chromium",
        "gate",
        "check",
        "--event",
        "pull_request",
        "--attestations",
        "attestations.json",
        "--perf-delta",
        "target/perf-regressed.json",
        "--perf-delta-mode",
        "informational",
    ]);
    assert_eq!(
        outcome.code, 0,
        "informational perf-delta in gate check must still exit 0:\nstdout={}\nstderr={}",
        outcome.stdout, outcome.stderr
    );
    assert!(
        outcome
            .stdout
            .contains("perf_delta_mode=informational regressions=1"),
        "gate check must print perf-delta summary in informational mode; stdout:\n{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains(
            "informational_regression: chromium-perf-regression (crossbench/speedometer_3_1)"
        ),
        "gate check must print informational regression finding; stdout:\n{}",
        outcome.stdout
    );
}

#[cfg(target_os = "linux")]
fn seed_stub_perf_tools(workspace: &Workspace) {
    use std::os::unix::fs::PermissionsExt as _;

    let make_exec = |rel: &str, body: &str| {
        let path = workspace.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };

    make_exec("bins/goodfetch-chrome", "#!/usr/bin/env sh\nexit 0\n");
    make_exec("bins/control-chrome", "#!/usr/bin/env sh\nexit 0\n");

    make_exec(
        "tools/crossbench",
        r#"#!/usr/bin/env python3
import json, os, sys
suite = sys.argv[1]
browser = sys.argv[sys.argv.index("--browser") + 1]
out_dir = sys.argv[sys.argv.index("--out-dir") + 1]
is_gf = browser.endswith("goodfetch-chrome")
base = {"speedometer_3.1": 25.0, "jetstream_3.0": 320.0, "motionmark_1.3": 1800.0}[suite]
# Make speedometer regress by 4% on goodfetch-chrome while others stay equivalent
score = base * (0.96 if (suite == "speedometer_3.1" and is_gf) else 1.0)
with open(os.path.join(out_dir, "cb.results.json"), "w") as fh:
    json.dump({"score": score}, fh)
"#,
    );

    make_exec(
        "tools/browsertime",
        r#"#!/usr/bin/env python3
import json, os, sys
out_dir = sys.argv[sys.argv.index("--resultDir") + 1]
# Exercise valid 0.0 ms LoAF alongside positive LCP
with open(os.path.join(out_dir, "browsertime.json"), "w") as fh:
    json.dump({"lcp_ms": 410.0, "loaf_ge_50ms_ms": 0.0}, fh)
"#,
    );

    make_exec(
        "tools/playwright",
        r#"#!/usr/bin/env python3
import json, os, sys, time
assert sys.argv[1] == "open-pages"
assert "--browser" in sys.argv and "--pages" in sys.argv and "--hold-ready" in sys.argv
# Emit our own live PID so xtask reads real /proc/<pid>/smaps_rollup Pss: KiB
print(json.dumps({"pids": [os.getpid()]}), flush=True)
time.sleep(30)
"#,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn chromium_perf_delta_on_demand_runner_invokes_tools_and_collects_proc_sum_pss() {
    let workspace = workspace_with_allowlist();
    seed_stub_perf_tools(&workspace);

    let out = workspace.xtask(&[
        "chromium",
        "gate",
        "perf-delta",
        "--goodfetch-browser",
        "bins/goodfetch-chrome",
        "--control-browser",
        "bins/control-chrome",
        "--crossbench-bin",
        "tools/crossbench",
        "--browsertime-bin",
        "tools/browsertime",
        "--playwright-bin",
        "tools/playwright",
        "--pairs",
        "12",
        "--mode",
        "blocking",
        "--out",
        "target/live-perf-report.json",
        "--junit",
        "target/live-perf.xml",
    ]);
    assert_eq!(
        out.code, 1,
        "blocking on-demand runner must fail closed on 4% Speedometer regression:\nstdout={}\nstderr={}",
        out.stdout, out.stderr
    );
    assert_eq!(
        out.findings(),
        vec![finding(
            "chromium-perf-regression",
            "crossbench/speedometer_3_1"
        )]
    );
    let report: serde_json::Value =
        serde_json::from_str(&workspace.read_text("target/live-perf-report.json")).unwrap();
    assert_eq!(report["regressions_count"], 1);
    let suites = report["suites"].as_array().unwrap();
    assert_eq!(suites.len(), 8);
    let loaf = suites
        .iter()
        .find(|s| s["id"] == "page_loads/loaf_ge_50ms_ms")
        .unwrap();
    assert_eq!(loaf["standing"], "equivalent");
    for bucket in [
        "multi_page_pss_kib/pages_1",
        "multi_page_pss_kib/pages_8",
        "multi_page_pss_kib/pages_16",
    ] {
        let suite = suites.iter().find(|s| s["id"] == bucket).unwrap();
        assert_eq!(suite["pairs"], 12);
    }
    let junit = workspace.read_text("target/live-perf.xml");
    assert!(junit.contains("chromium-control-perf-delta"), "{junit}");
    assert!(junit.contains("<failure"), "{junit}");
}
