//! The Politeness file's wake endpoints, two engines' on one host.

use super::{listen_wakes, wake};
use crate::transport::socket_folder;

/// Two engines on one host, each with its wake endpoint in a folder of its
/// own, both listen and are each woken through their own: on Windows too,
/// where a named pipe's name is global to the host.
#[test]
fn each_of_two_wake_endpoints_on_one_host_receives_the_wakes_sent_to_it() {
    let received = goodfetch_test_support::real_time_runtime().block_on(async {
        let first_folder = socket_folder("goodfetch-wake-", "wake.sock").unwrap();
        let second_folder = socket_folder("goodfetch-wake-", "wake.sock").unwrap();
        let (mut first, first_endpoint) =
            listen_wakes(&first_folder.path().join("wake.sock")).unwrap();
        let (mut second, second_endpoint) =
            listen_wakes(&second_folder.path().join("wake.sock")).unwrap();

        let (to_first, to_second, ()) = tokio::join!(first.accept(), second.accept(), async {
            wake(&second_endpoint, b"to the second").await.unwrap();
            wake(&first_endpoint, b"to the first").await.unwrap();
        });
        (to_first.unwrap(), to_second.unwrap())
    });

    assert_eq!(
        received,
        (b"to the first".to_vec(), b"to the second".to_vec())
    );
}

/// Wake listeners opened from distinct paths whose parent directories share
/// the same leaf name (or differ only in ASCII case, as happens across
/// isolated `TEMP` directories or dropped folders on Windows' case-insensitive
/// `\\.\pipe\` namespace) never collide and each delivers multiple sequential
/// wakes to its own listener.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "creates test subdirectories outside any async worker"
)]
fn wake_endpoints_with_matching_or_case_folded_folder_names_do_not_collide() {
    let root = socket_folder("gf-wk-", "a/wake-Aa/w.s").unwrap();
    let first_dir = root.path().join("a").join("wake-Aa");
    let second_dir = root.path().join("b").join("wake-Aa");
    let third_dir = root.path().join("c").join("wake-aa");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::create_dir_all(&second_dir).unwrap();
    std::fs::create_dir_all(&third_dir).unwrap();

    let received = goodfetch_test_support::real_time_runtime().block_on(async {
        let (mut first, first_endpoint) = listen_wakes(&first_dir.join("w.s")).unwrap();
        let (mut second, second_endpoint) = listen_wakes(&second_dir.join("w.s")).unwrap();
        let (mut third, third_endpoint) = listen_wakes(&third_dir.join("w.s")).unwrap();

        assert_ne!(
            first_endpoint.to_ascii_lowercase(),
            second_endpoint.to_ascii_lowercase()
        );
        assert_ne!(
            first_endpoint.to_ascii_lowercase(),
            third_endpoint.to_ascii_lowercase()
        );
        assert_ne!(
            second_endpoint.to_ascii_lowercase(),
            third_endpoint.to_ascii_lowercase()
        );

        let (first_msgs, second_msgs, third_msgs, ()) = tokio::join!(
            async {
                let a = first.accept().await.unwrap();
                let b = first.accept().await.unwrap();
                (a, b)
            },
            async { second.accept().await.unwrap() },
            async { third.accept().await.unwrap() },
            async {
                wake(&third_endpoint, b"third-1").await.unwrap();
                wake(&first_endpoint, b"first-1").await.unwrap();
                wake(&second_endpoint, b"second-1").await.unwrap();
                wake(&first_endpoint, b"first-2").await.unwrap();
            }
        );
        (first_msgs, second_msgs, third_msgs)
    });

    assert_eq!(
        received,
        (
            (b"first-1".to_vec(), b"first-2".to_vec()),
            b"second-1".to_vec(),
            b"third-1".to_vec(),
        )
    );
}

/// On Windows, two listeners opened for the exact same `place` path each
/// receive a distinct lowercase `\\.\pipe\goodfetch-wake-<pid>-...` name,
/// hold `first_pipe_instance(true)` exclusively, and refuse read-only clients
/// (so non-owners with default read permission cannot open the pipe).
#[cfg(windows)]
#[test]
fn windows_wake_pipe_is_unique_per_listener_and_refuses_read_only_clients() {
    use std::io;
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    let folder = socket_folder("goodfetch-wake-", "wake.sock").unwrap();
    let place = folder.path().join("wake.sock");
    let pid_prefix = format!(r"\\.\pipe\goodfetch-wake-{}-", std::process::id());

    let received = goodfetch_test_support::real_time_runtime().block_on(async {
        let (mut first, first_endpoint) = listen_wakes(&place).unwrap();
        let (mut second, second_endpoint) = listen_wakes(&place).unwrap();

        assert!(
            first_endpoint.starts_with(&pid_prefix),
            "unexpected wake pipe endpoint: {first_endpoint}"
        );
        assert!(
            second_endpoint.starts_with(&pid_prefix),
            "unexpected wake pipe endpoint: {second_endpoint}"
        );
        assert_eq!(first_endpoint, first_endpoint.to_ascii_lowercase());
        assert_eq!(second_endpoint, second_endpoint.to_ascii_lowercase());
        assert_ne!(first_endpoint, second_endpoint);

        let read_only = ClientOptions::new()
            .read(true)
            .write(false)
            .open(&first_endpoint)
            .unwrap_err();
        assert_eq!(read_only.kind(), io::ErrorKind::PermissionDenied);

        let hijack = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&first_endpoint)
            .unwrap_err();
        assert_eq!(hijack.kind(), io::ErrorKind::PermissionDenied);

        let (to_first, to_second, ()) = tokio::join!(first.accept(), second.accept(), async {
            wake(&second_endpoint, b"second").await.unwrap();
            wake(&first_endpoint, b"first").await.unwrap();
        });
        (to_first.unwrap(), to_second.unwrap())
    });

    assert_eq!(received, (b"first".to_vec(), b"second".to_vec()));
}
