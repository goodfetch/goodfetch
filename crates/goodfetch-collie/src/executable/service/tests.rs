//! What `daemon rotate-token` says when a Daemon is slow to stop.

use std::time::Duration;

use goodfetch_protocol::daemon::{InstalledService, ServiceManager};

use super::super::daemon::tests::SlowDaemon;
use super::{Failure, rotate_token};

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

    let (rotation, lasted) = slow.during(|machine, waiting| {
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
        let rotation = rotate_token(machine, waiting);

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

    let error = rotation
        .map_err(Failure::into_error)
        .expect_err("the rotation succeeded though the Daemon had not stopped");
    assert_eq!(lasted, Duration::from_secs(30));
    assert_eq!(
        (error.data.code.as_str(), error.data.details["fix"].as_str()),
        (
            "daemon_unreachable",
            Some(
                "The tokens are already replaced: do not run `daemon rotate-token` again. Let its Runs finish saving their Checkpoints, then run `daemon stop`. The next Daemon takes the new tokens."
            ),
        )
    );
}
