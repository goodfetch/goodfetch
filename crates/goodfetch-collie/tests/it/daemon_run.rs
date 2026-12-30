//! `daemon run`, the foreground Daemon, through Collie's executable (spec
//! #213's Seam 1; ADR 0049): it listens on the configured
//! `daemon.address`, writes no runtime file, never stops idle and logs
//! JSON lines to stdout; it refuses an address that is not loopback; and on
//! `SIGTERM` it checkpoints each run as resumable and exits, its runs
//! resuming on its next start. On Linux it runs as PID 1 of a PID
//! namespace, a container's, and reaps every process orphaned there.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests start processes, signal them, and read the Daemon's files and logs themselves; its SQL statements are its own, on no Shared path (ADR 0140)"
)]

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use goodfetch_protocol::home::{DaemonFile, RUN_FILE};
use goodfetch_test_client::DaemonClient;
use goodfetch_test_client::HomeLayout;
pub(crate) use goodfetch_test_support::Foreground;
use goodfetch_test_support::{DaemonEndpoint, RuntimeFile, TestEnv};
use serde_json::{Value, json};

use crate::daemon_hello;

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// This commit's Product version, whose major folder is `0.0`.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The `daemon.address` a test configures: loopback on port 0, so the
/// Daemon takes a free port itself and names it in its log (TESTING.md: no
/// fixed ports). A port the test found free and released could be taken by
/// another process before the Daemon binds it (FQ49).
pub(crate) const ANY_PORT: &str = "127.0.0.1:0";

/// Whether `endpoint` is where a Daemon configured with [`ANY_PORT`] serves:
/// loopback, on a port it took, which is not the default one of the
/// executable's Product version.
pub(crate) fn took_a_free_port(endpoint: &DaemonEndpoint) -> bool {
    let version =
        goodfetch_protocol::connection::ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let default = goodfetch_protocol::daemon::default_address(&version);
    matches!(endpoint, DaemonEndpoint::Tcp(bound)
        if bound.ip() == Ipv4Addr::LOCALHOST
            && bound.port() != 0
            && *bound != default)
}

/// The persistent token Clients of the foreground Daemon open with.
pub(crate) fn token(env: &TestEnv) -> String {
    std::fs::read_to_string(HomeLayout::of(env.home()).daemon_file(DaemonFile::Token)).unwrap()
}

/// A Client of the foreground Daemon at `endpoint`.
pub(crate) fn opened(env: &TestEnv, endpoint: &DaemonEndpoint) -> DaemonClient {
    DaemonClient::opened(endpoint, &daemon_hello(&token(env)))
}

fn run_folder(env: &TestEnv, run_id: &str) -> PathBuf {
    HomeLayout::of(env.home()).run_folder(run_id)
}

/// The run row of `run_id`'s run file: its lifecycle, stop reason and run
/// epoch.
fn run_row(env: &TestEnv, run_id: &str) -> Value {
    let file = rusqlite::Connection::open(run_folder(env, run_id).join(RUN_FILE)).unwrap();
    let row: String = file
        .query_row(
            "SELECT json_object('lifecycle', lifecycle, 'stop_reason', json(stop_reason), 'epoch', epoch) FROM run",
            [],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&row).unwrap()
}

/// The foreground Daemon listens on the address user configuration gives,
/// logs JSON lines to stdout, writes no runtime file and is still serving
/// long after its idle timeout with no Client connected.
///
/// Covers: `story:3-98`, `command:daemon.run`, `setting:daemon.address`
#[test]
fn daemon_run_listens_on_the_configured_address_logs_json_to_stdout_and_never_stops_idle() {
    let env = TestEnv::new();
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\ndaemon.idle_timeout = 100\n"
    ));

    let mut daemon = Foreground::start(&env, COLLIE, &[]);
    let endpoint = daemon.serving();
    std::thread::sleep(Duration::from_secs(1));
    let mut client = opened(&env, &endpoint);
    let status = client.call(1, "daemon.status", &json!({}));
    drop(client);
    let exited = daemon.terminate();

    let not_json: Vec<&String> = daemon
        .logged
        .iter()
        .filter(|line| serde_json::from_str::<Value>(line).is_err())
        .collect();
    assert_eq!(
        (
            took_a_free_port(&endpoint),
            status["result"]["kept_alive"].clone(),
            RuntimeFile::path(env.home(), VERSION).exists(),
            not_json,
            exited,
        ),
        (true, json!(true), false, Vec::<&String>::new(), true,)
    );
}

/// Unless it terminates TLS, `daemon run` refuses an address that is not
/// loopback, naming the keys that would let it listen there, and starts
/// nothing.
///
/// Covers: `story:3-98`, `story:4-25`, `error:setting_invalid`
#[test]
fn daemon_run_refuses_an_address_that_is_not_loopback() {
    let env = TestEnv::new();
    env.user_configuration("daemon.address = \"0.0.0.0:7900\"\n");

    let mut daemon = Foreground::start(&env, COLLIE, &[]);
    let refusal = daemon.first_record("code", "setting_invalid");

    let exited = daemon.process.child().wait().unwrap();
    let message = refusal["message"].as_str().unwrap_or_default();
    assert_eq!(
        (
            exited.code(),
            [
                "`daemon.address`",
                "`daemon.tls.cert_file`",
                "`daemon.tls.key_file`"
            ]
            .map(|key| message.contains(key)),
        ),
        (Some(1), [true; 3]),
        "{refusal}"
    );
}

/// On `SIGTERM`, under a short drain grace from the environment, the
/// foreground Daemon stops each live run with a Checkpoint, resumable, and
/// exits; its next start resumes both runs by their Run IDs, at the
/// next run epoch, and each finishes.
///
/// Covers: `story:3-99`, `setting:daemon.drain_grace`, `operation:run.resume`
#[test]
fn on_sigterm_daemon_run_checkpoints_each_run_and_its_next_start_resumes_them() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let grace = [("GOODFETCH_DAEMON_DRAIN_GRACE", "5000")];

    let mut first = Foreground::start(&env, COLLIE, &grace);
    let endpoint = first.serving();
    let mut client = opened(&env, &endpoint);
    for (id, run_id) in [(1, "first"), (2, "second")] {
        let started = client.call(id, "run.start", &json!({ "run_id": run_id }));
        assert!(started.get("result").is_some(), "{started}");
    }
    let drained = first.terminate();
    drop(client);
    let stopped = ["first", "second"].map(|run_id| {
        (
            run_row(&env, run_id),
            run_folder(&env, run_id).join("checkpoint.sqlite").is_file(),
        )
    });

    let mut second = Foreground::start(&env, COLLIE, &grace);
    let endpoint = second.serving();
    let mut client = opened(&env, &endpoint);
    let resumed = [(3, "first"), (4, "second")].map(|(id, run_id)| {
        let resumed = client.call(id, "run.resume", &json!({ "run_id": run_id }));
        let finished = client.call(id + 10, "run.finish", &json!({ "run_id": run_id }));
        (
            resumed["result"]["started_as"].clone(),
            finished["result"]["lifecycle"].clone(),
            run_row(&env, run_id)["epoch"].clone(),
        )
    });
    drop(client);
    let exited = second.terminate();

    let drained_run = (
        json!({ "lifecycle": "stopped", "stop_reason": { "kind": "drain" }, "epoch": 1 }),
        true,
    );
    let resumed_run = (json!("resumed"), json!("finished"), json!(2));
    assert_eq!(
        (drained, stopped, resumed, exited),
        (
            true,
            [drained_run.clone(), drained_run],
            [resumed_run.clone(), resumed_run],
            true
        )
    );
}

/// Picks an unbound loopback port below Linux's default ephemeral range
/// (`32_768..60_999`) and disjoint from Valkey Cluster test pools
/// (`17_000..22_000` and `27_000..32_000`) so `group::resume()` re-binding the
/// persisted `peer_address` after `first.terminate()` cannot lose its port to
/// a concurrent test's `bind(0)`.
#[expect(
    clippy::disallowed_types,
    reason = "probes an unbound non-ephemeral loopback port for a group restart test (ADR 0060)"
)]
fn pick_non_ephemeral_peer_address(env: &TestEnv, attempt: u64) -> String {
    const BASE: u16 = 22_000;
    const SPAN: u16 = 5_000;

    let mixed = env
        .seed()
        .wrapping_add(u64::from(std::process::id()).wrapping_mul(0x9e37_79b9))
        .wrapping_add(attempt.wrapping_mul(251));
    let start = u16::try_from(mixed % u64::from(SPAN))
        .expect("invariant: remainder modulo SPAN fits in u16");
    for step in 0..SPAN {
        let port = BASE + (start + step) % SPAN;
        if std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            return format!("127.0.0.1:{port}");
        }
    }
    panic!(
        "no free non-ephemeral loopback port in {BASE}..{}",
        BASE + SPAN
    );
}

/// Forms a single-member Daemon group in `env`, removes the persisted
/// *group redirect* row from `usage-ledger.sqlite`, and returns the ledger
/// handle alongside an open `BEGIN EXCLUSIVE` SQLite connection that blocks
/// `group::resume()`'s `write_group_redirect` until released.
pub(crate) fn form_group_and_lock_redirect_ledger(
    env: &TestEnv,
) -> (goodfetch_engine::ledger::Ledger, rusqlite::Connection) {
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let mut first = Foreground::start(env, COLLIE, &[]);
    let endpoint = first.serving();
    let mut client = opened(env, &endpoint);
    let mut formed = Value::Null;
    for attempt in 0..8_u64 {
        let peer_address = pick_non_ephemeral_peer_address(env, attempt);
        formed = client.call(
            i64::try_from(attempt + 1).expect("invariant: attempt fits in i64"),
            "group.init",
            &json!({ "name": "lead", "peer_address": peer_address }),
        );
        if formed.get("result").is_some() {
            break;
        }
    }
    assert!(formed.get("result").is_some(), "{formed}");
    drop(client);
    assert!(first.terminate(), "first foreground daemon must exit 0");

    let ledger_path = env.home().join("usage-ledger.sqlite");
    let ledger = goodfetch_engine::ledger::Ledger::at(ledger_path.clone(), None);
    ledger.remove_group_redirect("lead").unwrap();
    assert_eq!(
        ledger.external_group_redirect().unwrap(),
        None,
        "redirect row must be absent before restart"
    );

    let blocker = rusqlite::Connection::open(&ledger_path).unwrap();
    blocker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    (ledger, blocker)
}

/// The foreground Daemon must finish `group::resume()` (renewing its *group
/// redirect* row in `usage-ledger.sqlite`) before announcing readiness on
/// stdout (`DaemonStatus` under `--json` and `"the foreground Daemon serves"`).
///
/// Covers: `story:3-98`, `command:daemon.run`
#[test]
fn daemon_run_announces_readiness_only_after_group_resume_completes() {
    use std::io::{BufRead as _, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc;

    let env = TestEnv::new();
    let (ledger, blocker) = form_group_and_lock_redirect_ledger(&env);

    let mut command = env.process_command(COLLIE);
    command
        .args(["daemon", "run", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let process = env.spawn(&mut command).unwrap();
    let stdout = process.child().stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader_thread = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { return };
            if tx.send(line).is_err() {
                return;
            }
        }
    });

    // While `group::resume()` is blocked on the ledger lock, `daemon run` may
    // emit group startup logs on stdout, but must not announce readiness
    // (`DaemonStatus` or `"the foreground Daemon serves"`).
    let hold_until = std::time::Instant::now() + Duration::from_millis(500);
    let mut premature_readiness = None;
    while let Some(remaining) = hold_until.checked_duration_since(std::time::Instant::now()) {
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                let parsed: Value =
                    serde_json::from_str(&line).expect("foreground daemon stdout line is JSON");
                let is_status = parsed.get("address").is_some() && parsed.get("pid").is_some();
                let is_serves =
                    parsed["fields"]["message"] == json!("the foreground Daemon serves");
                if is_status || is_serves {
                    premature_readiness = Some(line);
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                premature_readiness = Some("stdout closed prematurely".to_owned());
                break;
            }
        }
    }
    let _ = blocker.execute_batch("ROLLBACK;");
    drop(blocker);
    assert!(
        premature_readiness.is_none(),
        "foreground daemon announced readiness before group::resume() completed: {premature_readiness:?}"
    );

    // Once unblocked, `daemon run --json` emits `DaemonStatus`, and by that
    // moment the renewed group redirect row must already be in the ledger.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut saw_status = None;
    let mut saw_serves = false;
    while saw_status.is_none() || !saw_serves {
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .expect("foreground daemon must announce readiness after group::resume() unblocks");
        let line = rx
            .recv_timeout(remaining)
            .expect("foreground daemon must emit readiness lines after group::resume() unblocks");
        let parsed: Value = serde_json::from_str(&line).expect("valid JSON line");
        if saw_status.is_none() && parsed.get("address").is_some() && parsed.get("pid").is_some() {
            let observed = ledger.external_group_redirect().unwrap();
            assert_eq!(
                observed.as_ref().map(|row| row.member_name.as_str()),
                Some("lead"),
                "group::resume() must write the renewed group redirect row before DaemonStatus is printed"
            );
            saw_status = Some(parsed);
        } else if parsed["fields"]["message"] == json!("the foreground Daemon serves") {
            let observed = ledger.external_group_redirect().unwrap();
            assert_eq!(
                observed.as_ref().map(|row| row.member_name.as_str()),
                Some("lead"),
                "group::resume() must write the renewed group redirect row before logging that it serves"
            );
            saw_serves = true;
        }
    }
    assert!(saw_status.is_some());
    assert!(saw_serves);

    let _ = process.child().kill();
    let _ = process.child().wait();
    let _ = reader_thread.join();
}

/// The foreground Daemon as PID 1 of a container (ADR 0049).
#[cfg(target_os = "linux")]
mod pid_one {
    use std::path::Path;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use goodfetch_test_support::TestEnv;

    use super::{ANY_PORT, COLLIE, Foreground};

    /// The test-only copy of util-linux's `unshare` that `ci/os-services.sh
    /// setup` installs, root-owned, with an AppArmor profile that gives it
    /// user namespaces under Ubuntu's restriction on unprivileged ones, which
    /// stays on for every other program, `/usr/bin/unshare` included (ADR
    /// 0049; TESTING.md, Storage, network and OS services).
    const TEST_UNSHARE: &str = "/usr/local/libexec/goodfetch-test-tools/unshare";

    /// A command running the setup's `unshare`, or the one on `PATH` on a
    /// host the setup never ran on. It fails the test at once, naming the
    /// restriction, when that `unshare` cannot map the test's user to root
    /// in a user namespace of its own, rather than leave a Daemon that never
    /// started.
    fn unshare(env: &TestEnv) -> std::process::Command {
        let program = if Path::new(TEST_UNSHARE).exists() {
            TEST_UNSHARE
        } else {
            "unshare"
        };
        let probe = env
            .process_command(program)
            .args(["--user", "--map-root-user", "true"])
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|error| panic!("`{program}` did not run: {error}"));
        assert!(
            probe.status.success(),
            "`{program}` cannot map the test's user to root in a user namespace of its own \
             ({}). On Ubuntu, `kernel.apparmor_restrict_unprivileged_userns=1` refuses it to \
             every program that no AppArmor profile gives `userns`: run `ci/os-services.sh \
             setup`, which installs `{TEST_UNSHARE}` with such a profile",
            String::from_utf8_lossy(&probe.stderr).trim()
        );
        env.process_command(program)
    }

    /// How long the test waits for every orphan to be reaped; a failure,
    /// never a measure.
    const DEADLINE: Duration = Duration::from_secs(60);

    /// A process as `/proc/<pid>/stat` gives it: its name, state and parent.
    struct Stat {
        pid: u32,
        name: String,
        state: char,
        parent: u32,
    }

    fn stat(pid: u32) -> Option<Stat> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (name, rest) = stat.split_once(" (")?.1.rsplit_once(") ")?;
        let mut fields = rest.split(' ');
        let state = fields.next()?.chars().next()?;
        let parent = fields.next()?.parse().ok()?;
        Some(Stat {
            pid,
            name: name.to_owned(),
            state,
            parent,
        })
    }

    /// Every process under `root`, as its name and whether it is a zombie.
    fn under(root: u32) -> Vec<(String, bool)> {
        let all: Vec<Stat> = std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter_map(stat)
            .collect();
        let mut found = vec![root];
        let mut under = Vec::new();
        while let Some(parent) = found.pop() {
            for child in all.iter().filter(|stat| stat.parent == parent) {
                found.push(child.pid);
                under.push((child.name.clone(), child.state == 'Z'));
            }
        }
        under.sort();
        under
    }

    /// Run as PID 1 of a PID namespace of its own, as a container runs it,
    /// with no `tini`, `daemon run` reaps every process orphaned in it: once
    /// they exited, only its own two processes are left, the reaper and the
    /// Daemon, none of them a zombie, and it drains on `SIGTERM` there too.
    /// The orphans stand in for a browser's descendants, which the kernel
    /// gives to PID 1 the same way when the browser exits first: this
    /// version pins no browser for Linux yet.
    ///
    /// Covers: `story:3-100`
    #[test]
    fn as_pid_one_of_a_container_daemon_run_reaps_every_orphan() {
        let env = TestEnv::new();
        env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
        let mut command = unshare(&env);
        command
            .args([
                "--user",
                "--map-root-user",
                "--pid",
                "--fork",
                "--kill-child",
                "--mount-proc",
            ])
            .arg(COLLIE)
            .args(["daemon", "run"]);
        let mut daemon = Foreground::spawned(&env, &mut command);
        daemon.serving();
        let unshare = daemon.process.child().id();
        let pid_one = std::fs::read_to_string(format!("/proc/{unshare}/task/{unshare}/children"))
            .unwrap()
            .trim()
            .to_owned();
        // A shell in the namespace starts two `sleep`s in the background and
        // exits at once, leaving them to PID 1.
        let orphaned = std::process::Command::new("nsenter")
            .args([
                "--target",
                &pid_one,
                "--user",
                "--pid",
                "--preserve-credentials",
            ])
            .args(["sh", "-c", "sleep 1 & sleep 1 &"])
            .status()
            .unwrap();

        let began = Instant::now();
        let left = loop {
            let left = under(unshare);
            let only_its_own = left
                .iter()
                .all(|(name, zombie)| name.starts_with("goodfetch-colli") && !zombie);
            if only_its_own || began.elapsed() > DEADLINE {
                break left;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &pid_one])
            .status()
            .unwrap();
        let exited = daemon.process.child().wait().unwrap();

        assert_eq!(
            (orphaned.success(), left, sent.success(), exited.success()),
            (
                true,
                vec![
                    ("goodfetch-colli".to_owned(), false),
                    ("goodfetch-colli".to_owned(), false),
                ],
                true,
                true,
            )
        );
    }
}

/// While a foreground Daemon drains on `SIGTERM`, an open Effect holds
/// `send_window.settle()` so `daemon.health` deterministically reports
/// `draining` in `unready`; closing the Effect lets the Daemon checkpoint the
/// run and exit cleanly without waiting out `daemon.drain_grace`.
#[cfg(unix)]
#[test]
fn daemon_health_reports_draining_while_foreground_daemon_drains_on_sigterm() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let grace = [("GOODFETCH_DAEMON_DRAIN_GRACE", "10000")];

    let mut daemon = Foreground::start(&env, COLLIE, &grace);
    let endpoint = daemon.serving();
    let mut client = opened(&env, &endpoint);
    let started = client.call(1, "run.start", &json!({ "run_id": "draining" }));
    assert!(started.get("result").is_some(), "{started}");
    // Hold an open Effect across SIGTERM so `send_window.settle()` keeps the
    // Daemon in `Draining` until `daemon.health` observes it (`drain_grace` is
    // only an upper bound when no Effects are open).
    let effect = client.call(
        2,
        "effect.open",
        &json!({ "run_id": "draining", "key": "hold-drain" }),
    );
    assert_eq!(effect["result"]["answer"], json!("perform"), "{effect}");
    let entry = effect["result"]["entry"]
        .as_str()
        .expect("effect.open perform includes entry")
        .to_owned();

    daemon.signal();

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut saw_draining = false;
    let mut seq = 3;
    while std::time::Instant::now() < deadline {
        let health = client.call(seq, "daemon.health", &json!({}));
        seq += 1;
        if health["result"]["unready"]
            .as_array()
            .is_some_and(|reasons| reasons.iter().any(|r| r == "draining"))
        {
            saw_draining = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let closed = client.call(
        seq,
        "effect.close",
        &json!({
            "run_id": "draining",
            "entry": entry,
            "outcome": { "ended": "returned", "output": 1 },
        }),
    );
    drop(client);
    let exited = daemon.exited();
    let drained_cleanly = daemon.logged.iter().any(|line| {
        serde_json::from_str::<Value>(line).is_ok_and(|record| {
            record["fields"]["message"] == json!("the Daemon drained every run")
        })
    });

    assert_eq!(
        (
            saw_draining,
            &closed["result"]["judged"],
            exited,
            drained_cleanly,
            run_row(&env, "draining"),
        ),
        (
            true,
            &json!("done"),
            true,
            true,
            json!({ "lifecycle": "stopped", "stop_reason": { "kind": "drain" }, "epoch": 1 }),
        ),
        "closed={closed}"
    );
}
