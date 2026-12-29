//! Which engine a command runs on, through Collie's executable (ADRs 0024,
//! 0088, 0098 and 0099): a value-bound command or an opener needs a
//! long-lived engine, so it reaches the Daemon of the major, which it
//! starts when none runs, unless `--attached` is given; a command with no
//! value outliving it runs on an Attached engine unless a Daemon runs or
//! `--daemon` is given.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests read the Daemon's log files in their own Goodfetch home"
)]

use std::io::ErrorKind;
use std::process::Stdio;
use std::time::{Duration, Instant};

use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::{HelloParams, ProductVersion, Surface};
use goodfetch_test_support::{
    DISPATCH_TARGET, Process, RuntimeFile, SCRIPTED_DAEMON_TOKEN, SnapshotValues, TestEnv, Tool,
    cli, redact, reported_address, snapshot_settings, tools,
};
use serde_json::{Value, json};

use crate::daemon::{StopsTheDaemon, json_of, runtime_file, scripted_daemon, short_idle};
use crate::daemon_client;
#[cfg(unix)]
use crate::daemon_run::{ANY_PORT, Foreground, token};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Snapshots a command's `stderr` under `values`, this executable's path as
/// `[COLLIE]`.
fn stderr_snapshot(values: SnapshotValues, name: &str, stderr: &str) {
    let values = values.with_path(COLLIE, "[COLLIE]");
    snapshot_settings(&values).bind(|| insta::assert_snapshot!(name, stderr.trim()));
}

/// What the running Daemon answers `daemon.status`, `null` when none runs.
fn daemon(env: &TestEnv) -> Value {
    let status = json_of(COLLIE.as_ref(), env, &["daemon", "status", "--json"]);
    if status["pid"].is_null() {
        return Value::Null;
    }
    let found = RuntimeFile::read(&runtime_file(env)).unwrap();
    daemon_client(&found).call(1, "daemon.status", &json!({}))["result"].clone()
}

/// The engine a hand-written command's flag chooses, for its `attached` and
/// `daemon` cases against one expected answer (ticket #1183, ADR 0069).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum On {
    /// `--attached`: an Attached engine in the command's process.
    Attached,
    /// `--daemon`: the Daemon of the major, which the command starts.
    Daemon,
}

impl On {
    /// Its flag.
    pub(crate) fn flag(self) -> &'static str {
        match self {
            Self::Attached => "--attached",
            Self::Daemon => "--daemon",
        }
    }
}

/// Whether a Daemon's log file in the home records the engine dispatching
/// `method`: only a Daemon writes one named `daemon-<major>`.
///
/// The Daemon writes JSONL records asynchronously on its dedicated `"log-file"`
/// thread (`LogFile::write`), so a record written just before a CLI command
/// exits can still be in flight when the test checks immediately after the CLI
/// returns. When no `daemon-*` log file exists (every `--attached` case), this
/// returns `false` immediately; otherwise it polls up to a bounded deadline for
/// the entry to flush.
pub(crate) fn daemon_dispatched(env: &TestEnv, method: &str) -> bool {
    const POLL_TIMEOUT: Duration = Duration::from_secs(5);
    const POLL_INTERVAL: Duration = Duration::from_millis(20);

    let logs_dir = env.home().join("logs");
    let daemon_logs = || -> Option<Vec<std::path::PathBuf>> {
        let entries = std::fs::read_dir(&logs_dir).ok()?;
        let paths: Vec<_> = entries
            .flatten()
            .filter(|log| log.file_name().to_string_lossy().starts_with("daemon-"))
            .map(|log| log.path())
            .collect();
        (!paths.is_empty()).then_some(paths)
    };

    let Some(mut paths) = daemon_logs() else {
        return false;
    };

    let deadline = Instant::now() + POLL_TIMEOUT;
    loop {
        let found = paths.iter().any(|path| {
            let contents = match std::fs::read_to_string(path) {
                Ok(contents) => contents,
                Err(error) if error.kind() == ErrorKind::NotFound => return false,
                Err(error) => panic!("failed reading Daemon log {}: {error}", path.display()),
            };
            contents
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|line| line["target"] == DISPATCH_TARGET && line["fields"]["method"] == method)
        });
        if found {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
        paths = daemon_logs().unwrap_or_default();
    }
}

/// An opener with no Daemon running starts the Daemon, where its Run goes
/// on after the command ended; the same command under `--attached` runs in
/// the executable's own process and starts none.
///
/// Covers: `story:11-199`, `command:run.start`
#[test]
fn an_opener_starts_the_daemon_its_run_outlives_the_command_on_and_attached_starts_none() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);

    let attached = cli(&env, COLLIE)
        .args(["run", "start", "--run-id", "here", "--attached"])
        .run()
        .unwrap();
    let after_attached = daemon(&env);
    let lasting = cli(&env, COLLIE)
        .args(["run", "start", "--run-id", "there"])
        .run()
        .unwrap();
    let after_lasting = daemon(&env);

    assert_eq!(
        (
            attached.exit,
            after_attached,
            lasting.exit,
            lasting.stdout.as_str(),
            after_lasting["live_runs"].clone(),
        ),
        (Some(0), Value::Null, Some(0), "there\n", json!(1)),
        "{attached}\n{lasting}"
    );
}

/// A command with no value outliving it runs on an Attached engine when no
/// Daemon runs, and on the Daemon once one runs.
///
/// Covers: `story:11-199`, `command:engine.info`
#[test]
fn a_command_with_no_lasting_value_runs_attached_unless_a_daemon_runs() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);

    let alone = cli(&env, COLLIE).args(["engine", "info"]).run().unwrap();
    let started_none = daemon(&env).is_null();
    json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    let beside = cli(&env, COLLIE).args(["engine", "info"]).run().unwrap();

    assert_eq!(
        (
            alone.exit,
            started_none,
            beside.exit,
            beside.stdout == alone.stdout,
            daemon_dispatched(&env, "engine.info"),
        ),
        (Some(0), true, Some(0), true, true),
        "{alone}\n{beside}"
    );
}

/// With neither flag, a Daemon that refuses the protocol version of a
/// command with no value outliving it, and cannot hand over, leaves it to
/// an Attached engine, after a warning that names the refusal and its fix,
/// as `engine: "auto"` does (ADR 0098).
///
/// Covers: `story:11-199`, `command:engine.info`
#[test]
fn by_default_a_daemon_refusing_the_version_leaves_a_passing_command_to_an_attached_engine() {
    let env = TestEnv::new();
    let scripted = scripted_daemon(&env, "daemon/cli-hello-refused.json");

    let output = cli(&env, COLLIE).args(["engine", "info"]).run().unwrap();
    scripted.child().wait().unwrap();

    let warning = output
        .stderr
        .lines()
        .find(|line| line.starts_with("warning:"))
        .map(|line| {
            redact(
                line,
                &SnapshotValues::of(&env).with_path(COLLIE, "[COLLIE]"),
            )
        })
        .unwrap_or_default();
    assert_eq!(
        (output.exit, output.stdout.is_empty(), warning.as_str()),
        (
            Some(0),
            false,
            "warning: the Daemon refused this command, which runs on an Attached engine instead: This Client speaks protocol 0.1, and this engine speaks 1.0: it accepts 1.0 to 1.0. Upgrade the Client to one that speaks protocol 1.x. Run `[COLLIE] daemon restart` to restart the Daemon on its major's pick."
        ),
        "{output}"
    );
}

/// With neither flag, a Daemon that refuses the protocol version of a
/// command whose value outlives it ends the command with its refusal and
/// `fix`, exit `11`, as under `--daemon`: an Attached engine would stop its
/// Run with the command, after printing its Run ID (608-O6).
///
/// Covers: `story:11-199`, `command:run.start`, `error:protocol_version_unsupported`
#[test]
fn by_default_a_daemon_refusing_the_version_ends_a_lasting_command_with_exit_11() {
    let env = TestEnv::new();
    let scripted = scripted_daemon(&env, "daemon/cli-hello-refused.json");

    let output = cli(&env, COLLIE)
        .args(["run", "start", "--run-id", "first"])
        .run()
        .unwrap();
    scripted.child().wait().unwrap();

    assert_eq!(
        (
            output.exit,
            output.stdout.as_str(),
            output.stderr.contains("warning:"),
        ),
        (Some(11), "", false),
        "{output}"
    );
    stderr_snapshot(
        SnapshotValues::of(&env),
        "run_start_refused_version",
        &output.stderr,
    );
}

/// A runtime file whose Daemon died is replaced: a command whose value
/// outlives it starts a new Daemon, where its Run goes on.
///
/// Covers: `story:11-213`, `command:run.start`
#[test]
fn a_dead_pid_in_the_runtime_file_is_replaced_by_the_daemon_a_command_starts() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let scripted = scripted_daemon(&env, "daemon/dead-pid.json");
    scripted.child().wait().unwrap();
    let dead = RuntimeFile::read(&runtime_file(&env)).unwrap();

    let output = cli(&env, COLLIE)
        .args(["run", "start", "--run-id", "first"])
        .run()
        .unwrap();
    let running = daemon(&env);

    assert_eq!(
        (
            output.exit,
            output.stdout.as_str(),
            running["pid"] == json!(dead.pid),
            running["live_runs"].clone(),
        ),
        (Some(0), "first\n", false, json!(1)),
        "{output}"
    );
}

/// A Connection to the Daemon that drops before the call is answered fails
/// the command with `connection_lost`, an `UnavailableError`: exit `8`.
///
/// Covers: `story:11-213`, `command:run.start`, `error:connection_lost`
#[test]
fn a_connection_dropped_mid_command_is_reported_and_exits_8() {
    let env = TestEnv::new();
    let scripted = scripted_daemon(&env, "daemon/cli-run-start-dropped.json");
    // A Unix socket in the test's folder on Unix, loopback TCP on Windows
    // (ADR 0024): one snapshot names either as `[DAEMON]`.
    let endpoint = RuntimeFile::read(&runtime_file(&env)).unwrap().endpoint;

    let output = cli(&env, COLLIE)
        .args(["run", "start", "--run-id", "first", "--daemon"])
        .run()
        .unwrap();
    scripted.child().wait().unwrap();

    assert_eq!(
        (output.exit, output.stdout.as_str()),
        (Some(8), ""),
        "{output}"
    );
    stderr_snapshot(
        SnapshotValues::of(&env).with_path(&endpoint.to_string(), "[DAEMON]"),
        "run_start_connection_dropped",
        &output.stderr,
    );
}

/// No command takes the Daemon's token as a flag, so a token never sits in
/// a process list: `--token` is a usage error, before any engine call.
///
/// Covers: `story:11-199`, `command:run.start`
#[test]
fn a_token_flag_is_a_usage_error() {
    let env = TestEnv::new();

    let output = cli(&env, COLLIE)
        .args(["run", "start", "--run-id", "first", "--token", "a-token"])
        .run()
        .unwrap();

    assert_eq!(
        (
            output.exit,
            output.stderr.contains("unexpected argument '--token'")
        ),
        (Some(2), true),
        "{output}"
    );
}

/// `config explain --daemon` with `GOODFETCH_URL` set explains the remote
/// Daemon's settings, as every command under `--daemon` reaches it, and
/// starts no Daemon of the major (608-6).
///
/// Covers: `story:11-199`, `command:config.explain`
#[cfg(unix)]
#[test]
fn config_explain_under_daemon_reaches_the_remote_daemon_goodfetch_url_names() {
    let env = TestEnv::new();
    // A Daemon of the major started by mistake stops soon, and with the test.
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\ndaemon.idle_timeout = 60000\n"
    ));
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let mut remote = Foreground::start(&env, COLLIE, &[]);
    let address = remote.serving();

    let output = cli(&env, COLLIE)
        .args(["config", "explain", "daemon", "--daemon", "--json"])
        .env("GOODFETCH_URL", format!("ws://{address}"))
        .env("GOODFETCH_TOKEN", token(&env))
        .run()
        .unwrap();
    let started_one = runtime_file(&env).exists();
    let drained = remote.terminate();
    let printed: Value = serde_json::from_str(&output.stdout).unwrap_or(Value::Null);

    assert_eq!(
        (
            output.exit,
            printed["settings"].is_array(),
            started_one,
            drained
        ),
        (Some(0), true, false, true),
        "{output}"
    );
}

/// The Exposed Daemon `GOODFETCH_URL` names, with `GOODFETCH_TOKEN`'s token:
/// a command whose value outlives it runs there, and starts no Daemon of
/// the major.
///
/// Covers: `story:11-199`, `command:run.start`
#[cfg(unix)]
#[test]
fn goodfetch_url_and_goodfetch_token_reach_a_remote_daemon() {
    let env = TestEnv::new();
    // A Daemon of the major started by mistake stops soon, and with the test.
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\ndaemon.idle_timeout = 60000\n"
    ));
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let mut remote = Foreground::start(&env, COLLIE, &[]);
    let address = remote.serving();

    let output = cli(&env, COLLIE)
        .args(["run", "start", "--run-id", "first"])
        .env("GOODFETCH_URL", format!("ws://{address}"))
        .env("GOODFETCH_TOKEN", token(&env))
        .run()
        .unwrap();
    let started_one = runtime_file(&env).exists();
    let drained = remote.terminate();

    assert_eq!(
        (output.exit, output.stdout.as_str(), started_one, drained),
        (Some(0), "first\n", false, true),
        "{output}"
    );
}

/// A token the remote Daemon refuses fails the command with
/// `daemon_unreachable`, exit `8`, its `fix` naming `GOODFETCH_TOKEN`, and
/// the token's value is in no output, log or error (ADR 0083).
///
/// Covers: `story:11-199`, `command:engine.info`, `error:daemon_unreachable`
#[cfg(unix)]
#[test]
fn goodfetch_tokens_value_appears_in_no_output_log_or_error() {
    const WRONG: &str = "c0ffee-a-token-the-daemon-never-issued";
    let env = TestEnv::new();
    // A Daemon of the major started by mistake stops soon, and with the test.
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\ndaemon.idle_timeout = 60000\n"
    ));
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let mut remote = Foreground::start(&env, COLLIE, &[]);
    let address = remote.serving();

    let output = cli(&env, COLLIE)
        .args(["engine", "info"])
        .env("GOODFETCH_URL", format!("ws://{address}"))
        .env("GOODFETCH_TOKEN", WRONG)
        .run()
        .unwrap();
    let drained = remote.terminate();
    let logs: Vec<String> = std::fs::read_dir(env.home().join("logs"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|log| std::fs::read_to_string(log.path()).unwrap())
        .chain(remote.logged.iter().cloned())
        .collect();

    assert_eq!(
        (
            output.exit,
            output.stdout.contains(WRONG),
            output.stderr.contains(WRONG),
            logs.iter().any(|log| log.contains(WRONG)),
            output.stderr.contains("GOODFETCH_TOKEN"),
            drained,
        ),
        (Some(8), false, false, false, true, true),
        "{output}"
    );
}

fn cli_socket_scripted_daemon(env: &TestEnv, name: &str, script: &Value) -> Process {
    let path = env.folder().join(name);
    std::fs::write(&path, serde_json::to_vec(script).unwrap()).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedEngine)
        .unwrap()
        .to_owned();
    let mut command = env.process_command(scripted);
    command
        .arg("--script")
        .arg(&path)
        .args(["--mode", "socket"])
        .stderr(Stdio::piped());
    let process = env.spawn(&mut command).unwrap();
    reported_address(&mut process.child()).unwrap();
    process
}

fn cli_ws_scripted_daemon(env: &TestEnv, name: &str, script: &Value) -> (Process, String) {
    let path = env.folder().join(name);
    std::fs::write(&path, serde_json::to_vec(script).unwrap()).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedEngine)
        .unwrap()
        .to_owned();
    let mut command = env.process_command(scripted);
    command
        .arg("--script")
        .arg(&path)
        .args(["--mode", "websocket", "--subprotocol"])
        .arg(PROTOCOL_VERSION.websocket_subprotocol())
        .stderr(Stdio::piped());
    let process = env.spawn(&mut command).unwrap();
    let reported = reported_address(&mut process.child()).unwrap();
    (process, format!("ws://{}", reported.address))
}

fn cli_hello_params() -> Value {
    let params = HelloParams {
        token: Some(SCRIPTED_DAEMON_TOKEN.to_owned()),
        needs: Some(Product::Collie),
        ..HelloParams::new(
            Surface::Cli,
            ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
        )
    };
    serde_json::to_value(params).unwrap()
}

/// `events subscribe --run-id --follow` follows a single-hop `StreamRedirect`
/// carrying `after`, prints events from both primary and target Daemons, and
/// fails closed on a second consecutive `StreamRedirect` (ADR 0055).
#[test]
fn cli_events_subscribe_follow_follows_stream_redirect_with_after_and_fails_on_second() {
    const RUN_ID: &str = "01ke6p4ym0j8x3v5wq2rtbn7hc";
    let hello = cli_hello_params();

    // Case 1: single-hop StreamRedirect carrying `after`, then target delivers events.resync + event.
    {
        let env = TestEnv::new();
        let target_script = json!({
            "description": "CLI StreamRedirect target receiving after and delivering resync + event",
            "steps": [
                { "expect": { "method": "hello", "params": hello } },
                { "reply": { "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "engine_instance": "cli-target-1"
                } } },
                { "expect": { "method": "events.subscribe", "params": {
                    "run_id": RUN_ID,
                    "after": { "engine_instance": "cli-primary-1", "position": 4 }
                } } },
                { "expect": { "method": "$/credit", "params": { "id": 2, "credits": 64 } } },
                { "send": { "notification": { "method": "$/events", "params": {
                    "id": 2,
                    "events": [
                        { "position": 8, "event": "events.resync", "data": { "runs": [], "needs_you": [] } },
                        { "position": 9, "event": "run.axes_changed", "data": { "run_id": RUN_ID, "lifecycle": "finished" } }
                    ]
                } } } },
                { "expect": { "method": "$/credit", "params": { "id": 2, "credits": 2 } } },
                { "reply": { "result": {} } }
            ]
        });
        let (target_proc, target_url) = cli_ws_scripted_daemon(&env, "target.json", &target_script);

        let primary_script = json!({
            "description": "CLI StreamRedirect primary emitting position 4 then redirecting",
            "steps": [
                { "expect": { "method": "hello", "params": hello } },
                { "reply": { "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "engine_instance": "cli-primary-1"
                } } },
                { "expect": { "method": "events.subscribe", "params": { "run_id": RUN_ID } } },
                { "expect": { "method": "$/credit", "params": { "id": 1, "credits": 64 } } },
                { "send": { "notification": { "method": "$/events", "params": {
                    "id": 1,
                    "events": [
                        { "position": 4, "event": "run.axes_changed", "data": { "run_id": RUN_ID, "lifecycle": "running" } }
                    ]
                } } } },
                { "expect": { "method": "$/credit", "params": { "id": 1, "credits": 1 } } },
                { "reply": { "result": {
                    "redirect": { "url": target_url, "owner": "member-b" }
                } } }
            ]
        });
        let primary_proc = cli_socket_scripted_daemon(&env, "primary.json", &primary_script);

        let output = cli(&env, COLLIE)
            .args([
                "events",
                "subscribe",
                "--run-id",
                RUN_ID,
                "--follow",
                "--daemon",
                "--json",
            ])
            .run()
            .unwrap();

        assert!(target_proc.child().wait().unwrap().success());
        assert!(primary_proc.child().wait().unwrap().success());
        assert_eq!(output.exit, Some(0), "{output}");
        assert!(output.stdout.contains("\"position\":4"), "{output}");
        assert!(output.stdout.contains("\"events.resync\""), "{output}");
        assert!(output.stdout.contains("\"position\":9"), "{output}");
    }

    // Case 2: second consecutive StreamRedirect fails closed with exit 8 and run_moved.
    {
        let env = TestEnv::new();
        let target_script = json!({
            "description": "CLI StreamRedirect target returning a second consecutive redirect",
            "steps": [
                { "expect": { "method": "hello", "params": hello } },
                { "reply": { "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "engine_instance": "cli-target-2"
                } } },
                { "expect": { "method": "events.subscribe", "params": { "run_id": RUN_ID } } },
                { "expect": { "method": "$/credit", "params": { "id": 2, "credits": 64 } } },
                { "reply": { "result": {
                    "redirect": { "url": "ws://127.0.0.1:19999", "owner": "member-c" }
                } } }
            ]
        });
        let (target_proc, target_url) =
            cli_ws_scripted_daemon(&env, "target-2.json", &target_script);

        let primary_script = json!({
            "description": "CLI StreamRedirect primary redirecting to target-2",
            "steps": [
                { "expect": { "method": "hello", "params": hello } },
                { "reply": { "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "engine_instance": "cli-primary-2"
                } } },
                { "expect": { "method": "events.subscribe", "params": { "run_id": RUN_ID } } },
                { "expect": { "method": "$/credit", "params": { "id": 1, "credits": 64 } } },
                { "reply": { "result": {
                    "redirect": { "url": target_url, "owner": "member-b" }
                } } }
            ]
        });
        let primary_proc = cli_socket_scripted_daemon(&env, "primary-2.json", &primary_script);

        let output = cli(&env, COLLIE)
            .args([
                "events",
                "subscribe",
                "--run-id",
                RUN_ID,
                "--follow",
                "--daemon",
                "--json",
            ])
            .run()
            .unwrap();

        assert!(target_proc.child().wait().unwrap().success());
        assert!(primary_proc.child().wait().unwrap().success());
        assert_eq!(output.exit, Some(8), "{output}");
        let parsed: Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(parsed["error"]["code"], "run_moved");
    }
}

/// CLI unary calls and pre-first-item streaming calls follow a single-hop
/// `run_moved` redirect on Daemon Connections, refuse to redirect after the
/// first streamed item or on a second `run_moved`, and keep `--attached`
/// local without Daemon redirection (ADR 0055).
#[test]
fn cli_unary_and_pre_first_item_streaming_follow_run_moved_and_attached_stays_local() {
    const RUN_ID: &str = "01ke6p4ym0j8x3v5wq2rtbn7hc";
    let hello = cli_hello_params();
    let report = json!({
        "run_id": RUN_ID,
        "lifecycle": "finished",
        "verdict": "verified",
        "completeness": "complete",
        "started_at": "2026-01-01T00:00:00Z",
        "ended_at": "2026-01-01T00:00:01Z",
        "usage": {
            "model": {
                "calls": 0, "tokens": 0, "input_tokens": 0,
                "cache_read_tokens": 0, "cache_write_tokens": 0,
                "output_tokens": 0, "reasoning_tokens": 0, "price": null
            },
            "browser_time": 0,
            "proxy_bytes": 0,
            "requests": 0
        }
    });

    // Case 1: unary `run finish` follows single-hop `run_moved`.
    {
        let env = TestEnv::new();
        let target_script = json!({
            "description": "CLI unary run_moved target answering run.finish",
            "steps": [
                { "expect": { "method": "hello", "params": hello } },
                { "reply": { "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "engine_instance": "cli-unary-target"
                } } },
                { "expect": { "method": "run.finish", "params": { "run_id": RUN_ID } } },
                { "reply": { "result": report } }
            ]
        });
        let (target_proc, target_url) =
            cli_ws_scripted_daemon(&env, "unary-target.json", &target_script);

        let primary_script = json!({
            "description": "CLI unary run_moved primary returning run_moved with advertise_url",
            "steps": [
                { "expect": { "method": "hello", "params": hello } },
                { "reply": { "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "engine_instance": "cli-unary-primary"
                } } },
                { "expect": { "method": "run.finish", "params": { "run_id": RUN_ID } } },
                { "reply": { "error": {
                    "code": -32006,
                    "message": "Run moved to Group member `member-b`.",
                    "data": {
                        "code": "run_moved",
                        "group": "unavailable",
                        "retryable": true,
                        "run_id": RUN_ID,
                        "owner": "member-b",
                        "advertise_url": target_url
                    }
                } } }
            ]
        });
        let primary_proc = cli_socket_scripted_daemon(&env, "unary-primary.json", &primary_script);

        let output = cli(&env, COLLIE)
            .args(["run", "finish", RUN_ID, "--daemon", "--json"])
            .run()
            .unwrap();

        assert!(target_proc.child().wait().unwrap().success());
        assert!(primary_proc.child().wait().unwrap().success());
        assert_eq!(output.exit, Some(0), "{output}");
        let parsed: Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(parsed["run_id"], RUN_ID);
        assert_eq!(parsed["lifecycle"], "finished");
    }

    // Case 2: pre-first-item streaming (`events subscribe --run-id --follow`) follows `run_moved`.
    {
        let env = TestEnv::new();
        let target_script = json!({
            "description": "CLI streaming run_moved target delivering event batch",
            "steps": [
                { "expect": { "method": "hello", "params": hello } },
                { "reply": { "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "engine_instance": "cli-stream-target"
                } } },
                { "expect": { "method": "events.subscribe", "params": { "run_id": RUN_ID } } },
                { "expect": { "method": "$/credit", "params": { "id": 2, "credits": 64 } } },
                { "send": { "notification": { "method": "$/events", "params": {
                    "id": 2,
                    "events": [
                        { "position": 1, "event": "run.axes_changed", "data": { "run_id": RUN_ID, "lifecycle": "finished" } }
                    ]
                } } } },
                { "expect": { "method": "$/credit", "params": { "id": 2, "credits": 1 } } },
                { "reply": { "result": {} } }
            ]
        });
        let (target_proc, target_url) =
            cli_ws_scripted_daemon(&env, "stream-target.json", &target_script);

        let primary_script = json!({
            "description": "CLI streaming run_moved primary returning run_moved before first item",
            "steps": [
                { "expect": { "method": "hello", "params": hello } },
                { "reply": { "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "engine_instance": "cli-stream-primary"
                } } },
                { "expect": { "method": "events.subscribe", "params": { "run_id": RUN_ID } } },
                { "expect": { "method": "$/credit", "params": { "id": 1, "credits": 64 } } },
                { "reply": { "error": {
                    "code": -32006,
                    "message": "Run moved to Group member `member-b`.",
                    "data": {
                        "code": "run_moved",
                        "group": "unavailable",
                        "retryable": true,
                        "run_id": RUN_ID,
                        "owner": "member-b",
                        "advertise_url": target_url
                    }
                } } }
            ]
        });
        let primary_proc = cli_socket_scripted_daemon(&env, "stream-primary.json", &primary_script);

        let output = cli(&env, COLLIE)
            .args([
                "events",
                "subscribe",
                "--run-id",
                RUN_ID,
                "--follow",
                "--daemon",
                "--json",
            ])
            .run()
            .unwrap();

        assert!(target_proc.child().wait().unwrap().success());
        assert!(primary_proc.child().wait().unwrap().success());
        assert_eq!(output.exit, Some(0), "{output}");
        assert!(
            output.stdout.contains("\"lifecycle\":\"finished\""),
            "{output}"
        );
    }

    // Case 3: `--attached` ignores GOODFETCH_URL and stays local with redirect disabled.
    {
        let env = TestEnv::new();
        let output = cli(&env, COLLIE)
            .args(["run", "finish", RUN_ID, "--attached", "--json"])
            .env("GOODFETCH_URL", "ws://127.0.0.1:1")
            .env("GOODFETCH_TOKEN", SCRIPTED_DAEMON_TOKEN)
            .run()
            .unwrap();
        let parsed: Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(parsed["error"]["code"], "run_not_found");
        assert!(!runtime_file(&env).exists());
    }

    // Case 4: streaming call that already received an item refuses a subsequent `run_moved`.
    {
        let env = TestEnv::new();
        let primary_script = json!({
            "description": "CLI streaming primary sends one event batch then run_moved",
            "steps": [
                { "expect": { "method": "hello", "params": hello } },
                { "reply": { "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "engine_instance": "cli-post-item-primary"
                } } },
                { "expect": { "method": "events.subscribe", "params": { "run_id": RUN_ID } } },
                { "expect": { "method": "$/credit", "params": { "id": 1, "credits": 64 } } },
                { "send": { "notification": { "method": "$/events", "params": {
                    "id": 1,
                    "events": [
                        { "position": 1, "event": "run.axes_changed", "data": { "run_id": RUN_ID, "lifecycle": "running" } }
                    ]
                } } } },
                { "expect": { "method": "$/credit", "params": { "id": 1, "credits": 1 } } },
                { "reply": { "error": {
                    "code": -32006,
                    "message": "Run moved mid-stream to `member-b`.",
                    "data": {
                        "code": "run_moved",
                        "group": "unavailable",
                        "retryable": true,
                        "run_id": RUN_ID,
                        "owner": "member-b",
                        "advertise_url": "ws://127.0.0.1:1"
                    }
                } } }
            ]
        });
        let primary_proc =
            cli_socket_scripted_daemon(&env, "post-item-primary.json", &primary_script);

        let output = cli(&env, COLLIE)
            .args([
                "events",
                "subscribe",
                "--run-id",
                RUN_ID,
                "--follow",
                "--daemon",
                "--json",
            ])
            .run()
            .unwrap();

        assert!(primary_proc.child().wait().unwrap().success());
        assert_ne!(output.exit, Some(0), "{output}");
        assert!(
            output.stdout.contains("\"lifecycle\":\"running\""),
            "{output}"
        );
        assert!(output.stdout.contains("\"code\":\"run_moved\""), "{output}");
    }

    // Case 5: single-hop guardrail refuses a second consecutive `run_moved` without dialing again.
    {
        let env = TestEnv::new();
        let target_script = json!({
            "description": "CLI redirected target returning a second run_moved",
            "steps": [
                { "expect": { "method": "hello", "params": hello } },
                { "reply": { "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "engine_instance": "cli-second-hop-target"
                } } },
                { "expect": { "method": "run.finish", "params": { "run_id": RUN_ID } } },
                { "reply": { "error": {
                    "code": -32006,
                    "message": "Run moved again to `member-c`.",
                    "data": {
                        "code": "run_moved",
                        "group": "unavailable",
                        "retryable": true,
                        "run_id": RUN_ID,
                        "owner": "member-c",
                        "advertise_url": "ws://127.0.0.1:1"
                    }
                } } }
            ]
        });
        let (target_proc, target_url) =
            cli_ws_scripted_daemon(&env, "second-hop-target.json", &target_script);

        let primary_script = json!({
            "description": "CLI primary returning first run_moved",
            "steps": [
                { "expect": { "method": "hello", "params": hello } },
                { "reply": { "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "engine_instance": "cli-second-hop-primary"
                } } },
                { "expect": { "method": "run.finish", "params": { "run_id": RUN_ID } } },
                { "reply": { "error": {
                    "code": -32006,
                    "message": "Run moved to `member-b`.",
                    "data": {
                        "code": "run_moved",
                        "group": "unavailable",
                        "retryable": true,
                        "run_id": RUN_ID,
                        "owner": "member-b",
                        "advertise_url": target_url
                    }
                } } }
            ]
        });
        let primary_proc =
            cli_socket_scripted_daemon(&env, "second-hop-primary.json", &primary_script);

        let output = cli(&env, COLLIE)
            .args(["run", "finish", RUN_ID, "--daemon", "--json"])
            .run()
            .unwrap();

        assert!(target_proc.child().wait().unwrap().success());
        assert!(primary_proc.child().wait().unwrap().success());
        assert_ne!(output.exit, Some(0), "{output}");
        let parsed: Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(parsed["error"]["code"], "run_moved");
        assert!(
            parsed["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("member-c")),
            "{parsed}"
        );
    }
}
