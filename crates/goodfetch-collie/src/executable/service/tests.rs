//! What `daemon rotate-token` says when a Daemon is slow to stop, and how
//! Task Scheduler service removal drains an in-flight logon task before
//! unregistering it.
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "unit tests drive synchronous filesystem, clock, atomic, and thread setup"
)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::home::Home;
use goodfetch_engine::settings::SettingsFiles;
use goodfetch_engine::{Channel, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::{InstalledService, ServiceManager};

use super::super::daemon::Machine;
use super::super::daemon::tests::{SlowDaemon, assert_unconfirmed_stop};
use super::{remove_with, rotate_token};

/// A rotation whose service's Daemon is still stopping at the limit has
/// replaced the tokens already, so its failure says that and how to finish,
/// never to run the command again, which would replace them a second time.
#[test]
fn a_rotation_whose_daemon_is_slow_to_stop_says_that_the_tokens_are_replaced() {
    let slow = SlowDaemon {
        answers: Some(2),
        unpublishes: false,
        lets_go_after: Duration::from_secs(60),
    };

    let (rotation, lasted) = slow.during(|machine, stop| {
        let files = machine.files();
        let original = files.http_listener_token().unwrap();
        files
            .record_service(&InstalledService {
                manager: ServiceManager::Systemd,
                name: "goodfetch-2".to_owned(),
                socket: Some(files.socket()),
                executable: machine.executable.clone().unwrap(),
                files: Vec::new(),
            })
            .unwrap();
        let rotation = rotate_token(machine, stop);

        assert!(
            files.read_token().unwrap().is_some(),
            "missing persistent token"
        );
        let replaced = std::fs::read_to_string(files.http_listener_token_file()).unwrap();
        assert!(
            !replaced.is_empty() && replaced != original,
            "unchanged HTTP listener token"
        );
        rotation
    });

    let failure = rotation.expect_err("the rotation succeeded though the Daemon had not stopped");
    assert_eq!(lasted, Duration::from_secs(30));
    assert_unconfirmed_stop(
        failure,
        "The tokens are already replaced: do not run `daemon rotate-token` again. Let its Runs finish saving their Checkpoints, then check `daemon status`. Run `daemon stop` only if the old Daemon is still running. The next Daemon takes the new tokens.",
    );
}

/// Removing a Windows Task Scheduler service forgets `service.json` and drains
/// any logon task already holding `start_lock` BEFORE running `schtasks /End` /
/// `/Delete`, so `schtasks /End` cannot kill a logon task mid-`start_pick` and
/// leave a detached Daemon still booting after the lock drops.
#[test]
fn task_scheduler_remove_forgets_service_and_drains_start_lock_before_before_removal() {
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
    let executable = std::env::current_exe().unwrap();
    let machine = Machine::new(
        &identity,
        &home,
        &environment,
        Some(executable.clone()),
        Clock::system(),
        &settings,
    );
    let service = InstalledService {
        manager: ServiceManager::TaskScheduler,
        name: "goodfetch-2".to_owned(),
        socket: None,
        executable,
        files: Vec::new(),
    };
    let files = machine.files();
    files.record_service(&service).unwrap();

    let start_lock = files.start_lock().unwrap();
    let (forgotten_tx, forgotten_rx) = mpsc::channel::<()>();
    let (events_tx, events_rx) = mpsc::channel::<&'static str>();
    let lock_released = Arc::new(AtomicBool::new(false));
    let holder_tx = events_tx.clone();
    let holder_files = files.clone();
    let holder_released = Arc::clone(&lock_released);

    std::thread::scope(|scope| {
        scope.spawn(move || {
            forgotten_rx.recv_timeout(Duration::from_secs(5)).expect(
                "remove_with did not forget daemon-service.json before waiting on start_lock",
            );
            assert!(
                holder_files.service().unwrap().is_none(),
                "daemon-service.json must already be absent when draining start_lock"
            );
            holder_tx.send("start_lock_released").unwrap();
            holder_released.store(true, Ordering::Release);
            drop(start_lock);
        });

        remove_with(
            &machine,
            &service,
            false,
            || {
                assert!(
                    files.service().unwrap().is_none(),
                    "daemon-service.json must be removed before draining start_lock"
                );
                forgotten_tx.send(()).unwrap();
            },
            |commands| {
                if !commands.is_empty() {
                    assert!(
                        lock_released.load(Ordering::Acquire),
                        "start_lock must be drained before before_removal runs"
                    );
                    assert!(
                        files.service().unwrap().is_none(),
                        "daemon-service.json must be removed before before_removal runs"
                    );
                    assert_eq!(commands[0].program, "schtasks");
                    assert_eq!(commands[0].arguments[0], "/End");
                    events_tx.send("before_removal").unwrap();
                }
                Ok(())
            },
        )
        .unwrap_or_else(|failure| panic!("remove_with failed: {:?}", failure.into_error()));
    });

    drop(events_tx);
    let events: Vec<&str> = events_rx.into_iter().collect();
    assert_eq!(events, vec!["start_lock_released", "before_removal"]);
    assert!(files.service().unwrap().is_none());
}
