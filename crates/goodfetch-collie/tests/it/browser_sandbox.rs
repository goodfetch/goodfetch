//! Chromium's sandbox through Collie's executable (spec #564, ticket
//! #642): on by default, its renderers sandboxed; the startup probe's
//! refusal, naming the environment and its fix, on each host where a fix
//! exists, beside the same run on the host with the fix applied; the
//! sandbox switched off and reported on a platform that allows none; and
//! the Operator policy's switch, which a Client's own is refused.
//!
//! The hosts are made with `goodfetch-test-support`'s `under_default_seccomp`
//! (Docker's and containerd's default seccomp rules for namespaces, and a
//! Kubernetes pod's through its service variable) and
//! `under_apparmor_restriction` (Ubuntu's `unprivileged_userns` profile,
//! as a browser no AppArmor profile gives `userns` runs under), on Linux,
//! where the boundary table schedules them (TESTING.md, Confinement).
#![expect(
    clippy::disallowed_methods,
    reason = "the test reads `/proc`, lists processes and writes the policy on its own thread, never an async worker"
)]

use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader, Read as _};
use std::process::{Command, Stdio};
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::cli::BROWSER_HOST;
use goodfetch_protocol::page::browser_host::BrowserHostReady;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, ProvingGround, TestEnv, apparmor_restricts_user_namespaces,
    browser_cache, cli, record_command, under_apparmor_restriction, under_default_seccomp,
};
use rstest::rstest;
use serde_json::{Map, Value, json};

use crate::page::{browser_command_lines, opened, started_with};
use goodfetch_test_client::{Attached, hello};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Visibly fake non-secret token for `browser-host --token-file` tests.
const BROWSER_HOST_TEST_TOKEN: &str = "browser-host-sandbox-test-token-not-a-secret";

/// The Proving ground's own seed for these tests.
const SEED: u64 = 642;

/// What a Run that opened one page on a host saw: `run.new_page`'s answer,
/// its report, the command lines of its browsers and the engine's stderr.
struct Seen {
    opened: Value,
    report: Value,
    command_lines: Vec<String>,
    stderr: String,
}

/// Opens a page in the Run `run_id` of an engine whose command `change`
/// changed, then finishes the Run.
fn open_a_page(env: &TestEnv, run_id: &str, change: impl FnOnce(&mut Command)) -> Seen {
    let proving_ground = ProvingGround::start(env, SEED).unwrap();
    let cache = browser_cache(env).unwrap();
    // The page navigates nowhere, so the Run lists no private range, which
    // would join the report's `weakened`.
    let settings = json!({ "egress": { "private_ranges": [] } });
    let settings: Map<String, Value> = settings.as_object().cloned().unwrap_or_default();
    let mut engine = started_with(env, &cache, &proving_ground, run_id, &settings, change);
    let opened = engine.ask(2, "run.new_page", &json!({ "run_id": run_id }));
    let command_lines = browser_command_lines(env)
        .into_iter()
        .filter(|line| !line.contains("--type="))
        .collect();
    let report = engine.ask(3, "run.finish", &json!({ "run_id": run_id }));
    let (_, stderr) = engine.finish_with_stderr();
    Seen {
        opened,
        report: report["result"].clone(),
        command_lines,
        stderr,
    }
}

/// The host each environment case makes.
fn host(environment: &str) -> fn(&mut Command) {
    match environment {
        "docker_default_seccomp" => under_default_seccomp,
        "kubernetes_runtime_default" => |command| {
            under_default_seccomp(command);
            command.env("KUBERNETES_SERVICE_HOST", "10.96.0.1");
        },
        "apparmor_userns" => under_apparmor_restriction,
        _ => unreachable!("no such host"),
    }
}

/// The same host with its fix applied: a seccomp profile that allows the
/// namespace, which is the host's own rules, or Chrome for Testing's
/// AppArmor profile, which `ci/os-services.sh` loads; a pod keeps its
/// service variable.
fn fixed(environment: &str) -> fn(&mut Command) {
    match environment {
        "kubernetes_runtime_default" => |command| {
            command.env("KUBERNETES_SERVICE_HOST", "10.96.0.1");
        },
        _ => |_| {},
    }
}

/// On each host where a fix exists, the run's first page is refused with
/// `browser_sandbox_unavailable`, not retryable, naming the environment and
/// a fix for it, and no browser starts; the same run on the host with the
/// fix applied opens its page in a sandboxed browser (positive control).
/// Covers: `story:4-86`, `error:browser_sandbox_unavailable`, `operation:run.new_page`, `setting:security.browser_sandbox`
#[rstest]
#[case::dockers_default_seccomp("docker_default_seccomp", "--security-opt seccomp=")]
#[case::kubernetes_runtime_default("kubernetes_runtime_default", "seccompProfile")]
#[case::apparmors_restriction("apparmor_userns", "userns")]
fn a_host_that_refuses_the_sandbox_where_a_fix_exists_refuses_browser_runs_naming_it(
    #[case] environment: &str,
    #[case] fix_names: &str,
) {
    if environment == "apparmor_userns" {
        assert!(
            apparmor_restricts_user_namespaces(),
            "this Linux host does not restrict unprivileged user namespaces with AppArmor, which the case needs (Ubuntu 23.10 and later, with ci/os-services.sh setup)"
        );
    }
    let (refused_env, fixed_env) = (TestEnv::new(), TestEnv::new());

    let refused = open_a_page(&refused_env, "refused", host(environment));
    let passed = open_a_page(&fixed_env, "fixed", fixed(environment));

    let error = &refused.opened["error"]["data"];
    assert_eq!(
        (
            &error["code"],
            &error["retryable"],
            &error["environment"],
            error["fix"]
                .as_str()
                .unwrap_or_default()
                .contains(fix_names),
            error["fix"]
                .as_str()
                .unwrap_or_default()
                .contains("`security.browser_sandbox` off in Operator policy"),
            refused.command_lines.len(),
        ),
        (
            &json!("browser_sandbox_unavailable"),
            &json!(false),
            &json!(environment),
            true,
            true,
            0,
        ),
        "{}\n{}",
        refused.opened,
        refused.stderr
    );
    assert_eq!(
        (
            passed.opened.get("result").is_some(),
            passed.command_lines.len(),
            passed
                .command_lines
                .iter()
                .any(|line| line.contains("--no-sandbox")),
        ),
        (true, 1, false),
        "{}\n{}",
        passed.opened,
        passed.stderr
    );
}

/// The switches of `security.browser_sandbox` the Audit log holds, each as
/// its Run, value and layer.
fn sandbox_switches(env: &TestEnv) -> Vec<Value> {
    let exported = cli(env, COLLIE).args(["audit", "export"]).run().unwrap();
    exported
        .stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| {
            entry["kind"] == json!("security_switch_turned_off")
                && entry["details"]["setting"] == json!("security.browser_sandbox")
        })
        .map(|entry| json!([entry["run_id"], entry["details"]["value"], entry["layer"]]))
        .collect()
}

/// The engine's warnings that name the sandbox's switch.
fn sandbox_warnings(stderr: &str) -> usize {
    stderr
        .lines()
        .filter(|line| line.contains("WARN") && line.contains("security.browser_sandbox"))
        .count()
}

/// On a platform that allows no sandbox, which AWS Lambda names with its
/// variable, the run proceeds with the sandbox off: its browser starts with
/// `--no-sandbox`, and the switch is reported once, as one Audit log entry,
/// in `weakened` and as one warning.
/// Covers: `story:4-86`, `setting:security.browser_sandbox`, `operation:run.new_page`, `command:audit.export`
#[test]
fn on_a_platform_that_allows_no_sandbox_the_run_proceeds_with_it_off_and_reported() {
    let env = TestEnv::new();

    let seen = open_a_page(&env, "lambda", |command| {
        under_default_seccomp(command);
        command.env("AWS_LAMBDA_FUNCTION_NAME", "shop");
    });

    assert_eq!(
        (
            seen.opened.get("result").is_some(),
            seen.command_lines
                .iter()
                .map(|line| line.contains("--no-sandbox"))
                .collect::<Vec<_>>(),
            &seen.report["weakened"],
            sandbox_switches(&env),
            sandbox_warnings(&seen.stderr),
        ),
        (
            true,
            vec![true],
            &json!([{ "key": "security.browser_sandbox", "value": false, "layer": "default" }]),
            vec![json!(["lambda", false, "default"])],
            1,
        ),
        "{}\n{}",
        seen.opened,
        seen.stderr
    );
}

/// Writes an Operator policy that locks the sandbox on.
fn locking_the_sandbox_on(env: &TestEnv) {
    let layout = HomeLayout::of(env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    std::fs::write(
        layout.operator_policy(),
        "version = \"0.1\"\n\n[lock.security]\nbrowser_sandbox = true\n",
    )
    .unwrap();
}

/// On a platform that allows no sandbox, locking `security.browser_sandbox` on
/// in Operator policy overrides the host default and refuses browser launches
/// with `browser_sandbox_unavailable`, starting no browser; without that lock,
/// the same platform keeps its default-off behaviour (verified by
/// [`on_a_platform_that_allows_no_sandbox_the_run_proceeds_with_it_off_and_reported`]).
/// Covers: `story:4-86`, `error:browser_sandbox_unavailable`, `setting:security.browser_sandbox`, `operation:run.new_page`
#[rstest]
#[case::aws_lambda("AWS_LAMBDA_FUNCTION_NAME", "shop", "AWS Lambda")]
#[case::fargate("AWS_EXECUTION_ENV", "AWS_ECS_FARGATE", "AWS Fargate")]
#[case::eks_on_fargate("GOODFETCH_EKS_FARGATE_PROFILE", "shop-profile", "EKS on Fargate")]
#[case::azure_container_apps("CONTAINER_APP_NAME", "shop", "Azure Container Apps")]
fn a_browser_sandbox_locked_on_in_operator_policy_refuses_launches_on_a_no_sandbox_platform(
    #[case] env_var: &str,
    #[case] env_value: &str,
    #[case] platform_name: &str,
) {
    let env = TestEnv::new();
    locking_the_sandbox_on(&env);

    let seen = open_a_page(&env, "no-sandbox-locked", |command| {
        under_default_seccomp(command);
        command.env(env_var, env_value);
    });

    let error = &seen.opened["error"]["data"];
    assert_eq!(
        (
            &error["code"],
            &error["retryable"],
            &error["environment"],
            error["fix"]
                .as_str()
                .unwrap_or_default()
                .contains(platform_name),
            error["fix"]
                .as_str()
                .unwrap_or_default()
                .contains("`security.browser_sandbox`"),
            seen.command_lines.len(),
        ),
        (
            &json!("browser_sandbox_unavailable"),
            &json!(false),
            &json!("unknown"),
            true,
            true,
            0,
        ),
        "{}\n{}",
        seen.opened,
        seen.stderr
    );
}

/// Opens a page in `run_id` through a real `browser-host --listen` process
/// whose command `change` modifies, driven by a separate Attached engine
/// configured with `browser.host`.
fn open_a_page_through_browser_host(
    host_env: &TestEnv,
    run_id: &str,
    change: impl FnOnce(&mut Command),
) -> Seen {
    let client_env = TestEnv::new();
    let proving_ground = ProvingGround::start(&client_env, SEED).unwrap();
    let cache = browser_cache(host_env).unwrap();
    let token_path = host_env.folder().join("browser-host.token");
    std::fs::write(&token_path, BROWSER_HOST_TEST_TOKEN).unwrap();

    let mut host_cmd = Command::new(COLLIE);
    host_cmd
        .env_clear()
        .envs(host_env.env())
        .env(BROWSERS_PATH_VARIABLE, &cache)
        .args([BROWSER_HOST, "--listen", "127.0.0.1:0", "--token-file"])
        .arg(&token_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    change(&mut host_cmd);
    let mut host = host_cmd.spawn().unwrap();
    let stdout = host.stdout.take().unwrap();
    let mut stderr_pipe = host.stderr.take().unwrap();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr_pipe.read_to_string(&mut buf);
        buf
    });
    let mut reader = BufReader::new(stdout);
    let mut ready_line = String::new();
    let read = reader.read_line(&mut ready_line).unwrap();
    assert!(
        read > 0,
        "browser-host exited before printing BrowserHostReady; stderr: {}",
        {
            let _ = host.wait();
            stderr_thread.join().unwrap_or_default()
        }
    );
    let ready: BrowserHostReady = serde_json::from_str(ready_line.trim())
        .unwrap_or_else(|error| panic!("invalid BrowserHostReady `{ready_line}`: {error}"));
    std::thread::spawn(move || {
        let mut sink = String::new();
        let _ = reader.read_to_string(&mut sink);
    });

    client_env.user_configuration(&format!(
        "browser.host = {{ address = \"{}\", token_file = {} }}\n",
        ready.address,
        toml::Value::String(token_path.display().to_string())
    ));

    let settings = json!({ "egress": { "private_ranges": [] } });
    let settings: Map<String, Value> = settings.as_object().cloned().unwrap_or_default();
    let mut engine = started_with(
        &client_env,
        &cache,
        &proving_ground,
        run_id,
        &settings,
        |_| {},
    );
    let opened = engine.ask(2, "run.new_page", &json!({ "run_id": run_id }));
    let command_lines = browser_command_lines(host_env)
        .into_iter()
        .filter(|line| !line.contains("--type="))
        .collect();
    let report = engine.ask(3, "run.finish", &json!({ "run_id": run_id }));
    let (_, client_stderr) = engine.finish_with_stderr();
    let status = host.wait().unwrap();
    record_command(host_env, &[BROWSER_HOST], status.code()).unwrap();
    let host_stderr = stderr_thread.join().unwrap_or_default();
    assert!(
        status.success(),
        "browser-host exited with {status}\nhost stderr:\n{host_stderr}\nclient stderr:\n{client_stderr}"
    );
    Seen {
        opened,
        report: report["result"].clone(),
        command_lines,
        stderr: format!("{host_stderr}\n{client_stderr}"),
    }
}

/// On a platform that allows no sandbox, `browser-host --listen` honours an
/// Operator policy locking `security.browser_sandbox` on (copying
/// `operator-policy.toml` into its ephemeral home rather than dropping it) and
/// refuses Session browser launches with `browser_sandbox_unavailable`,
/// starting no browser.
/// Covers: `story:4-86`, `error:browser_sandbox_unavailable`, `setting:security.browser_sandbox`, `command:browser-host`, `operation:run.new_page`
#[rstest]
#[case::aws_lambda("AWS_LAMBDA_FUNCTION_NAME", "shop", "AWS Lambda")]
#[case::fargate("AWS_EXECUTION_ENV", "AWS_ECS_FARGATE", "AWS Fargate")]
#[case::eks_on_fargate("GOODFETCH_EKS_FARGATE_PROFILE", "shop-profile", "EKS on Fargate")]
#[case::azure_container_apps("CONTAINER_APP_NAME", "shop", "Azure Container Apps")]
fn browser_host_listen_refuses_launches_when_operator_policy_locks_sandbox_on_a_no_sandbox_platform(
    #[case] env_var: &str,
    #[case] env_value: &str,
    #[case] platform_name: &str,
) {
    let host_env = TestEnv::new();
    locking_the_sandbox_on(&host_env);

    let seen = open_a_page_through_browser_host(&host_env, "host-no-sandbox-locked", |command| {
        under_default_seccomp(command);
        command.env(env_var, env_value);
    });

    let error = &seen.opened["error"]["data"];
    assert_eq!(
        (
            &error["code"],
            &error["retryable"],
            &error["environment"],
            error["fix"]
                .as_str()
                .unwrap_or_default()
                .contains(platform_name),
            error["fix"]
                .as_str()
                .unwrap_or_default()
                .contains("`security.browser_sandbox`"),
            seen.command_lines.len(),
        ),
        (
            &json!("browser_sandbox_unavailable"),
            &json!(false),
            &json!("unknown"),
            true,
            true,
            0,
        ),
        "{}\n{}",
        seen.opened,
        seen.stderr
    );
}

/// Positive control for [`browser_host_listen_refuses_launches_when_operator_policy_locks_sandbox_on_a_no_sandbox_platform`]:
/// when Operator policy does not lock `security.browser_sandbox` on,
/// `browser-host --listen` on a `NoSandbox` platform keeps the default-off
/// auto-switch and launches Chromium with `--no-sandbox`.
/// Covers: `story:4-86`, `setting:security.browser_sandbox`, `command:browser-host`, `operation:run.new_page`
#[test]
fn browser_host_listen_on_a_no_sandbox_platform_without_lock_proceeds_unsandboxed() {
    let host_env = TestEnv::new();

    let seen = open_a_page_through_browser_host(&host_env, "host-lambda-unlocked", |command| {
        under_default_seccomp(command);
        command.env("AWS_LAMBDA_FUNCTION_NAME", "shop");
    });

    assert_eq!(
        (
            seen.opened.get("result").is_some(),
            seen.command_lines
                .iter()
                .map(|line| line.contains("--no-sandbox"))
                .collect::<Vec<_>>(),
        ),
        (true, vec![true]),
        "{}\n{}",
        seen.opened,
        seen.stderr
    );
}

/// Under `browser-host --listen`, a host where the sandbox is refused and a
/// fix exists refuses Session launches with `browser_sandbox_unavailable`,
/// naming the environment and its fix and starting no browser; on a fixed
/// host, the same Session opens its page in a sandboxed browser (positive
/// control).
/// Covers: `story:4-86`, `error:browser_sandbox_unavailable`, `setting:security.browser_sandbox`, `command:browser-host`, `operation:run.new_page`
#[test]
fn browser_host_listen_refuses_launches_where_a_fix_exists_and_starts_sandboxed_when_fixed() {
    let (refused_env, fixed_env) = (TestEnv::new(), TestEnv::new());

    let refused = open_a_page_through_browser_host(
        &refused_env,
        "host-seccomp-refused",
        under_default_seccomp,
    );
    let passed = open_a_page_through_browser_host(&fixed_env, "host-seccomp-fixed", |_| {});

    let error = &refused.opened["error"]["data"];
    assert_eq!(
        (
            &error["code"],
            &error["retryable"],
            &error["environment"],
            error["fix"]
                .as_str()
                .unwrap_or_default()
                .contains("--security-opt seccomp="),
            refused.command_lines.len(),
        ),
        (
            &json!("browser_sandbox_unavailable"),
            &json!(false),
            &json!("docker_default_seccomp"),
            true,
            0,
        ),
        "{}\n{}",
        refused.opened,
        refused.stderr
    );
    assert_eq!(
        (
            passed.opened.get("result").is_some(),
            passed.command_lines.len(),
            passed
                .command_lines
                .iter()
                .any(|line| line.contains("--no-sandbox")),
        ),
        (true, 1, false),
        "{}\n{}",
        passed.opened,
        passed.stderr
    );
}

/// If the host's `operator-policy.toml` is malformed, `browser-host --listen`
/// fails closed at startup without printing `BrowserHostReady` rather than
/// starting an ephemeral home without the policy.
/// Covers: `story:4-86`, `command:browser-host`
#[test]
fn browser_host_listen_refuses_to_start_when_operator_policy_is_invalid() {
    let host_env = TestEnv::new();
    let layout = HomeLayout::of(host_env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    std::fs::write(layout.operator_policy(), "version = [broken toml").unwrap();
    let token_path = host_env.folder().join("invalid-policy.token");
    std::fs::write(&token_path, BROWSER_HOST_TEST_TOKEN).unwrap();

    let output = Command::new(COLLIE)
        .env_clear()
        .envs(host_env.env())
        .args([BROWSER_HOST, "--listen", "127.0.0.1:0", "--token-file"])
        .arg(&token_path)
        .output()
        .unwrap();
    record_command(&host_env, &[BROWSER_HOST], output.status.code()).unwrap();

    assert!(
        !output.status.success(),
        "expected browser-host --listen to fail closed on invalid operator-policy.toml"
    );
    assert!(
        output.stdout.is_empty(),
        "expected no BrowserHostReady on stdout, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

/// Waits up to 10s for a TCP listener to accept connections on `listen_addr`,
/// failing the test explicitly if it never binds.
#[expect(
    clippy::disallowed_types,
    reason = "integration test checks loopback listener readiness for `browser-host --connect`"
)]
fn wait_for_listener(listen_addr: std::net::SocketAddr) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if std::net::TcpStream::connect(listen_addr).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "engine did not start listening for `browser-host --connect` at {listen_addr} within 10s"
    );
}

/// Under `browser-host --connect` (`mode = "personal"`), locking
/// `security.browser_sandbox` on in Operator policy overrides the `NoSandbox`
/// host default and refuses Session browser launches with
/// `browser_sandbox_unavailable`, starting no browser.
/// Covers: `story:4-86`, `error:browser_sandbox_unavailable`, `setting:security.browser_sandbox`, `command:browser-host`, `operation:run.new_session`
#[test]
#[expect(
    clippy::disallowed_types,
    reason = "integration test reserves a loopback port for `browser-host --connect`"
)]
fn browser_host_connect_refuses_launches_when_operator_policy_locks_sandbox_on_a_no_sandbox_platform()
 {
    let host_env = TestEnv::new();
    let client_env = TestEnv::new();
    locking_the_sandbox_on(&host_env);
    let proving_ground = ProvingGround::start(&client_env, SEED).unwrap();
    let cache = browser_cache(&host_env).unwrap();
    let token_path = host_env.folder().join("personal-sandbox.token");
    std::fs::write(&token_path, BROWSER_HOST_TEST_TOKEN).unwrap();

    let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen_addr = reserved.local_addr().unwrap();
    drop(reserved);

    client_env.user_configuration(&format!(
        "browser.host = {{ address = \"{listen_addr}\", token_file = {}, mode = \"personal\" }}\n",
        toml::Value::String(token_path.display().to_string())
    ));

    let settings = json!({ "egress": { "private_ranges": [] } });
    let settings: Map<String, Value> = settings.as_object().cloned().unwrap_or_default();
    let mut engine = started_with(
        &client_env,
        &cache,
        &proving_ground,
        "connect-no-sandbox-locked",
        &settings,
        |_| {},
    );
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "run.new_session",
        "params": { "run_id": "connect-no-sandbox-locked" },
    }));

    wait_for_listener(listen_addr);
    let mut host_cmd = Command::new(COLLIE);
    host_cmd
        .env_clear()
        .envs(host_env.env())
        .env(BROWSERS_PATH_VARIABLE, &cache)
        .args([
            BROWSER_HOST,
            "--connect",
            &format!("ws://{listen_addr}"),
            "--token-file",
        ])
        .arg(&token_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    under_default_seccomp(&mut host_cmd);
    host_cmd.env("AWS_LAMBDA_FUNCTION_NAME", "shop");
    let host = host_cmd.spawn().unwrap();

    let opened = loop {
        let message = engine.next().unwrap();
        if message.get("id") == Some(&json!(2)) {
            break message;
        }
    };
    let command_lines: Vec<String> = browser_command_lines(&host_env)
        .into_iter()
        .filter(|line| !line.contains("--type="))
        .collect();
    let _ = engine.ask(
        3,
        "run.finish",
        &json!({ "run_id": "connect-no-sandbox-locked" }),
    );
    let (_, client_stderr) = engine.finish_with_stderr();
    let host_output = host.wait_with_output().unwrap();
    record_command(&host_env, &[BROWSER_HOST], host_output.status.code()).unwrap();
    let host_stderr = String::from_utf8_lossy(&host_output.stderr);

    let error = &opened["error"]["data"];
    assert_eq!(
        (
            &error["code"],
            &error["retryable"],
            &error["environment"],
            error["fix"]
                .as_str()
                .unwrap_or_default()
                .contains("AWS Lambda"),
            error["fix"]
                .as_str()
                .unwrap_or_default()
                .contains("`security.browser_sandbox`"),
            command_lines.len(),
        ),
        (
            &json!("browser_sandbox_unavailable"),
            &json!(false),
            &json!("unknown"),
            true,
            true,
            0,
        ),
        "{opened}\nhost stderr:\n{host_stderr}\nclient stderr:\n{client_stderr}"
    );
}

/// Writes an Operator policy that switches the sandbox off.
fn switching_the_sandbox_off(env: &TestEnv) {
    let layout = HomeLayout::of(env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    std::fs::write(
        layout.operator_policy(),
        "version = \"0.1\"\n\n[settings.security]\nbrowser_sandbox = false\n",
    )
    .unwrap();
}

/// An Operator policy switches the sandbox off: the run's browser starts
/// with `--no-sandbox`, and the switch is audited and reported with the
/// policy's layer. A Client that switches it off itself, with no such
/// policy, is refused with `setting_locked` naming where it may be set;
/// the same run with every control on starts (positive control).
/// Covers: `story:4-87`, `setting:security.browser_sandbox`, `error:setting_locked`, `operation:run.start`, `operation:run.new_page`, `command:audit.export`
#[test]
fn an_operator_policy_switches_the_sandbox_off_audited_and_a_clients_own_switch_is_locked() {
    let (policy_env, client_env) = (TestEnv::new(), TestEnv::new());
    switching_the_sandbox_off(&policy_env);

    let seen = open_a_page(&policy_env, "policy", |_| {});
    let mut engine = Attached::start(&client_env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let switched = engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "client", "settings": { "security": { "browser_sandbox": false } } }),
    );
    let started = engine.ask(2, "run.start", &json!({ "run_id": "on" }));
    let _ = engine.finish();

    assert_eq!(
        (
            seen.command_lines
                .iter()
                .map(|line| line.contains("--no-sandbox"))
                .collect::<Vec<_>>(),
            &seen.report["weakened"],
            sandbox_switches(&policy_env),
            sandbox_warnings(&seen.stderr),
        ),
        (
            vec![true],
            &json!([{ "key": "security.browser_sandbox", "value": false, "layer": "operator_policy" }]),
            vec![json!(["policy", false, "operator_policy"])],
            1,
        ),
        "{}\n{}",
        seen.opened,
        seen.stderr
    );
    assert_eq!(
        (
            &switched["error"]["data"]["code"],
            &switched["error"]["data"]["key"],
            started.get("result").is_some(),
            sandbox_switches(&client_env),
        ),
        (
            &json!("setting_locked"),
            &json!("security.browser_sandbox"),
            true,
            vec![]
        ),
        "{switched}"
    );
}

/// The `/proc/<pid>/status` fields of the process `pid` named `names`.
pub(crate) fn status_of(pid: u32, names: &[&str]) -> Vec<String> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    names
        .iter()
        .map(|name| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(&format!("{name}:")))
                .map_or_else(String::new, |value| format!("{name}: {}", value.trim()))
        })
        .collect()
}

/// The process IDs of the test's browsers whose command line `matches`.
pub(crate) fn browser_processes(env: &TestEnv, matches: impl Fn(&str) -> bool) -> Vec<u32> {
    let name = env.folder().file_name().unwrap().to_string_lossy();
    let marker = name.rsplit(' ').next().unwrap().to_owned();
    let listed = Command::new("ps")
        .args(["-axww", "-o", "pid=,args="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| line.contains(&marker) && line.contains("--user-data-dir="))
        .filter(|line| matches(line))
        .filter_map(|line| line.split_whitespace().next()?.parse().ok())
        .collect()
}

fn user_namespace_of(pid: u32) -> String {
    std::fs::read_link(format!("/proc/{pid}/ns/user"))
        .map(|link| link.display().to_string())
        .unwrap_or_default()
}

/// Every renderer of a launched Chromium is sandboxed: on Linux, under a
/// seccomp filter with `no_new_privs` (TESTING.md, Confinement), in a user
/// namespace other than its browser's, and the browser was started without
/// `--no-sandbox`.
/// Covers: `story:4-85`, `setting:security.browser_sandbox`, `operation:run.new_page`, `operation:page.goto`
#[test]
fn every_renderer_of_a_launched_chromium_is_sandboxed() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "sandboxed",
        &Map::new(),
        |_| {},
    );
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "sandboxed" })));
    let went = engine.ask(
        3,
        "page.goto",
        &json!({
            "page_id": page.page_id,
            "url": proving_ground.url("catalog.test", "/catalog/1"),
        }),
    );

    let browsers = browser_processes(&env, |line| !line.contains("--type="));
    let renderers = browser_processes(&env, |line| line.contains("--type=renderer"));
    let command_lines = browser_command_lines(&env);
    let browser_namespace = browsers.first().map(|pid| user_namespace_of(*pid));
    // A renderer that exited since it was listed, as the blank page's does
    // once the navigation gives the site its own, has no status to read.
    let confinement: BTreeSet<Vec<String>> = renderers
        .iter()
        .map(|pid| (*pid, status_of(*pid, &["Seccomp", "NoNewPrivs"])))
        .filter(|(pid, status)| {
            std::path::Path::new(&format!("/proc/{pid}")).exists()
                || status.iter().any(|field| !field.is_empty())
        })
        .map(|(_, status)| status)
        .collect();
    let own_namespaces = renderers
        .iter()
        .all(|pid| Some(user_namespace_of(*pid)) != browser_namespace);
    engine.ask(4, "run.finish", &json!({ "run_id": "sandboxed" }));
    let _ = engine.finish();

    assert!(went.get("result").is_some(), "{went}");
    assert_eq!(
        (
            browsers.len(),
            !renderers.is_empty(),
            confinement,
            own_namespaces,
            command_lines
                .iter()
                .any(|line| line.contains("--no-sandbox")),
        ),
        (
            1,
            true,
            BTreeSet::from([vec!["Seccomp: 2".to_owned(), "NoNewPrivs: 1".to_owned()]]),
            true,
            false,
        ),
        "{command_lines:#?}"
    );
}
