//! The Daemon through Collie's executable (spec #213's Seam 1): `daemon
//! start|stop|restart|status`, the runtime file and socket of the major
//! under the test's Goodfetch home, whose path holds a space and a
//! non-ASCII letter, two starts at once, the idle stop under a short
//! `daemon.idle_timeout`, the endpoint table's Daemon socket column, and
//! the CLI against the Scripted engine run as a Daemon: a refused version,
//! a dead PID and a Connection dropped mid-command (ADRs 0024, 0067, 0069,
//! 0073 and 0098). A killed Daemon's Runs are `daemon_kills`'.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests start processes, read the Daemon's files and logs and write its configuration themselves; its SQL statements are its own, on no Shared path (ADR 0140)"
)]

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::DaemonFile;
use goodfetch_test_client::DaemonClient;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    Canaries, DaemonEndpoint, Endpoint, EndpointRunner, Hello, Listener, ListenerAddress,
    ListenerKind, Process, RuntimeFile, SnapshotValues, TestEnv, cli, engine_script,
    record_command, reported_address, snapshot_settings, tools,
};
use serde_json::{Value, json};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// The committed JSON Schema bundle, which holds the `--json` outputs.
const BUNDLE: &str = include_str!("../../../goodfetch-protocol/generated/bundle.json");

/// This commit's Product version, whose major folder is `0.0`.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Lays out a user configuration with a short `daemon.idle_timeout`, so a
/// Daemon a test forgets never outlives it for long.
pub(crate) fn short_idle(env: &TestEnv, milliseconds: u64) {
    env.user_configuration(&format!("daemon.idle_timeout = {milliseconds}\n"));
}

/// Stops the test home's Daemon when the test ends, passing or failing.
pub(crate) struct StopsTheDaemon<'env> {
    env: &'env TestEnv,
    executable: PathBuf,
}

impl<'env> StopsTheDaemon<'env> {
    pub(crate) fn of(env: &'env TestEnv, executable: impl Into<PathBuf>) -> Self {
        let executable = executable.into();
        if executable == Path::new(COLLIE) {
            goodfetch_test_support::stage_executable_copy_in_home(
                env,
                &executable,
                Product::Collie.executable_name(),
                VERSION,
            )
            .unwrap();
        }
        Self { env, executable }
    }

    /// Stops the test home's Daemon without pre-staging its `executable_copy`,
    /// so the test exercises fresh copy placement end-to-end.
    pub(crate) fn unstaged(env: &'env TestEnv, executable: impl Into<PathBuf>) -> Self {
        Self {
            env,
            executable: executable.into(),
        }
    }
}

impl Drop for StopsTheDaemon<'_> {
    fn drop(&mut self) {
        let _ = cli(self.env, &self.executable)
            .args(["daemon", "stop"])
            .run();
    }
}

pub(crate) fn json_of(executable: &Path, env: &TestEnv, arguments: &[&str]) -> Value {
    let output = cli(env, executable).args(arguments).run().unwrap();
    assert_eq!(output.exit, Some(0), "{}", output.stderr);
    serde_json::from_str(&output.stdout).unwrap()
}

pub(crate) fn validate(output: &Value, definition: &str) {
    let bundle: Value = serde_json::from_str(BUNDLE).unwrap();
    let schema = json!({ "$ref": format!("#/$defs/{definition}"), "$defs": bundle["$defs"] });
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(output)
        .map(|error| error.to_string())
        .collect();
    assert_eq!(errors, Vec::<String>::new());
}

/// The versioned copy of Collie's executable the Daemon runs from, in the
/// Browser cache of the test's home (ADR 0098).
fn installed_copy(env: &TestEnv) -> PathBuf {
    let list: Value = serde_json::from_slice(
        &std::fs::read(env.home().join("installed-executables.json")).unwrap(),
    )
    .unwrap();
    let copy = &list["executables"][0]["copy"];
    env.home()
        .join("browsers")
        .join("executable_copy")
        .join(copy["name"].as_str().unwrap())
        .join(copy["build"].as_str().unwrap())
        .join("files")
        .join(Path::new(COLLIE).file_name().unwrap())
}

pub(crate) fn runtime_file(env: &TestEnv) -> PathBuf {
    RuntimeFile::path(env.home(), VERSION)
}

/// Waits, without polling, until the Daemon of the test's home has
/// stopped: it holds its serving lock until then.
pub(crate) fn wait_until_stopped(env: &TestEnv) {
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(HomeLayout::of(env.home()).daemon_file(DaemonFile::ServingLock))
        .unwrap();
    lock.lock().unwrap();
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// A runtime file that cannot be read prevents the Client from calling
/// the Daemon, so the failure carries no operation.
///
/// Covers: `command:daemon.stop`, `error:daemon_unreachable`
#[test]
fn a_stop_blocked_by_an_unreadable_runtime_file_names_no_operation() {
    let env = TestEnv::new();
    std::fs::create_dir_all(runtime_file(&env)).unwrap();

    let stopped = cli(&env, COLLIE)
        .args(["daemon", "stop", "--json"])
        .json("CommandFailed")
        .unwrap();

    let error = &stopped.documents[0]["error"];
    assert_eq!(stopped.output.exit, Some(8));
    assert_eq!(error["code"], "daemon_unreachable");
    assert_eq!(error["retryable"], true);
    assert!(error.get("operation").is_none());
}

/// Covers: `story:3-11`, `story:3-12`, `story:3-20`, `story:3-22`, `story:3-139`, `command:daemon.start`, `command:daemon.status`, `command:daemon.stop`, `operation:daemon.status`, `operation:daemon.stop`
#[test]
fn daemon_start_status_and_stop_run_one_daemon_of_the_major_under_goodfetch_home() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::unstaged(&env, COLLIE);

    let started = json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    let status = json_of(COLLIE.as_ref(), &env, &["daemon", "status", "--json"]);
    let found = RuntimeFile::read(&runtime_file(&env)).unwrap();
    env.log_level("info,goodfetch::cli::wire=trace");
    let stop = cli(&env, COLLIE)
        .args(["daemon", "stop", "--json"])
        .json("DaemonStatus")
        .unwrap();
    assert_eq!(stop.output.exit, Some(0), "{}", stop.output.stderr);
    let exchange: Vec<_> = stop
        .output
        .stderr
        .lines()
        .filter_map(|line| line.split_once("goodfetch::cli::wire: message "))
        .map(|(_, record)| {
            let field = |key| {
                record
                    .split_whitespace()
                    .find_map(|pair| pair.strip_prefix(key))
                    .unwrap()
                    .trim_matches('"')
            };
            (field("direction="), field("kind="), field("method="))
        })
        .collect();
    assert_eq!(
        exchange,
        [
            ("sent", "request", "hello"),
            ("received", "response", ""),
            ("sent", "request", "daemon.stop"),
            ("received", "response", ""),
        ]
    );
    let stopped = &stop.documents[0];
    assert!(
        !serving_lock_held(&env),
        "stop returned with the serving lock held"
    );
    assert!(
        !runtime_file(&env).exists(),
        "stop left the Daemon published"
    );
    let after = json_of(COLLIE.as_ref(), &env, &["daemon", "status", "--json"]);

    validate(&started, "DaemonStatus");
    validate(&status, "DaemonStatus");
    validate(stopped, "DaemonStatus");
    let copy = &installed_copy(&env);
    let installed: Value = serde_json::from_slice(
        &std::fs::read(env.home().join("installed-executables.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        (
            started["pid"] == status["pid"],
            status["product"].clone(),
            status["pid"].clone(),
            found.version.as_str(),
            installed["executables"][0]["copy"]["kind"].clone(),
            copy.is_file(),
            stopped["pid"].clone(),
            after["pid"].clone(),
        ),
        (
            true,
            json!("collie"),
            json!(found.pid),
            VERSION,
            json!("executable_copy"),
            true,
            Value::Null,
            Value::Null,
        )
    );
}

/// With no service installed, `daemon uninstall` has nothing to remove and
/// `daemon rotate-token` replaces the persistent token a foreground Daemon
/// takes; neither touches a service manager.
///
/// Covers: `story:3-21`, `command:daemon.uninstall`, `command:daemon.rotate-token`
#[test]
fn with_no_service_installed_uninstall_removes_nothing_and_rotate_token_replaces_the_persistent_token()
 {
    let env = TestEnv::new();

    let uninstalled = json_of(COLLIE.as_ref(), &env, &["daemon", "uninstall", "--json"]);
    let rotated = cli(&env, COLLIE)
        .args(["daemon", "rotate-token", "--json"])
        .run()
        .unwrap();
    let status = json_of(COLLIE.as_ref(), &env, &["daemon", "status", "--json"]);

    validate(&uninstalled, "DaemonUninstallOutput");
    validate(
        &serde_json::from_str(&rotated.stdout).unwrap(),
        "TokenRotated",
    );
    assert_eq!(
        (
            uninstalled,
            rotated.exit,
            status["service"].clone(),
            HomeLayout::of(env.home())
                .daemon_file(DaemonFile::Token)
                .exists(),
        ),
        (json!({ "removed": null }), Some(0), Value::Null, true)
    );
}

/// Covers: `story:3-11`, `story:3-12`
#[cfg(unix)]
#[test]
fn the_runtime_file_and_the_socket_are_their_owners_alone() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);

    json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    let found = RuntimeFile::read(&runtime_file(&env)).unwrap();

    let DaemonEndpoint::Unix(socket) = &found.endpoint else {
        panic!(
            "a Daemon listens on a Unix socket here: {:?}",
            found.endpoint
        );
    };
    assert_eq!((mode(&runtime_file(&env)), mode(socket)), (0o600, 0o600));
}

/// Covers: `story:3-11`
#[test]
fn two_starts_at_once_start_one_daemon() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let start = || {
        let mut command = env.process_command(COLLIE);
        command
            .args(["daemon", "start", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command.spawn().unwrap()
    };

    let (first, second) = (start(), start());
    let outputs: Vec<Value> = [first, second]
        .into_iter()
        .map(|child| serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap())
        .collect();

    let found = RuntimeFile::read(&runtime_file(&env)).unwrap();
    assert_eq!(
        (outputs[0]["pid"].clone(), outputs[1]["pid"].clone()),
        (json!(found.pid), json!(found.pid))
    );
}

/// Collie's executable run with a Goodfetch home and a temporary folder of
/// the test's choosing, which stops that home's Daemon when the test ends,
/// passing or failing.
#[cfg(unix)]
struct Under<'env> {
    env: &'env TestEnv,
    home: PathBuf,
    temporary: PathBuf,
}

#[cfg(unix)]
impl Under<'_> {
    fn run(&self, arguments: &[&str]) -> goodfetch_test_support::CliOutput {
        cli(self.env, COLLIE)
            .env("GOODFETCH_HOME", &self.home)
            .env("TMPDIR", &self.temporary)
            .args(arguments)
            .run()
            .unwrap()
    }
}

#[cfg(unix)]
impl Drop for Under<'_> {
    fn drop(&mut self) {
        self.run(&["daemon", "stop"]);
    }
}

/// A Daemon whose Goodfetch home and temporary folder are both too deep
/// for the OS's socket paths, as a long user or project name under a
/// sandbox's or build tool's `TMPDIR` makes them, still serves, on a socket
/// whose path the OS takes.
///
/// Covers: `story:3-11`, `command:daemon.start`
#[cfg(unix)]
#[test]
fn a_daemon_under_a_deep_home_and_temporary_folder_serves_on_a_socket_the_os_takes() {
    let env = TestEnv::new();
    let deep = env
        .folder()
        .join("a folder as deep as a sandbox's or a build tool's temporary folder can be");
    std::fs::create_dir_all(deep.join("tmp")).unwrap();
    let under = Under {
        env: &env,
        home: deep.join("home"),
        temporary: deep.join("tmp"),
    };
    let under_layout = HomeLayout::of(&under.home);
    std::fs::create_dir_all(under_layout.per_major()).unwrap();
    std::fs::copy(
        HomeLayout::of(env.home()).user_configuration(),
        under_layout.user_configuration(),
    )
    .unwrap();

    let started = under.run(&["daemon", "start", "--json"]);
    let found = RuntimeFile::read(&RuntimeFile::path(&under.home, VERSION));

    let socket = found.as_ref().ok().map(|found| match &found.endpoint {
        DaemonEndpoint::Unix(socket) => socket.as_os_str().len() <= 103,
        DaemonEndpoint::Tcp(_) => false,
    });
    assert_eq!(
        (started.exit, socket),
        (Some(0), Some(true)),
        "{}",
        started.stderr
    );
}

/// Covers: `story:3-18`, `setting:daemon.idle_timeout`
#[test]
fn the_daemon_stops_once_no_client_was_connected_for_its_idle_timeout() {
    let env = TestEnv::new();
    // Leave enough headroom for `daemon start`'s own status probe to connect
    // before the idle timer fires under AddressSanitizer or heavy host load.
    short_idle(&env, 2_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);

    json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    wait_until_stopped(&env);
    let after = json_of(COLLIE.as_ref(), &env, &["daemon", "status", "--json"]);

    assert_eq!(
        (after["pid"].clone(), runtime_file(&env).exists()),
        (Value::Null, false)
    );
}

/// Covers: `story:3-19`
#[test]
fn the_daemon_stays_up_while_a_client_is_connected_and_stops_after_it_disconnects() {
    // Ample headroom for loaded and AddressSanitizer runs so `daemon start`
    // can exit and this test can read `daemon.json` and connect before the
    // Daemon's idle timer fires.
    const IDLE_TIMEOUT_MS: u64 = 5_000;
    let env = TestEnv::new();
    short_idle(&env, IDLE_TIMEOUT_MS);
    let _stops = StopsTheDaemon::of(&env, COLLIE);

    let started = json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    let found = RuntimeFile::read(&runtime_file(&env)).unwrap();
    // Connect immediately after `daemon start` instead of spawning another
    // CLI subprocess first so the Daemon cannot go idle on a loaded host.
    let client = crate::daemon_client(&found);
    assert_eq!(started["pid"], json!(found.pid), "{started}");

    // Hold the Connection open past `daemon.idle_timeout`.
    std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 500));
    let during = json_of(COLLIE.as_ref(), &env, &["daemon", "status", "--json"]);
    assert_eq!(during["pid"], started["pid"], "{during}");

    drop(client);
    wait_until_stopped(&env);
    let after = json_of(COLLIE.as_ref(), &env, &["daemon", "status", "--json"]);
    assert_eq!(
        (after["pid"].clone(), runtime_file(&env).exists()),
        (Value::Null, false)
    );
}

/// `daemon launched`, which a start and the major's service run, serves as
/// the Daemon: once it listens it prints the runtime file that `daemon
/// status` reads, and it exits `0` when `daemon stop` stops it.
///
/// Covers: `command:daemon.launched`
#[test]
fn daemon_launched_prints_its_runtime_file_once_it_serves_and_exits_0_when_stopped() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let mut command = env.process_command(COLLIE);
    command
        .args(["daemon", "launched"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let daemon = env.spawn(&mut command).unwrap();
    let mut ready = String::new();
    BufReader::new(daemon.child().stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    let printed: RuntimeFile = serde_json::from_str(&ready).unwrap();

    let status = json_of(COLLIE.as_ref(), &env, &["daemon", "status", "--json"]);
    json_of(COLLIE.as_ref(), &env, &["daemon", "stop", "--json"]);
    let exit = daemon.child().wait().unwrap().code();
    record_command(&env, &["daemon", "launched"], exit).unwrap();

    assert_eq!((status["pid"].clone(), exit), (json!(printed.pid), Some(0)));
}

/// The Daemon socket of the Daemon the runtime file of `env`'s home names,
/// as the endpoint table's listener, with its token.
pub(crate) fn socket_listener(env: &TestEnv) -> Listener {
    let found = RuntimeFile::read(&runtime_file(env)).unwrap();
    let address = match &found.endpoint {
        #[cfg(unix)]
        DaemonEndpoint::Unix(path) => ListenerAddress::Unix(path.clone()),
        #[cfg(not(unix))]
        DaemonEndpoint::Unix(_) => unreachable!("a Daemon listens on TCP here"),
        DaemonEndpoint::Tcp(address) => ListenerAddress::Tcp(*address),
    };
    let hello = goodfetch_test_client::Hello::needing(Product::Collie)
        .surface(Surface::SdkTypescript)
        .params();
    Listener::new(
        ListenerKind::DaemonSocket,
        Endpoint::JsonRpc {
            address,
            hello: Hello::new(hello.as_object().unwrap().clone(), "token"),
        },
        found.token,
    )
}

/// The token of the Daemon the runtime file of `env`'s home names.
fn daemon_token(env: &TestEnv) -> String {
    RuntimeFile::read(&runtime_file(env)).unwrap().token
}

/// The endpoint table's Daemon socket column, each refusal found in the
/// Audit log: the token of a launch `daemon stop` ended is expired, that of
/// the launch `daemon restart` replaced is revoked, and the operator's ops
/// token, read-only on `/metrics`, is scoped elsewhere.
///
/// Covers: `story:3-12`, `story:4-21`, `story:4-24`, `story:4-90`
#[test]
fn the_daemon_socket_passes_its_endpoint_table_rows() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let mut canaries = Canaries::new(env.seed());
    let ops_token = crate::endpoint::provision_ops_token(&env, &mut canaries);
    json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    let expired = daemon_token(&env);
    json_of(COLLIE.as_ref(), &env, &["daemon", "stop", "--json"]);
    json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    let revoked = daemon_token(&env);
    json_of(COLLIE.as_ref(), &env, &["daemon", "restart", "--json"]);
    let listener = socket_listener(&env)
        .with_other_listener_token("a-private-endpoints-token")
        .with_expired_token(expired)
        .with_revoked_token(revoked)
        .with_scoped_elsewhere_token(ops_token);

    let ran =
        EndpointRunner::new(crate::endpoint::audit_verifier(&env, "daemon_socket")).run(&listener);

    assert_eq!(ran, Ok(()));
}

/// Starts the Scripted engine as the Daemon of the test's home, on a script
/// of the corpus's `daemon/` group.
pub(crate) fn scripted_daemon(env: &TestEnv, script: &str) -> Process {
    let scripted = tools()
        .unwrap()
        .path(goodfetch_test_support::Tool::ScriptedEngine)
        .unwrap()
        .to_owned();
    let mut command = env.process_command(scripted);
    command
        .arg("--script")
        .arg(engine_script(script))
        .args(["--mode", "socket"])
        .stderr(Stdio::null());
    let process = env.spawn(&mut command).unwrap();
    reported_address(&mut process.child()).unwrap();
    process
}

fn stderr_snapshot(env: &TestEnv, name: &str, stderr: &str) {
    let values = SnapshotValues::of(env).with_path(COLLIE, "[COLLIE]");
    snapshot_settings(&values).bind(|| insta::assert_snapshot!(name, stderr.trim()));
}

/// A Daemon that refuses this Client's version, while it cannot hand over,
/// fails `--daemon` with a `fix` naming this executable's `daemon restart`
/// by its path (ADR 0098).
///
/// Covers: `story:3-5`, `story:3-4`, `error:protocol_version_unsupported`
#[test]
fn a_daemon_refusing_the_clis_version_fails_it_with_a_fix_naming_its_daemon_restart() {
    let env = TestEnv::new();
    let scripted = scripted_daemon(&env, "daemon/cli-hello-refused.json");

    let output = cli(&env, COLLIE)
        .args(["config", "explain", "daemon", "--daemon"])
        .run()
        .unwrap();
    scripted.child().wait().unwrap();

    assert_eq!(output.exit, Some(11), "{}", output.stderr);
    stderr_snapshot(&env, "daemon_refused_version", &output.stderr);
}

/// A runtime file left by a Daemon that died is replaced by the next start.
///
/// Covers: `story:3-11`
#[test]
fn a_runtime_file_whose_daemon_died_is_replaced() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let scripted = scripted_daemon(&env, "daemon/dead-pid.json");
    scripted.child().wait().unwrap();
    let dead = RuntimeFile::read(&runtime_file(&env)).unwrap();

    let started = json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);

    assert_eq!(
        (started["pid"].is_u64(), started["pid"] == json!(dead.pid)),
        (true, false)
    );
}

/// A Daemon that drops the Connection before it answers fails the command
/// with `connection_lost`, exit `8`, as every command that reaches the
/// Daemon does, rather than hanging it (ticket #1183).
///
/// Covers: `story:3-11`
#[test]
fn a_connection_dropped_mid_command_fails_the_command() {
    let env = TestEnv::new();
    let scripted = scripted_daemon(&env, "daemon/cli-connection-dropped.json");

    let output = cli(&env, COLLIE)
        .args(["config", "explain", "daemon", "--daemon"])
        .run()
        .unwrap();
    scripted.child().wait().unwrap();

    assert_eq!(
        (
            output.exit,
            output.stdout.as_str(),
            output
                .stderr
                .lines()
                .any(|line| line == "code: connection_lost"),
        ),
        (Some(8), "", true),
        "{}",
        output.stderr
    );
}

/// A Daemon that cannot read a `daemon` command's `hello` answers it with
/// an error whose id is null and answers nothing more: the command ends
/// refused with that error, as a generated command does, rather than
/// waiting for an answer that never comes.
///
/// Covers: `story:3-11`, `command:daemon.status`
#[test]
fn a_daemon_command_whose_hello_meets_an_error_without_id_ends_refused() {
    let env = TestEnv::new();
    let scripted = scripted_daemon(&env, "daemon/cli-daemon-hello-unreadable.json");

    let output = cli(&env, COLLIE)
        .args(["daemon", "status", "--json"])
        .run()
        .unwrap();
    let played = scripted.child().wait().unwrap();
    let failed: Value = serde_json::from_str(&output.stdout).unwrap_or(Value::Null);

    assert_eq!(
        (
            output.exit,
            failed["error"]["code"].clone(),
            played.success(),
        ),
        (Some(1), json!("message_too_large"), true),
        "{output}"
    );
}

/// The protocol's Compatibility corpus, recorded against an Attached
/// engine.
const CLIENT_TRANSCRIPT: &str = include_str!("../../../../compat/protocol/head/client.jsonl");
const ENGINE_TRANSCRIPT: &str = include_str!("../../../../compat/protocol/head/engine.jsonl");

/// Takes out each reply's engine instance, new in each engine process so
/// never the one recorded, answering whether each it took is a string.
fn without_engine_instances(messages: &mut [Value]) -> Vec<bool> {
    messages
        .iter_mut()
        .filter_map(|message| message["result"].as_object_mut()?.remove("engine_instance"))
        .map(|instance| instance.is_string())
        .collect()
}

/// A Client's transcript of the protocol's `head/` set, its `hello` given
/// the Daemon's token, replays against the current Daemon, each response
/// the one recorded but for the engine instance its `hello` names
/// (ADR 0066).
///
/// Covers: `format:protocol`, `story:3-4`
#[test]
fn the_protocols_client_transcript_replays_against_the_daemon() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    let found = RuntimeFile::read(&runtime_file(&env)).unwrap();
    let mut client = DaemonClient::connect(&found.endpoint);
    let expected: Vec<Value> = ENGINE_TRANSCRIPT
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    for line in CLIENT_TRANSCRIPT.lines() {
        let mut message: Value = serde_json::from_str(line).unwrap();
        if message["method"] == json!("hello") {
            message["params"]["token"] = json!(found.token);
        }
        client.send(&message);
    }
    let mut received: Vec<Value> = (0..expected.len())
        .map(|_| client.next().unwrap())
        .collect();

    let by_id = |message: &Value| message["id"].to_string();
    let mut expected = expected;
    expected.sort_by_key(by_id);
    received.sort_by_key(by_id);
    let named = without_engine_instances(&mut received);
    let recorded = without_engine_instances(&mut expected);
    assert_eq!((received, named), (expected, recorded));
}

/// The CLI's `--group-member` flag pins a Run start to the named Group member
/// on the wire (ADR 0055, issue 1358).
///
/// Covers: `story:11-133`
#[test]
fn cli_group_member_flag_pins_run_start_on_the_wire() {
    let env = TestEnv::new();
    let daemon = scripted_daemon(&env, "daemon/cli-group-member.json");

    let output = cli(&env, COLLIE)
        .args([
            "run",
            "start",
            "--group-member",
            "member-a",
            "--daemon",
            "--json",
        ])
        .run()
        .unwrap();
    let status = daemon.child().wait().unwrap();

    assert_eq!(output.exit, Some(0), "stderr: {}", output.stderr);
    assert!(
        status.success(),
        "scripted daemon did not match group_member"
    );
    let parsed: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(parsed["run_id"], json!("01ke6p4ym0j8x3v5wq2rtbn7hc"));
}

/// Whether the Daemon of `env`'s home currently holds its serving lock.
fn serving_lock_held(env: &TestEnv) -> bool {
    let lock = std::fs::File::open(HomeLayout::of(env.home()).daemon_file(DaemonFile::ServingLock))
        .unwrap();
    matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// Asks the Daemon `found` names to stop and keeps the asking Connection open
/// so the Daemon stays held between closing its listener socket and removing
/// its runtime file (in `close_all_but`, up to `STOP_GRACE`). Dropping the
/// returned Client lets the Daemon finish unpublishing and release its
/// serving lock.
fn hold_stopping_daemon(env: &TestEnv, found: &RuntimeFile) -> DaemonClient {
    let mut stopper = crate::daemon_client(found);
    stopper.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "daemon.stop",
        "params": {},
    }));
    let reply = stopper.next().unwrap();
    assert!(reply.get("result").is_some(), "{reply}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let closed = loop {
        if !DaemonClient::is_listening(&found.endpoint) {
            break true;
        }
        if std::time::Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(
        closed,
        "the stopping Daemon did not close its listener socket in time"
    );
    assert!(
        runtime_file(env).exists() && serving_lock_held(env),
        "the stopping Daemon should still hold its serving lock and keep its runtime file while the asking Connection stays open"
    );
    stopper
}

/// A CLI command that meets a local Daemon which has closed its listener
/// socket while still holding its serving lock and runtime file waits for
/// that Daemon to finish stopping, then starts the next Daemon instead of
/// failing.
///
/// Covers: `story:3-11`
#[test]
fn a_cli_command_racing_a_stopping_daemon_waits_for_it_and_starts_the_next_daemon() {
    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    let first = RuntimeFile::read(&runtime_file(&env)).unwrap();
    let stopper = hold_stopping_daemon(&env, &first);

    let mut command = env.process_command(COLLIE);
    command
        .args(["config", "explain", "daemon", "--daemon", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    env.user_configuration("daemon.idle_timeout = 60000\nlog.level = \"debug\"\n");
    let mut racing = command.spawn().unwrap();
    let mut stderr = BufReader::new(racing.stderr.take().unwrap());
    let mut stderr_log = String::new();
    let mut line = String::new();
    let mut waited = false;
    while stderr.read_line(&mut line).unwrap() > 0 {
        stderr_log.push_str(&line);
        if line.contains("waiting for the stopping Daemon to release its serving lock") {
            waited = true;
            break;
        }
        line.clear();
    }
    assert!(
        waited,
        "the racing CLI never waited for the stopping Daemon; stderr:\n{stderr_log}"
    );
    assert!(
        racing.try_wait().unwrap().is_none(),
        "the racing CLI exited before the stopping Daemon was released; stderr:\n{stderr_log}"
    );
    assert!(
        runtime_file(&env).exists()
            && serving_lock_held(&env)
            && RuntimeFile::read(&runtime_file(&env))
                .ok()
                .map(|found| found.pid)
                == Some(first.pid),
        "the stopping Daemon finished before the test released it"
    );
    drop(stopper);
    let output = std::thread::scope(|scope| {
        let drain = scope.spawn(|| {
            let _ = std::io::Read::read_to_string(&mut stderr, &mut stderr_log);
        });
        let output = racing.wait_with_output().unwrap();
        drain.join().unwrap();
        output
    });
    let next_pid = RuntimeFile::read(&runtime_file(&env))
        .ok()
        .map(|found| found.pid);

    assert_eq!(
        (
            output.status.code(),
            next_pid.is_some_and(|pid| pid != first.pid),
        ),
        (Some(0), true),
        "stdout: {}\nstderr: {stderr_log}",
        String::from_utf8_lossy(&output.stdout),
    );
    let explained: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(explained.is_object(), "{explained}");
}

/// A Daemon started by `daemon start` does not inherit a caller's open file
/// descriptors beyond stdio, so an inheritable `flock` held by the parent is
/// released once the parent and `daemon start` close their copies even while
/// the Daemon keeps running.
///
/// Covers: `story:3-11`
#[cfg(unix)]
#[test]
#[expect(
    unsafe_code,
    reason = "pre_exec and fcntl clear FD_CLOEXEC on a test lock descriptor to simulate an inheritable parent lock"
)]
fn daemon_start_does_not_inherit_parent_lock_descriptors() {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;

    let env = TestEnv::new();
    short_idle(&env, 60_000);
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    std::fs::create_dir_all(env.home()).unwrap();

    let lock_path = env.home().join("inherited-parent.lock");
    let lock_file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    lock_file.lock().unwrap();
    let raw_fd = lock_file.as_raw_fd();

    let mut command = env.process_command(COLLIE);
    command
        .args(["daemon", "start", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: the closure runs in the child between fork and exec, invoking
    // only async-signal-safe `fcntl` calls on the inherited descriptor.
    unsafe {
        command.pre_exec(move || {
            let flags = libc::fcntl(raw_fd, libc::F_GETFD);
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "daemon start failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        serving_lock_held(&env),
        "the Daemon should still be running when checking lock release"
    );

    drop(lock_file);

    let probe = std::fs::File::options()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    assert!(
        probe.try_lock().is_ok(),
        "the started Daemon inherited the parent's locked file descriptor"
    );
}
