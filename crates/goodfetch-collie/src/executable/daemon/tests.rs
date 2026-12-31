//! The start of the major's pick on the machine (ADR 0098), from
//! fabricated versions: the Products' own are `0.y` previews, which never
//! raise a store's lowest minor.
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests drive synchronous filesystem, SQLite, clock, and thread setup"
)]

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::files::DaemonFiles;
use goodfetch_engine::home::Home;
use goodfetch_engine::settings::SettingsFiles;
use goodfetch_engine::{Channel, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::{
    DaemonEndpoint, DaemonRuntimeFile, DaemonStopping, DaemonToken, InstalledService,
    ServiceManager,
};
use goodfetch_protocol::formats::RUN_INDEX;
use rstest::rstest;
use serde_json::Value;
use tokio_util::task::TaskTracker;

use super::stopping::{Stop, StoppedDaemon};
use super::{DaemonTarget, Failure, Machine};
use crate::discovery::{
    ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, TRANSIENT_READ_RETRIES,
    is_transient_windows_read_error, read_with_retry_policy,
};

/// Raises the lowest minor the Run index of the major of `version` in
/// `home` records to `lowest_minor`, as a newer engine that a program links
/// would.
fn raise_the_run_index(home: &Home, version: &ProductVersion, lowest_minor: u16) {
    std::fs::create_dir_all(home.per_major(version)).unwrap();
    let connection = rusqlite::Connection::open(home.run_index(version)).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE format (
                name TEXT NOT NULL PRIMARY KEY,
                version TEXT NOT NULL,
                lowest_minor INTEGER NOT NULL DEFAULT 0
            ) STRICT",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO format (name, version, lowest_minor) VALUES (?1, ?2, ?3)",
            (RUN_INDEX.name, "1.1", i64::from(lowest_minor)),
        )
        .unwrap();
}

/// With no installed executable able to be the pick, since a program that
/// links a newer engine raised the Run index's lowest minor past every
/// one, the start fails with the version refusal naming the version to
/// install, which exits its Error code's row, not the plain failure of a
/// Daemon that cannot be reached.
///
/// Covers: `story:3-144`, `error:format_version_unsupported`
#[test]
fn a_start_with_no_executable_able_to_be_the_pick_fails_with_the_version_refusal() {
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().to_owned());
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("2.6.0").unwrap(),
        channel: Channel::CratesIo,
    };
    raise_the_run_index(&home, &identity.product_version, 7);
    let settings =
        SettingsFiles::of(&home, &identity.product_version).machine_settings(Product::Collie);
    let environment = BTreeMap::new();
    let machine = Machine::new(
        &identity,
        &home,
        &environment,
        Some(std::env::current_exe().unwrap()),
        Clock::system(),
        &settings,
    );
    machine.record();

    let failure = machine
        .start_pick(false)
        .expect_err("a Daemon started though no executable can be the pick");
    let exit = failure.report();
    let error = failure.into_error();

    assert_eq!(
        (
            error.data.code.as_str(),
            error.data.details["fix"].as_str(),
            exit,
        ),
        (
            "format_version_unsupported",
            Some("Install Goodfetch 2.7 or newer, then try again."),
            std::process::ExitCode::from(8),
        ),
        "{}",
        error.message
    );
}

/// An executable of `product` at `version`, at a path of its own in
/// `folder`.
fn installed(folder: &Path, product: Product, version: &str) -> (Identity, PathBuf) {
    let path = folder.join(format!("{}-{version}", product.executable_name()));
    std::fs::write(&path, version).unwrap();
    let identity = Identity {
        product,
        product_version: ProductVersion::parse(version).unwrap(),
        channel: Channel::CratesIo,
    };
    (identity, path)
}

/// After a newer Collie raises the Run index's lowest minor past an older
/// Foxhound, both installed in one Goodfetch home, the pick the Foxhound
/// executable reads is that Collie, which its Daemon, no longer the pick,
/// starts once it hands over; unraised, Foxhound stays the pick (ADR
/// 0098). The pick of `TESTING.md`'s case of a newer Collie and an older
/// Foxhound, from fabricated versions; the handover itself is
/// `goodfetch-engine`'s locked-out Daemon tests'.
///
/// Covers: `story:3-144`
#[rstest]
#[case::unraised(None, (Product::Foxhound, "1.4.0"))]
#[case::raised_past_foxhound(Some(5), (Product::Collie, "1.5.0"))]
fn a_newer_collie_raising_the_run_index_past_an_older_foxhound_becomes_the_pick(
    #[case] lowest_minor: Option<u16>,
    #[case] expected: (Product, &str),
) {
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().join("home"));
    let environment = BTreeMap::new();
    let (foxhound, foxhound_path) = installed(folder.path(), Product::Foxhound, "1.4.0");
    let (collie, collie_path) = installed(folder.path(), Product::Collie, "1.5.0");
    let foxhound_settings =
        SettingsFiles::of(&home, &foxhound.product_version).machine_settings(Product::Foxhound);
    let collie_settings =
        SettingsFiles::of(&home, &collie.product_version).machine_settings(Product::Collie);
    let on_foxhound = Machine::new(
        &foxhound,
        &home,
        &environment,
        Some(foxhound_path),
        Clock::system(),
        &foxhound_settings,
    );
    let on_collie = Machine::new(
        &collie,
        &home,
        &environment,
        Some(collie_path),
        Clock::system(),
        &collie_settings,
    );
    on_foxhound.record();
    on_collie.record();
    if let Some(lowest_minor) = lowest_minor {
        raise_the_run_index(&home, &collie.product_version, lowest_minor);
    }

    let picked = on_foxhound
        .pick()
        .expect("an installed executable can be the pick");

    let version = picked.product_version.to_string();
    assert_eq!((picked.product, version.as_str()), expected);
}

/// While a handover or start holds the start lock with no runtime file
/// published yet, `Machine::stop` waits for the start lock to clear and
/// stops the newly published Daemon instead of returning `Ok(None)`.
#[expect(
    clippy::disallowed_types,
    reason = "unit test binds a loopback listener to stand in for a newly published Daemon without spawning a subprocess"
)]
#[test]
fn stop_waits_across_start_lock_and_stops_newly_published_daemon() {
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().to_owned());
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("2.6.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let settings =
        SettingsFiles::of(&home, &identity.product_version).machine_settings(Product::Collie);
    let environment = BTreeMap::new();
    let machine = Machine::new(
        &identity,
        &home,
        &environment,
        Some(std::env::current_exe().unwrap()),
        Clock::system(),
        &settings,
    );
    let files = DaemonFiles::of(&home, &identity.product_version);
    let start_lock = files.start_lock().unwrap();

    let (waiting_tx, waiting_rx) = mpsc::channel();
    let (result_tx, result_rx) = mpsc::channel();

    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut notified = false;
            let outcome = machine.stop_with(Stop::request(&super::runtime()), || {
                if !notified {
                    notified = true;
                    waiting_tx.send(()).unwrap();
                }
            });
            let _ = result_tx.send(outcome);
        });

        waiting_rx.recv_timeout(Duration::from_secs(5)).expect(
            "Machine::stop should reach wait_for_handover_replacement while start_lock is held",
        );
        if let Ok(early) = result_rx.try_recv() {
            panic!(
                "Machine::stop returned early while start_lock was held: {:?}",
                early.map_err(super::Failure::into_error)
            );
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let serving_lock = files.serving_lock().unwrap();
        let pid = std::process::id();
        files
            .publish(&DaemonRuntimeFile {
                endpoint: DaemonEndpoint::Tcp(addr),
                token: DaemonToken::new("handover-token"),
                version: identity.product_version.clone(),
                pid,
            })
            .unwrap();

        let daemon_files = files.clone();
        scope.spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let hello: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(hello["method"], "hello");
            writeln!(
                stream,
                r#"{{"jsonrpc":"2.0","id":{},"result":{{}}}}"#,
                hello["id"]
            )
            .unwrap();
            stream.flush().unwrap();

            line.clear();
            reader.read_line(&mut line).unwrap();
            let stop: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(stop["method"], "daemon.stop");
            writeln!(
                stream,
                r#"{{"jsonrpc":"2.0","id":{},"result":{{"live_runs":2}}}}"#,
                stop["id"]
            )
            .unwrap();
            stream.flush().unwrap();

            drop(reader);
            drop(stream);
            daemon_files.unpublish(pid).unwrap();
            drop(serving_lock);
        });

        drop(start_lock);

        let stopped = result_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Machine::stop should finish after the newly published Daemon stops")
            .unwrap_or_else(|failure| panic!("Machine::stop failed: {:?}", failure.into_error()));
        assert_eq!(stopped, Some(DaemonStopping { live_runs: 2 }));
    });

    assert!(
        files.running().unwrap().is_none(),
        "Daemon runtime file should be gone after Machine::stop returns"
    );
}

/// Stopping when no Daemon has ever run in `home` returns `Ok(None)` without
/// creating the per-major folder or `daemon-start.lock`.
#[test]
fn stop_on_empty_home_returns_none_without_creating_start_lock() {
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().to_owned());
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("2.6.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let settings =
        SettingsFiles::of(&home, &identity.product_version).machine_settings(Product::Collie);
    let environment = BTreeMap::new();
    let machine = Machine::new(
        &identity,
        &home,
        &environment,
        Some(std::env::current_exe().unwrap()),
        Clock::system(),
        &settings,
    );

    let stopped = machine
        .stop(Stop::request(&super::runtime()))
        .unwrap_or_else(|failure| panic!("Machine::stop failed: {:?}", failure.into_error()));
    assert_eq!(stopped, None);
    assert!(
        !home.per_major(&identity.product_version).exists(),
        "Machine::stop must not create per-major folder or daemon-start.lock on an empty home"
    );
}

/// Accepts one JSON-RPC client (`hello` then `daemon.stop`) on `listener`
/// and returns its stream and `daemon.stop` request before replying or closing.
#[expect(
    clippy::disallowed_types,
    reason = "unit test stands in for a loopback Daemon without spawning a subprocess"
)]
fn accept_stop_request(listener: &std::net::TcpListener) -> (std::net::TcpStream, Value) {
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());

    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let hello: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(hello["method"], "hello");
    writeln!(
        stream,
        r#"{{"jsonrpc":"2.0","id":{},"result":{{}}}}"#,
        hello["id"]
    )
    .unwrap();
    stream.flush().unwrap();

    line.clear();
    reader.read_line(&mut line).unwrap();
    let stop: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(stop["method"], "daemon.stop");
    (stream, stop)
}

/// Finishes a `daemon.stop` request by replying with `live_runs` or dropping
/// the socket without replying.
#[expect(
    clippy::disallowed_types,
    reason = "unit test stands in for a loopback Daemon without spawning a subprocess"
)]
fn finish_stop_request(
    mut stream: std::net::TcpStream,
    stop: &Value,
    reply_live_runs: Option<u64>,
) {
    if let Some(live_runs) = reply_live_runs {
        writeln!(
            stream,
            r#"{{"jsonrpc":"2.0","id":{},"result":{{"live_runs":{live_runs}}}}}"#,
            stop["id"]
        )
        .unwrap();
        stream.flush().unwrap();
    }
}

/// Serves one JSON-RPC client (`hello` then `daemon.stop`) on `listener`,
/// either replying with `live_runs` or dropping the socket before replying.
#[expect(
    clippy::disallowed_types,
    reason = "unit test stands in for a loopback Daemon without spawning a subprocess"
)]
fn serve_one_stop(listener: &std::net::TcpListener, reply_live_runs: Option<u64>) {
    let (stream, stop) = accept_stop_request(listener);
    finish_stop_request(stream, &stop, reply_live_runs);
}

#[expect(
    clippy::disallowed_types,
    reason = "unit test stands in for a loopback Daemon without spawning a subprocess"
)]
fn bind_loopback_listener() -> std::net::TcpListener {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap()
}

/// When `Machine::stop` connects to a Daemon that already committed to a
/// handover, either getting a `live_runs: 0` reply or a dropped connection
/// before reply, `Machine::stop` waits across `serving_lock` and `start_lock`
/// and stops the replacement Daemon instead of leaving it running.
#[rstest]
#[case::after_stop_reply(Some(0))]
#[case::after_connection_lost(None)]
fn stop_retries_when_handover_replacement_publishes(#[case] old_reply: Option<u64>) {
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().to_owned());
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("2.6.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let settings =
        SettingsFiles::of(&home, &identity.product_version).machine_settings(Product::Collie);
    let environment = BTreeMap::new();
    let machine = Machine::new(
        &identity,
        &home,
        &environment,
        Some(std::env::current_exe().unwrap()),
        Clock::system(),
        &settings,
    );
    let files = DaemonFiles::of(&home, &identity.product_version);
    let pid = std::process::id();

    let old_listener = bind_loopback_listener();
    let old_serving_lock = files.serving_lock().unwrap();
    // Handover already holds `start_lock` while still holding `serving_lock`.
    let handover_start_lock = files.start_lock().unwrap();
    files
        .publish(&DaemonRuntimeFile {
            endpoint: DaemonEndpoint::Tcp(old_listener.local_addr().unwrap()),
            token: DaemonToken::new("old-token"),
            version: identity.product_version.clone(),
            pid,
        })
        .unwrap();

    let daemon_files = files.clone();
    let replacement_version = identity.product_version.clone();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            serve_one_stop(&old_listener, old_reply);
            daemon_files.unpublish(pid).unwrap();
            // Mirror `launched.rs`: drop `serving_lock` before starting and
            // publishing the replacement under `start_lock`.
            drop(old_serving_lock);

            let new_listener = bind_loopback_listener();
            let new_serving_lock = daemon_files.serving_lock().unwrap();
            daemon_files
                .publish(&DaemonRuntimeFile {
                    endpoint: DaemonEndpoint::Tcp(new_listener.local_addr().unwrap()),
                    token: DaemonToken::new("replacement-token"),
                    version: replacement_version,
                    pid,
                })
                .unwrap();
            drop(handover_start_lock);

            serve_one_stop(&new_listener, Some(3));
            daemon_files.unpublish(pid).unwrap();
            drop(new_serving_lock);
        });

        let stopped = machine
            .stop(Stop::request(&super::runtime()))
            .unwrap_or_else(|failure| panic!("Machine::stop failed: {:?}", failure.into_error()));
        assert_eq!(stopped, Some(DaemonStopping { live_runs: 3 }));
    });

    assert!(
        files.running().unwrap().is_none(),
        "replacement Daemon should be stopped before Machine::stop returns"
    );
}

/// Deterministic fast-handover ordering: the replacement Daemon already holds
/// `serving_lock`, has published its new runtime file, and `start_lock` has
/// dropped *before* `Machine::stop` finishes receiving the old Daemon's reply
/// or `connection_lost`. `Machine::stop` must detect the replacement instead
/// of deadlocking on the replacement's `serving_lock`.
#[rstest]
#[case::after_stop_reply(Some(0))]
#[case::after_connection_lost(None)]
fn stop_does_not_deadlock_when_replacement_already_holds_serving_lock(
    #[case] old_reply: Option<u64>,
) {
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().to_owned());
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("2.6.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let settings =
        SettingsFiles::of(&home, &identity.product_version).machine_settings(Product::Collie);
    let environment = BTreeMap::new();
    let machine = Machine::new(
        &identity,
        &home,
        &environment,
        Some(std::env::current_exe().unwrap()),
        Clock::system(),
        &settings,
    );
    let files = DaemonFiles::of(&home, &identity.product_version);
    let pid = std::process::id();

    let old_listener = bind_loopback_listener();
    let old_serving_lock = files.serving_lock().unwrap();
    let handover_start_lock = files.start_lock().unwrap();
    files
        .publish(&DaemonRuntimeFile {
            endpoint: DaemonEndpoint::Tcp(old_listener.local_addr().unwrap()),
            token: DaemonToken::new("old-token"),
            version: identity.product_version.clone(),
            pid,
        })
        .unwrap();

    let daemon_files = files.clone();
    let replacement_version = identity.product_version.clone();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            // Hold `Machine::stop` inside its `daemon.stop` RPC until the
            // replacement has already taken `serving_lock` and published.
            let (old_stream, stop_request) = accept_stop_request(&old_listener);
            daemon_files.unpublish(pid).unwrap();
            drop(old_serving_lock);

            let new_listener = bind_loopback_listener();
            let new_serving_lock = daemon_files.serving_lock().unwrap();
            daemon_files
                .publish(&DaemonRuntimeFile {
                    endpoint: DaemonEndpoint::Tcp(new_listener.local_addr().unwrap()),
                    token: DaemonToken::new("replacement-token"),
                    version: replacement_version,
                    pid,
                })
                .unwrap();
            drop(handover_start_lock);

            finish_stop_request(old_stream, &stop_request, old_reply);

            serve_one_stop(&new_listener, Some(4));
            daemon_files.unpublish(pid).unwrap();
            drop(new_serving_lock);
        });

        let stopped = machine
            .stop(Stop::request(&super::runtime()))
            .unwrap_or_else(|failure| panic!("Machine::stop failed: {:?}", failure.into_error()));
        assert_eq!(stopped, Some(DaemonStopping { live_runs: 4 }));
    });

    assert!(
        files.running().unwrap().is_none(),
        "replacement Daemon should be stopped before Machine::stop returns"
    );
}

/// When a replacement Daemon acquires `serving_lock` mid-handover before
/// publishing its runtime file (so `serving_lock` is held while `running()` is
/// `None`), `Machine::stop` keeps waiting until the replacement publishes and
/// then stops it instead of returning early or deadlocking.
#[test]
fn stop_waits_when_replacement_holds_serving_lock_before_publishing() {
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().to_owned());
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("2.6.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let settings =
        SettingsFiles::of(&home, &identity.product_version).machine_settings(Product::Collie);
    let environment = BTreeMap::new();
    let waiting = goodfetch_test_support::runtime();
    let clock = waiting.block_on(async { Clock::paused(std::time::UNIX_EPOCH) });
    let machine = Machine::new(
        &identity,
        &home,
        &environment,
        Some(std::env::current_exe().unwrap()),
        clock,
        &settings,
    );
    let files = DaemonFiles::of(&home, &identity.product_version);
    let pid = std::process::id();

    let old_listener = bind_loopback_listener();
    let old_serving_lock = files.serving_lock().unwrap();
    let handover_start_lock = files.start_lock().unwrap();
    files
        .publish(&DaemonRuntimeFile {
            endpoint: DaemonEndpoint::Tcp(old_listener.local_addr().unwrap()),
            token: DaemonToken::new("old-token"),
            version: identity.product_version.clone(),
            pid,
        })
        .unwrap();

    let daemon_files = files.clone();
    let replacement_version = identity.product_version.clone();
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();
    let (published_tx, published_rx) = mpsc::channel::<()>();
    let new_listener = bind_loopback_listener();
    let new_addr = new_listener.local_addr().unwrap();
    let publish_files = files.clone();
    let publish_tasks = TaskTracker::new();
    let publish_task = publish_tasks.spawn_on(
        async move {
            let _ = closed_rx.await;
            // Advance virtual time across multiple STOP_POLL ticks while
            // `serving_lock` is held and no runtime file is published yet.
            clock.sleep(Duration::from_millis(40)).await;
            publish_files
                .publish(&DaemonRuntimeFile {
                    endpoint: DaemonEndpoint::Tcp(new_addr),
                    token: DaemonToken::new("replacement-token"),
                    version: replacement_version,
                    pid,
                })
                .unwrap();
            drop(handover_start_lock);
            let _ = published_tx.send(());
        },
        waiting.handle(),
    );
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let (old_stream, stop_request) = accept_stop_request(&old_listener);
            daemon_files.unpublish(pid).unwrap();
            drop(old_serving_lock);

            // Replacement holds `serving_lock` before publishing its runtime file.
            let new_serving_lock = daemon_files.serving_lock().unwrap();
            finish_stop_request(old_stream, &stop_request, None);
            let _ = closed_tx.send(());

            published_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("paused-clock task should publish replacement runtime file");
            serve_one_stop(&new_listener, Some(5));
            daemon_files.unpublish(pid).unwrap();
            drop(new_serving_lock);
        });

        let stopped = machine
            .stop(Stop::request(&waiting))
            .unwrap_or_else(|failure| panic!("Machine::stop failed: {:?}", failure.into_error()));
        assert_eq!(stopped, Some(DaemonStopping { live_runs: 5 }));
    });
    waiting.block_on(publish_task).unwrap();

    assert!(
        files.running().unwrap().is_none(),
        "replacement Daemon should be stopped before Machine::stop returns"
    );
}

/// A Daemon of major 2 after its Connection closed. The paused runtime
/// advances between synchronous probes of the real serving lock.
#[derive(Clone, Copy)]
pub(in crate::executable) struct SlowDaemon {
    /// The live Runs it answers `daemon.stop` with; `None` closes the
    /// Connection instead.
    pub(in crate::executable) answers: Option<u32>,
    /// Whether its runtime file goes as it answers while the serving lock
    /// stays held, as when a replacement took the lock and has published
    /// nothing yet.
    pub(in crate::executable) unpublishes: bool,
    /// How long the stop waits before the serving lock is free.
    pub(in crate::executable) lets_go_after: Duration,
}

impl SlowDaemon {
    /// Runs `command` on the Machine of this Daemon's home, with the
    /// runtime its Clock waits on, and answers what it returned and how long
    /// it waited on that Clock.
    pub(in crate::executable) fn during<R>(
        self,
        command: impl FnOnce(&Machine<'_>, Stop<'_>) -> R,
    ) -> (R, Duration) {
        let env = goodfetch_test_support::TestEnv::new();
        let home = Home::new(env.home().to_owned());
        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("2.6.0").unwrap(),
            channel: Channel::CratesIo,
        };
        let settings =
            SettingsFiles::of(&home, &identity.product_version).machine_settings(Product::Collie);
        let environment = BTreeMap::new();
        let waiting = goodfetch_test_support::runtime();
        let clock = waiting.block_on(async { Clock::paused(std::time::UNIX_EPOCH) });
        let machine = Machine::new(
            &identity,
            &home,
            &environment,
            Some(std::env::current_exe().unwrap()),
            clock,
            &settings,
        );
        let files = machine.files();
        let serving_lock = files.serving_lock().unwrap();
        let running = DaemonRuntimeFile {
            endpoint: DaemonEndpoint::Unix(files.socket()),
            token: DaemonToken::new("slow-token"),
            version: identity.product_version.clone(),
            pid: std::process::id(),
        };
        files.publish(&running).unwrap();
        if self.unpublishes {
            files.unpublish(running.pid).unwrap();
        }
        let stopped = StoppedDaemon::new(
            DaemonTarget::Plain(running.endpoint),
            running.token,
            Some(running.pid),
        );
        let reply = self
            .answers
            .map(|live_runs| DaemonStopping { live_runs })
            .ok_or_else(|| Failure::Refused {
                error: super::connection_lost_at(&stopped.target, "daemon.stop"),
                operation: Some("daemon.stop".to_owned()),
            });
        let stop = Stop::after_response(&waiting, stopped, reply)
            .unwrap_or_else(|failure| panic!("unexpected failure: {:?}", failure.into_error()));
        let asked_at = waiting.block_on(async { clock.now() });
        let tasks = TaskTracker::new();
        let release = tasks.spawn_on(
            async move {
                clock.sleep(self.lets_go_after).await;
                drop(serving_lock);
            },
            waiting.handle(),
        );

        let returned = command(&machine, stop);
        let waited = waiting.block_on(async { clock.now().duration_since(asked_at) });
        waiting.block_on(release).unwrap();
        (returned, waited)
    }
}

/// A stop whose Daemon lets its serving lock go within the limit succeeds
/// as soon as the lock is free, with what that Daemon answered.
#[test]
fn a_stop_succeeds_once_a_slow_daemon_lets_its_serving_lock_go() {
    let slow = SlowDaemon {
        answers: Some(2),
        unpublishes: true,
        lets_go_after: Duration::from_secs(15),
    };

    let (stopped, lasted) =
        slow.during(|machine, stop| machine.stop(stop).map_err(super::Failure::into_error));

    assert_eq!(stopped, Ok(Some(DaemonStopping { live_runs: 2 })));
    assert!(
        (Duration::from_secs(15)..Duration::from_secs(30)).contains(&lasted),
        "the stop waited {lasted:?}"
    );
}

/// A stop whose serving lock is still held after 30 seconds is
/// unconfirmed. Its failure says what is known: whether the
/// Daemon accepted the stop, its process only while the runtime file still
/// names it, and that ending that process can cost its Runs' Checkpoints.
/// Each Daemon lets go after twice the limit, so a stop without one ends
/// late and never hangs this test.
///
/// Covers: `error:daemon_stop_unconfirmed`
#[rstest]
#[case::its_runs_are_still_ending(
    Some(2),
    false,
    true,
    Some(std::process::id()),
    "Let its Runs finish saving their Checkpoints, then check `daemon status`. End its process only if it never stops: Checkpoints it has not saved are lost."
)]
#[case::it_never_answered(
    None,
    false,
    false,
    Some(std::process::id()),
    "Let its Runs finish saving their Checkpoints, then check `daemon status`. End its process only if it never stops: Checkpoints it has not saved are lost."
)]
#[case::a_replacement_holds_the_lock(
    Some(0),
    true,
    true,
    None,
    "Check `daemon status` before deciding whether to stop a replacement."
)]
fn a_stop_still_waiting_after_its_limit_says_what_holds_it(
    #[case] answers: Option<u32>,
    #[case] unpublishes: bool,
    #[case] expected_acceptance: bool,
    #[case] expected_pid: Option<u32>,
    #[case] fix: &str,
) {
    let slow = SlowDaemon {
        answers,
        unpublishes,
        lets_go_after: Duration::from_secs(60),
    };

    let (failure, lasted) = slow.during(|machine, stop| {
        machine
            .stop(stop)
            .expect_err("the stop succeeded though the serving lock was still held")
    });

    let Failure::StopTimedOut {
        ref major,
        accepted,
        pid,
    } = failure
    else {
        panic!("unexpected failure: {:?}", failure.into_error());
    };
    assert_eq!(lasted, Duration::from_secs(30));
    assert_eq!(major, "2");
    assert_eq!(accepted, expected_acceptance);
    assert_eq!(pid, expected_pid);
    assert_unconfirmed_stop(failure, fix);
}

/// A failed restart can say only what it started. A handover may already
/// be starting another Daemon under the same serving lock.
#[rstest]
#[case::its_runs_are_still_ending(
    2,
    false,
    "This restart started no Daemon. Let its Runs finish saving their Checkpoints, then check `daemon status`. End its process only if it never stops: Checkpoints it has not saved are lost."
)]
#[case::a_replacement_may_be_starting(
    0,
    true,
    "This restart started no Daemon. Check `daemon status` before deciding whether to stop a replacement."
)]
fn a_restart_whose_daemon_is_slow_to_stop_says_that_it_started_none(
    #[case] live_runs: u32,
    #[case] unpublishes: bool,
    #[case] fix: &str,
) {
    let slow = SlowDaemon {
        answers: Some(live_runs),
        unpublishes,
        lets_go_after: Duration::from_secs(60),
    };

    let (restarted, lasted) = slow.during(|machine, stop| super::restart(machine, stop, false));

    let failure = restarted
        .map(|(started, _)| started)
        .expect_err("the restart succeeded though the old Daemon had not stopped");
    assert_eq!(lasted, Duration::from_secs(30));
    assert_unconfirmed_stop(failure, fix);
}

#[track_caller]
pub(in crate::executable) fn assert_unconfirmed_stop(failure: Failure, fix: &str) {
    let (failed, exit) = failure.command_failed();
    let printed = serde_json::to_value(failed).unwrap();
    assert_eq!(exit, std::process::ExitCode::from(8));
    assert_eq!(printed["error"]["operation"], "daemon.stop");
    assert_eq!(printed["error"]["code"], "daemon_stop_unconfirmed");
    assert_eq!(printed["error"]["group"], "unavailable");
    assert_eq!(printed["error"]["retryable"], false);
    assert_eq!(printed["error"]["fix"], fix);
}

#[test]
fn transient_windows_read_retry_recovers_after_access_denied_and_sharing_violation() {
    let mut attempts = 0;
    let mut sleeps = 0;
    let outcome = read_with_retry_policy(
        || {
            attempts += 1;
            match attempts {
                1 => Err(std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED)),
                2 => Err(std::io::Error::from_raw_os_error(ERROR_SHARING_VIOLATION)),
                _ => Ok("runtime-file"),
            }
        },
        is_transient_windows_read_error,
        TRANSIENT_READ_RETRIES,
        |_| sleeps += 1,
    );

    assert_eq!(outcome.unwrap(), "runtime-file");
    assert_eq!((attempts, sleeps), (3, 2));
}

#[test]
fn transient_windows_read_retry_fails_fast_on_invalid_data() {
    let mut attempts = 0;
    let mut sleeps = 0;
    let error = read_with_retry_policy(
        || -> std::io::Result<()> {
            attempts += 1;
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "corrupt runtime file",
            ))
        },
        is_transient_windows_read_error,
        TRANSIENT_READ_RETRIES,
        |_| sleeps += 1,
    )
    .unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!((attempts, sleeps), (1, 0));
}

#[test]
fn transient_windows_read_retry_stops_after_bounded_retries() {
    let mut attempts = 0;
    let mut sleeps = 0;
    let error = read_with_retry_policy(
        || -> std::io::Result<()> {
            attempts += 1;
            Err(std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED))
        },
        is_transient_windows_read_error,
        TRANSIENT_READ_RETRIES,
        |_| sleeps += 1,
    )
    .unwrap_err();

    assert_eq!(error.raw_os_error(), Some(ERROR_ACCESS_DENIED));
    assert_eq!(
        (attempts, sleeps),
        (TRANSIENT_READ_RETRIES + 1, TRANSIENT_READ_RETRIES)
    );
}

#[test]
fn logon_task_exits_without_starting_pick_once_service_record_is_removed() {
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().to_owned());
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("2.6.0").unwrap(),
        channel: Channel::CratesIo,
    };
    raise_the_run_index(&home, &identity.product_version, 7);
    let settings =
        SettingsFiles::of(&home, &identity.product_version).machine_settings(Product::Collie);
    let environment = BTreeMap::new();
    let executable = std::env::current_exe().unwrap();
    let machine = Machine::new(
        &identity,
        &home,
        &environment,
        Some(executable.clone()),
        Clock::system(),
        &settings,
    );
    machine.record();

    // Without a service record (`daemon uninstall` already removed `service.json`),
    // the logon task exits cleanly instead of invoking `start_pick(true)`.
    assert_eq!(
        super::launched::start_pick_for_logon_task(&machine),
        std::process::ExitCode::SUCCESS
    );

    // With a service record present, it proceeds to `start_pick(true)` (which
    // refuses here with exit 8 because of the raised Run index).
    machine
        .files()
        .record_service(&InstalledService {
            manager: ServiceManager::TaskScheduler,
            name: "goodfetch-2".to_owned(),
            socket: None,
            executable,
            files: Vec::new(),
        })
        .unwrap();
    assert_eq!(
        super::launched::start_pick_for_logon_task(&machine),
        std::process::ExitCode::from(8)
    );
}
