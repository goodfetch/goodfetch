//! The start of the major's pick on the machine (ADR 0098), from
//! fabricated versions: the Products' own are `0.y` previews, which never
//! raise a store's lowest minor.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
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
use goodfetch_protocol::daemon::{DaemonEndpoint, DaemonRuntimeFile, DaemonStopping, DaemonToken};
use goodfetch_protocol::formats::RUN_INDEX;
use rstest::rstest;
use serde_json::Value;

use super::Machine;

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
/// Covers: story:3-144, error:format_version_unsupported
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
/// Covers: story:3-144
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
