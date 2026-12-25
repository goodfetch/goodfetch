//! The engine's own socket folders: short Unix fallback under a deep
//! `TMPDIR`, and distinct process-scoped prefixes on Windows.

#[cfg(unix)]
use std::path::PathBuf;

use goodfetch_test_support::TestEnv;

use super::socket_folder_in;
#[cfg(unix)]
use crate::transport::{Network, listen_wakes};

/// A temporary folder whose path alone passes the OS's limit on a socket's
/// path once a folder and a socket are added below it.
#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "the test makes its temporary folder itself"
)]
fn long_temporary(env: &TestEnv) -> PathBuf {
    let temporary = env
        .folder()
        .join("a temporary folder as deep as a TMPDIR set by a build tool or a sandbox can be");
    std::fs::create_dir_all(&temporary).unwrap();
    temporary
}

/// The Daemon's socket, an Attached engine's private endpoint and the
/// Politeness file's wake endpoint each listen in a folder made under a
/// long temporary folder.
#[cfg(unix)]
#[test]
fn every_engine_socket_listens_in_a_folder_made_under_a_long_temporary_folder() {
    let env = TestEnv::new();
    let temporary = long_temporary(&env);

    let listened = goodfetch_test_support::runtime().block_on(async {
        let daemon = socket_folder_in(&temporary, "goodfetch-daemon-", "daemon.sock").unwrap();
        let engine = socket_folder_in(&temporary, "goodfetch-engine-", "engine.sock").unwrap();
        let wake = socket_folder_in(&temporary, "goodfetch-wake-", "wake.sock").unwrap();
        (
            Network::Os
                .listen(&daemon.path().join("daemon.sock"))
                .map(drop)
                .map_err(|error| error.to_string()),
            Network::Os
                .listen(&engine.path().join("engine.sock"))
                .map(drop)
                .map_err(|error| error.to_string()),
            listen_wakes(&wake.path().join("wake.sock"))
                .map(drop)
                .map_err(|error| error.to_string()),
        )
    });

    assert_eq!(listened, (Ok(()), Ok(()), Ok(())));
}

/// Successive socket folders created in the same temporary directory preserve
/// the caller's prefix, get case-insensitively distinct names, and on Windows
/// include the current process ID so parallel processes never collide.
#[test]
fn socket_folders_preserve_prefix_and_keep_case_insensitive_distinct_names() {
    let env = TestEnv::new();
    let first = socket_folder_in(env.folder(), "goodfetch-wake-", "wake.sock").unwrap();
    let second = socket_folder_in(env.folder(), "goodfetch-wake-", "wake.sock").unwrap();

    let first_name = first.path().file_name().unwrap().to_string_lossy();
    let second_name = second.path().file_name().unwrap().to_string_lossy();

    assert!(first_name.starts_with("goodfetch-wake-"), "{first_name}");
    assert!(second_name.starts_with("goodfetch-wake-"), "{second_name}");
    assert_ne!(
        first_name.to_ascii_lowercase(),
        second_name.to_ascii_lowercase()
    );
    #[cfg(not(unix))]
    {
        let pid_prefix = format!("goodfetch-wake-{}-", std::process::id());
        assert!(first_name.starts_with(&pid_prefix), "{first_name}");
        assert!(second_name.starts_with(&pid_prefix), "{second_name}");
    }
}
