//! The start of the major's pick on the machine (ADR 0098), from
//! fabricated versions: the Products' own are `0.y` previews, which never
//! raise a store's lowest minor.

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
use goodfetch_protocol::daemon::{DaemonEndpoint, DaemonRuntimeFile, DaemonStopping, DaemonToken};
use goodfetch_protocol::formats::RUN_INDEX;
use rstest::rstest;
use serde_json::Value;

use super::{DaemonTarget, Machine, StopWait, StoppedDaemon};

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
    let machine = Machine {
        identity: &identity,
        home: &home,
        environment: &environment,
        executable: Some(std::env::current_exe().unwrap()),
        clock: Clock::system(),
        settings: &settings,
    };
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
    let on_foxhound = Machine {
        identity: &foxhound,
        home: &home,
        environment: &environment,
        executable: Some(foxhound_path),
        clock: Clock::system(),
        settings: &foxhound_settings,
    };
    let on_collie = Machine {
        identity: &collie,
        home: &home,
        environment: &environment,
        executable: Some(collie_path),
        clock: Clock::system(),
        settings: &collie_settings,
    };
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
    let machine = Machine {
        identity: &identity,
        home: &home,
        environment: &environment,
        executable: Some(std::env::current_exe().unwrap()),
        clock: Clock::system(),
        settings: &settings,
    };
    let files = DaemonFiles::of(&home, &identity.product_version);
    let start_lock = files.start_lock().unwrap();

    let (started_tx, started_rx) = mpsc::channel();
    let (result_tx, result_rx) = mpsc::channel();

    std::thread::scope(|scope| {
        scope.spawn(|| {
            started_tx.send(()).unwrap();
            let outcome = machine.stop();
            let _ = result_tx.send(outcome);
        });

        started_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));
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
    let machine = Machine {
        identity: &identity,
        home: &home,
        environment: &environment,
        executable: Some(std::env::current_exe().unwrap()),
        clock: Clock::system(),
        settings: &settings,
    };

    let stopped = machine
        .stop()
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
    let machine = Machine {
        identity: &identity,
        home: &home,
        environment: &environment,
        executable: Some(std::env::current_exe().unwrap()),
        clock: Clock::system(),
        settings: &settings,
    };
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
            .stop()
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
    let machine = Machine {
        identity: &identity,
        home: &home,
        environment: &environment,
        executable: Some(std::env::current_exe().unwrap()),
        clock: Clock::system(),
        settings: &settings,
    };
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
            .stop()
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
    let machine = Machine {
        identity: &identity,
        home: &home,
        environment: &environment,
        executable: Some(std::env::current_exe().unwrap()),
        clock: Clock::system(),
        settings: &settings,
    };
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
            let (old_stream, stop_request) = accept_stop_request(&old_listener);
            daemon_files.unpublish(pid).unwrap();
            drop(old_serving_lock);

            // Replacement holds `serving_lock` before publishing its runtime file.
            let new_listener = bind_loopback_listener();
            let new_serving_lock = daemon_files.serving_lock().unwrap();
            finish_stop_request(old_stream, &stop_request, None);

            std::thread::sleep(Duration::from_millis(40));
            daemon_files
                .publish(&DaemonRuntimeFile {
                    endpoint: DaemonEndpoint::Tcp(new_listener.local_addr().unwrap()),
                    token: DaemonToken::new("replacement-token"),
                    version: replacement_version,
                    pid,
                })
                .unwrap();
            drop(handover_start_lock);

            serve_one_stop(&new_listener, Some(5));
            daemon_files.unpublish(pid).unwrap();
            drop(new_serving_lock);
        });

        let stopped = machine
            .stop()
            .unwrap_or_else(|failure| panic!("Machine::stop failed: {:?}", failure.into_error()));
        assert_eq!(stopped, Some(DaemonStopping { live_runs: 5 }));
    });

    assert!(
        files.running().unwrap().is_none(),
        "replacement Daemon should be stopped before Machine::stop returns"
    );
}

/// How the wait for a Daemon asked to stop ends (`released`, `replaced` or
/// its failure's Error code), and how long it lasted on the Machine's
/// Clock, when that Daemon unpublishes itself and lets its serving lock go
/// `stops_after` being asked. The lock and the runtime file are real; the
/// Clock is paused, and the Daemon's stand-in is a task on its runtime, so
/// time moves only from one of the wait's looks to the next and no case
/// waits in real time.
fn stop_wait_on_a_daemon_that_stops_after(stops_after: Duration) -> (String, Duration) {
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
    let runtime = goodfetch_test_support::runtime();
    let _on_runtime = runtime.enter();
    let clock = Clock::paused(std::time::UNIX_EPOCH);
    let machine = Machine {
        identity: &identity,
        home: &home,
        environment: &environment,
        executable: Some(std::env::current_exe().unwrap()),
        clock,
        settings: &settings,
    };
    let files = DaemonFiles::of(&home, &identity.product_version);
    let serving_lock = files.serving_lock().unwrap();
    let asked = DaemonRuntimeFile {
        endpoint: DaemonEndpoint::Unix(folder.path().join("daemon.sock")),
        token: DaemonToken::new("asked-token"),
        version: identity.product_version.clone(),
        pid: std::process::id(),
    };
    files.publish(&asked).unwrap();
    let stopped = StoppedDaemon {
        target: DaemonTarget::Plain(asked.endpoint.clone()),
        token: asked.token.clone(),
        pid: Some(asked.pid),
    };
    let daemon_files = files.clone();
    runtime.spawn(async move {
        clock.sleep(stops_after).await;
        daemon_files.unpublish(asked.pid).unwrap();
        drop(serving_lock);
    });
    let asked_at = clock.now();

    let waited = machine.wait_for_stopped_daemon(&runtime, &stopped);

    let lasted = clock.now().duration_since(asked_at);
    let ended = match waited {
        Ok(StopWait::Released) => "released".to_owned(),
        Ok(StopWait::Replaced) => "replaced".to_owned(),
        Err(failure) => failure.into_error().data.code,
    };
    (ended, lasted)
}

/// A Daemon asked to stop that lets its serving lock go before the stop
/// deadline ends the wait as released, once the lock is free and short of
/// the deadline.
#[test]
fn stop_wait_ends_released_once_the_daemon_lets_its_serving_lock_go_before_the_stop_deadline() {
    let (ended, lasted) = stop_wait_on_a_daemon_that_stops_after(Duration::from_secs(15));

    assert_eq!(ended, "released");
    assert!(
        (Duration::from_secs(15)..Duration::from_secs(30)).contains(&lasted),
        "the wait lasted {lasted:?}"
    );
}

/// A Daemon asked to stop that still holds its serving lock when the stop
/// deadline passes fails the wait at the deadline, as a Daemon that cannot
/// be reached, instead of keeping its Client waiting. Its stand-in stops
/// after twice the deadline, so a wait that has no deadline ends late, as
/// released, and never hangs this test.
#[test]
fn stop_wait_fails_at_the_stop_deadline_while_the_daemon_holds_its_serving_lock() {
    let (ended, lasted) = stop_wait_on_a_daemon_that_stops_after(Duration::from_secs(60));

    assert_eq!(
        (ended.as_str(), lasted),
        ("daemon_unreachable", Duration::from_secs(30))
    );
}
