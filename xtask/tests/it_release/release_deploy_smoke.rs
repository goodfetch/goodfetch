//! Tests for the deployment-target smoke runs in the Release suite / merge
//! queue for both Products (ADRs 0049, 0061, 0069, 0076 and 0094; issue 206).

use std::path::Path;
#[cfg(unix)]
use std::process::Command;

#[cfg(unix)]
use rstest::rstest;

#[cfg(unix)]
use crate::common::workspace::{Workspace, write_executable};

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

#[cfg(unix)]
fn run_deploy_smoke(
    script: &Path,
    junit: &Path,
    runner: &Path,
    targets: Option<&str>,
) -> std::process::Output {
    let mut cmd = Command::new("bash");
    cmd.arg(script).args([
        "--junit",
        &junit.to_string_lossy(),
        "--runner",
        &runner.to_string_lossy(),
    ]);
    if let Some(csv) = targets {
        cmd.args(["--targets", csv]);
    }
    cmd.output().expect("run deploy-smoke")
}

/// Covers: story:1-15
/// The deployment-target smoke runner exercises all seven required targets
/// (`compose`, `kind`, `systemd`, `lambda`, `edge`, `cloud-run`,
/// `browser-host`) for both Products (`collie` and `foxhound`), emits JUnit
/// feeding the Release suite, and fails the job whenever ANY target is skipped
/// or fails.
#[cfg(unix)]
#[test]
fn deploy_smoke_covers_all_targets_for_both_products_and_fails_on_skip_or_failure() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/deploy-smoke/run.sh");

    // 1. Passing runner for all 14 (product, target) pairs succeeds and writes JUnit.
    let pass_runner = workspace.path().join("pass.sh");
    write_executable(&pass_runner, "#!/usr/bin/env bash\nexit 0\n");
    let pass_junit = workspace.path().join("pass.xml");
    let pass = run_deploy_smoke(&script, &pass_junit, &pass_runner, None);
    assert!(
        pass.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&pass.stdout),
        String::from_utf8_lossy(&pass.stderr)
    );
    let xml = std::fs::read_to_string(&pass_junit).expect("read JUnit XML");
    assert!(
        xml.contains(r#"tests="14" failures="0" skipped="0""#),
        "{xml}"
    );
    for product in ["collie", "foxhound"] {
        for target in [
            "compose",
            "kind",
            "systemd",
            "lambda",
            "edge",
            "cloud-run",
            "browser-host",
        ] {
            assert!(
                xml.contains(&format!(
                    r#"classname="deploy-smoke.{product}" name="{target}""#
                )),
                "JUnit missing {product}/{target}:\n{xml}"
            );
        }
    }

    // 2. A skipped target (exit 77) fails the job.
    let skip_runner = workspace.path().join("skip.sh");
    write_executable(
        &skip_runner,
        "#!/usr/bin/env bash\n[[ \"$2\" == \"kind\" ]] && exit 77\nexit 0\n",
    );
    let skip_junit = workspace.path().join("skip.xml");
    let skip = run_deploy_smoke(&script, &skip_junit, &skip_runner, None);
    assert!(!skip.status.success(), "a skipped target must fail the job");
    let skip_xml = std::fs::read_to_string(&skip_junit).expect("read skip JUnit");
    assert!(
        skip_xml.contains("a skipped target fails the job"),
        "{skip_xml}"
    );

    // 3. A failed target on Foxhound fails the job.
    let fail_runner = workspace.path().join("fail.sh");
    write_executable(
        &fail_runner,
        "#!/usr/bin/env bash\n[[ \"$1\" == \"foxhound\" && \"$2\" == \"lambda\" ]] && exit 1\nexit 0\n",
    );
    let fail_junit = workspace.path().join("fail.xml");
    let fail = run_deploy_smoke(&script, &fail_junit, &fail_runner, None);
    assert!(!fail.status.success(), "a red smoke run must fail the job");
}

#[cfg(unix)]
#[rstest]
#[case::omits_browser_host("compose,kind,systemd,lambda,edge,cloud-run")]
#[case::omits_cloud_run("compose,kind,systemd,lambda,edge,browser-host")]
fn deploy_smoke_refuses_omitting_required_target(#[case] omitted_csv: &str) {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/deploy-smoke/run.sh");
    let pass_runner = workspace.path().join("pass.sh");
    write_executable(&pass_runner, "#!/usr/bin/env bash\nexit 0\n");
    let omitted_junit = workspace.path().join("omitted.xml");

    let omitted = run_deploy_smoke(&script, &omitted_junit, &pass_runner, Some(omitted_csv));

    assert!(
        !omitted.status.success(),
        "omitting a required target ({omitted_csv}) must fail the job"
    );
}

#[cfg(unix)]
#[rstest]
#[case::clean_ready_and_sigterm_zero(
    "#!/usr/bin/env bash\ntrap 'exit 0' TERM\necho '{\"address\":\"127.0.0.1:4242\"}'\nwhile true; do sleep 0.1; done\n",
    true
)]
#[case::crashes_without_address("#!/usr/bin/env bash\nexit 1\n", false)]
#[case::unclean_shutdown_exit_code(
    "#!/usr/bin/env bash\ntrap 'exit 2' TERM\necho '{\"address\":\"127.0.0.1:4242\"}'\nwhile true; do sleep 0.1; done\n",
    false
)]
fn run_browser_host_checks_readiness_and_shutdown_exit_code(
    #[case] stub_body: &str,
    #[case] expect_testcase_pass: bool,
) {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/deploy-smoke/run.sh");
    let bin_dir = workspace.path().join("bins");
    std::fs::create_dir_all(&bin_dir).expect("create stub bin dir");
    write_executable(&bin_dir.join("goodfetch-collie"), stub_body);
    let junit = workspace.path().join("bh.xml");

    let _ = Command::new("bash")
        .arg(&script)
        .args([
            "--junit",
            &junit.to_string_lossy(),
            "--products",
            "collie",
            "--targets",
            "browser-host",
        ])
        .env("GOODFETCH_DEPLOY_SMOKE_BIN_DIR", &bin_dir)
        .output()
        .expect("run deploy-smoke browser-host");

    let xml = std::fs::read_to_string(&junit).expect("read browser-host JUnit XML");
    let passed_case = r#"<testcase classname="deploy-smoke.collie" name="browser-host"/>"#;
    assert_eq!(
        xml.contains(passed_case),
        expect_testcase_pass,
        "unexpected browser-host result in JUnit:\n{xml}"
    );
}

/// Covers: story:1-15
/// The Release suite runs `deploy-smoke` under ADR 0043's outbound deny with
/// its canary, named under `linux-x64-gnu ` so a red test step fails the
/// Release suite and blocks the merge, and covers `compose`, `kind` pod drain,
/// `systemd` `daemon run`, `lambda` RIE, and `edge` runtimes (plus opt-in
/// `cloud-run` and `browser-host`).
#[test]
fn release_suite_wires_deploy_smoke_under_deny_and_covers_cloud_run_and_browser_host() {
    let release_suite =
        std::fs::read_to_string(repo_root().join(".github/workflows/release-suite.yml"))
            .expect("read release-suite.yml");
    let job_start = release_suite
        .find("\n  deploy-smoke:")
        .expect("deploy-smoke job in release-suite.yml");
    let rest = &release_suite[job_start + 1..];
    let job_end = rest[1..]
        .find("\n  ")
        .and_then(|offset| {
            // Find the next top-level job declaration (2-space indent + identifier + ':').
            rest[1..]
                .match_indices("\n  ")
                .find(|&(idx, _)| {
                    let line = rest[1 + idx + 3..].lines().next().unwrap_or("");
                    !line.is_empty()
                        && !line.starts_with('#')
                        && !line.starts_with(' ')
                        && line.ends_with(':')
                })
                .map(|(idx, _)| 1 + idx)
                .or(Some(offset))
        })
        .unwrap_or(rest.len());
    let job_block = &rest[..job_end];
    assert!(
        job_block.contains("name: linux-x64-gnu deploy smoke"),
        "job name must belong to linux-x64-gnu cell for Release suite verdict"
    );
    assert!(
        job_block.contains("ci/egress/egress.sh deny")
            && job_block.contains("ci/egress/egress.sh canary")
            && job_block.contains("Test: deployment-target smoke runs for both Products")
            && job_block.contains("ci/egress/under-deny.sh ci/release/deploy-smoke/run.sh"),
        "deploy-smoke must run under deny with canary as a Test step"
    );

    let script = std::fs::read_to_string(repo_root().join("ci/release/deploy-smoke/run.sh"))
        .expect("read deploy-smoke/run.sh");
    for needle in [
        "docker compose",
        "kind create cluster",
        "kind load docker-image",
        "kubectl delete pod",
        "daemon run",
        "aws-lambda-rie",
        "edge-runtime.test.ts",
        "PORT=8080",
        "K_SERVICE=",
        "daemon.tls.upstream",
        "chmod 644 \"$policy\"",
        "--network host",
        "http://127.0.0.1:8080/",
        "${major_folder}/operator-policy.toml",
        "/livez",
        "SIGTERM",
        "--time 10",
        "browser-host --listen",
        "--token-file",
        "run_browser_host",
    ] {
        assert!(
            script.contains(needle),
            "deploy-smoke/run.sh missing target check: {needle}"
        );
    }
}

fn bash_function_body<'a>(script: &'a str, name: &str) -> &'a str {
    let header = format!("{name}() {{\n");
    let start = script
        .find(&header)
        .unwrap_or_else(|| panic!("missing function `{name}` in deploy-smoke/run.sh"));
    let rest = &script[start..];
    let end = rest
        .find("\n}\n")
        .map_or(rest.len(), |idx| idx + "\n}\n".len());
    &rest[..end]
}

/// Container invocations in `deploy-smoke/run.sh` (`run_compose`, `run_lambda`,
/// `run_cloud_run`) must never pass non-deployment `GOODFETCH_*` variables such
/// as `GOODFETCH_PROVING_GROUND_URL`, which ADR 0083 rejects with
/// `setting_unknown` on real subcommands. `run_edge` keeps it for Vitest.
#[test]
fn deploy_smoke_container_targets_only_pass_known_goodfetch_deployment_vars() {
    use goodfetch_protocol::settings::{DEPLOYMENT_PREFIX, DEPLOYMENT_VARIABLES};

    let script = std::fs::read_to_string(repo_root().join("ci/release/deploy-smoke/run.sh"))
        .expect("read deploy-smoke/run.sh");

    for func in ["run_compose", "run_lambda", "run_cloud_run"] {
        let body = bash_function_body(&script, func);
        assert!(
            !body.contains("GOODFETCH_PROVING_GROUND_URL"),
            "{func} must not pass GOODFETCH_PROVING_GROUND_URL to container:\n{body}"
        );
        for line in body.lines() {
            let trimmed = line.trim();
            if let Some(after_flag) = trimmed.strip_prefix("-e ") {
                let unquoted = after_flag.trim_matches(|c| c == '"' || c == '\'' || c == '\\');
                if let Some((key, _)) = unquoted.split_once('=')
                    && key.starts_with(DEPLOYMENT_PREFIX)
                {
                    assert!(
                        DEPLOYMENT_VARIABLES.contains(&key),
                        "{func} passes unknown GOODFETCH_* container env var `{key}`"
                    );
                }
            }
            if let Some((key, _)) = trimmed.split_once(':')
                && key.starts_with(DEPLOYMENT_PREFIX)
            {
                assert!(
                    DEPLOYMENT_VARIABLES.contains(&key),
                    "{func} passes unknown GOODFETCH_* compose env var `{key}`"
                );
            }
        }
    }

    let edge_body = bash_function_body(&script, "run_edge");
    assert!(
        edge_body.contains("GOODFETCH_PROVING_GROUND_URL="),
        "run_edge must keep GOODFETCH_PROVING_GROUND_URL for Vitest:\n{edge_body}"
    );
}

/// `run_browser_host` spawns the real Product executable in a workflow that
/// exports non-deployment `GOODFETCH_*` variables (such as
/// `GOODFETCH_FETCH_CLAUDE_CODE` and `GOODFETCH_TEST_DNS_NAMESPACE`); it must
/// strip non-deployment `GOODFETCH_*` vars before exec while preserving valid
/// deployment variables such as `GOODFETCH_HOME`.
#[cfg(unix)]
#[test]
fn run_browser_host_strips_non_deployment_goodfetch_env_vars() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/deploy-smoke/run.sh");
    let bin_dir = workspace.path().join("bins");
    std::fs::create_dir_all(&bin_dir).expect("create stub bin dir");
    let expected_home = workspace.path().join("goodfetch-home");
    std::fs::create_dir_all(&expected_home).expect("create home dir");

    let stub_body = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
trap 'exit 0' TERM
if [[ "${{GOODFETCH_HOME:-}}" != "{home}" ]]; then
  echo "expected GOODFETCH_HOME={home}, got '${{GOODFETCH_HOME:-}}'" >&2
  exit 1
fi
while IFS= read -r var; do
  case "$var" in
    GOODFETCH_BROWSERS_PATH|GOODFETCH_CHANNEL|GOODFETCH_COLLIE_ENGINE_PATH|GOODFETCH_DAEMON_ADDRESS|GOODFETCH_DAEMON_DRAIN_GRACE|GOODFETCH_EKS_FARGATE_PROFILE|GOODFETCH_FOXHOUND_ENGINE_PATH|GOODFETCH_HOME|GOODFETCH_OPS_ADDRESS|GOODFETCH_TEST_SEED|GOODFETCH_TOKEN|GOODFETCH_URL)
      ;;
    GOODFETCH_*)
      echo "setting_unknown: leaked non-deployment env var $var" >&2
      exit 1
      ;;
  esac
done < <(compgen -e)
echo '{{"address":"127.0.0.1:4242"}}'
while true; do sleep 0.1; done
"#,
        home = expected_home.display()
    );
    write_executable(&bin_dir.join("goodfetch-collie"), &stub_body);
    let junit = workspace.path().join("bh-env.xml");

    let output = Command::new("bash")
        .arg(&script)
        .args([
            "--junit",
            &junit.to_string_lossy(),
            "--products",
            "collie",
            "--targets",
            "browser-host",
        ])
        .env("GOODFETCH_DEPLOY_SMOKE_BIN_DIR", &bin_dir)
        .env("GOODFETCH_HOME", &expected_home)
        .env("GOODFETCH_FETCH_CLAUDE_CODE", "yes")
        .env("GOODFETCH_FETCH_LOCAL_MODELS", "yes")
        .env("GOODFETCH_TEST_DNS_NAMESPACE", "sudo")
        .output()
        .expect("run deploy-smoke browser-host with workflow env");

    let xml = std::fs::read_to_string(&junit).expect("read browser-host JUnit XML");
    assert!(
        xml.contains(r#"<testcase classname="deploy-smoke.collie" name="browser-host"/>"#),
        "browser-host failed with leaked GOODFETCH_* env vars:\nstdout:\n{}\nstderr:\n{}\nxml:\n{xml}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
