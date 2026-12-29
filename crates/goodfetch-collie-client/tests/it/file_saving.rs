//! The program's side of file saving (ADR 0116): a path written whole or
//! not at all, through a hidden temporary file beside it renamed over it,
//! with the path's failures told from the storage's. The writer is tested
//! against the real filesystem, a full one included; the Connection's
//! saver against a Daemon the test scripts over a Unix socket, which either
//! writes the path itself or streams the bytes under credits. The stories
//! are the Download, Checkpoint, Plan and recording tickets', which use the
//! writer, so these tests declare none of their own.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests read and set up the files outside any async worker"
)]

mod body;

use std::path::{Path, PathBuf};

use goodfetch_collie_client::Error;
use goodfetch_collie_client::file_saving::FileSaving;
use goodfetch_protocol::checkpoint::{
    FileWriteFailedDetails, PathNotWritableDetails, WriteDurability, WriteSide,
};

/// The call a failure's fix names.
const CALL: &str = "download.saveAs";

/// The names in `folder`, sorted.
fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// What a file failure details, either code's, read as one shape.
#[cfg_attr(
    not(unix),
    expect(
        dead_code,
        reason = "only the Unix tests read a failure's OS code, side and fix"
    )
)]
struct Failure {
    reason: String,
    os_code: Option<String>,
    side: Option<&'static str>,
    replaced: bool,
    durability: Option<WriteDurability>,
    path: PathBuf,
    fix: String,
}

#[cfg_attr(
    not(unix),
    expect(
        dead_code,
        reason = "only the Unix tests read a failure's OS code, side and fix"
    )
)]
impl Failure {
    fn reason(&self) -> &str {
        &self.reason
    }

    fn os_code(&self) -> Option<&str> {
        self.os_code.as_deref()
    }

    fn side(&self) -> Option<&str> {
        self.side
    }

    fn replaced(&self) -> bool {
        self.replaced
    }

    fn durability(&self) -> Option<WriteDurability> {
        self.durability
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn fix(&self) -> &str {
        &self.fix
    }
}

/// The failure `error` carries, and whether it is the path's.
fn failure(error: &Error) -> (Failure, bool) {
    if let Some(details) = error.details::<PathNotWritableDetails>() {
        let failure = Failure {
            reason: details.reason,
            os_code: details.os_code,
            side: None,
            replaced: false,
            durability: None,
            path: details.path.into(),
            fix: details.fix,
        };
        return (failure, true);
    }
    let Some(details) = error.details::<FileWriteFailedDetails>() else {
        panic!("not a file failure: {error:?}");
    };
    let failure = Failure {
        reason: details.reason,
        os_code: details.os_code,
        side: Some(match details.side {
            WriteSide::Engine => "engine",
            WriteSide::Program => "program",
        }),
        replaced: details.replaced,
        durability: details.durability,
        path: details.path.unwrap_or_default().into(),
        fix: error.fix().unwrap_or_default().to_owned(),
    };
    (failure, false)
}

#[test]
fn a_file_is_written_whole_into_folders_it_makes() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("reports/2026/report.csv");

    let mut saving = FileSaving::create(&path, CALL).unwrap();
    saving.write(b"a,b\n").unwrap();
    saving.write(b"1,2\n").unwrap();
    saving.finish().unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), b"a,b\n1,2\n");
    assert_eq!(names(path.parent().unwrap()), ["report.csv"]);
}

#[test]
fn a_relative_path_resolves_against_the_working_directory() {
    let folder = tempfile::tempdir().unwrap();
    std::env::set_current_dir(folder.path()).unwrap();

    let mut saving = FileSaving::create(Path::new("out/report.csv"), CALL).unwrap();
    saving.write(b"bytes").unwrap();
    saving.finish().unwrap();

    assert_eq!(
        std::fs::read(folder.path().join("out/report.csv")).unwrap(),
        b"bytes"
    );
}

#[test]
fn a_failure_names_the_path_as_the_program_gave_it() {
    let folder = tempfile::tempdir().unwrap();
    std::env::set_current_dir(folder.path()).unwrap();
    std::fs::write(folder.path().join("out"), b"a file").unwrap();

    let error = FileSaving::create(Path::new("out/report.csv"), CALL).unwrap_err();

    let (failure, path_side) = failure(&error);
    assert!(path_side, "{error:?}");
    assert_eq!(failure.reason(), "not_a_directory");
    assert_eq!(failure.path(), Path::new("out/report.csv"));
}

#[test]
fn a_repeat_write_replaces_the_file_whole() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("report.csv");
    std::fs::write(&path, b"a longer file that held something else").unwrap();

    let mut saving = FileSaving::create(&path, CALL).unwrap();
    saving.write(b"new").unwrap();
    saving.finish().unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), b"new");
    assert_eq!(names(folder.path()), ["report.csv"]);
}

#[test]
fn a_repeat_write_replaces_the_file_while_a_reader_holds_it_open() {
    use std::io::Read as _;

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("report.csv");
    let before = b"a longer file that held something else";
    let after = b"replacement contents";
    std::fs::write(&path, before).unwrap();

    let mut reading = std::fs::File::open(&path).unwrap();
    let mut begun = [0_u8; 8];
    reading.read_exact(&mut begun).unwrap();

    let mut saving = FileSaving::create(&path, CALL).unwrap();
    saving.write(after).unwrap();
    saving.finish().unwrap();

    let mut read = begun.to_vec();
    reading.read_to_end(&mut read).unwrap();
    assert_eq!(read, before);
    assert_eq!(std::fs::read(&path).unwrap(), after);
    assert_eq!(names(folder.path()), ["report.csv"]);
}

#[test]
fn a_finish_whose_rename_fails_removes_its_partial_file() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("report.csv");

    let mut saving = FileSaving::create(&path, CALL).unwrap();
    saving.write(b"payload").unwrap();
    // Create a directory at the destination after `create` checked it so
    // `finish` reaches the rename step and fails there.
    std::fs::create_dir(&path).unwrap();

    saving
        .finish()
        .expect_err("renaming the temporary file over a directory must fail");

    assert_eq!(names(folder.path()), ["report.csv"]);
}

#[test]
fn a_saving_dropped_before_it_finishes_removes_its_partial_file() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("report.csv");
    std::fs::write(&path, b"before").unwrap();

    let mut saving = FileSaving::create(&path, CALL).unwrap();
    saving.write(b"half of it").unwrap();
    let partial = names(folder.path());
    drop(saving);

    assert!(
        partial
            .iter()
            .any(|name| name.starts_with(".report.csv.") && name.ends_with(".partial")),
        "{partial:?}"
    );
    assert_eq!(names(folder.path()), ["report.csv"]);
    assert_eq!(std::fs::read(&path).unwrap(), b"before");
}

#[cfg(unix)]
#[test]
fn a_folder_the_user_cannot_write_is_the_path_s_failure_with_the_os_error_as_its_source() {
    use std::os::unix::fs::PermissionsExt as _;
    if rustix_is_root() {
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let locked = folder.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

    let error = FileSaving::create(&locked.join("report.csv"), CALL)
        .err()
        .unwrap();

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (failure, of_path) = failure(&error);
    assert!(of_path, "{error:?}");
    assert_eq!(
        (failure.reason(), failure.os_code(), failure.side()),
        ("permission_denied", Some("EACCES"), None)
    );
    assert_eq!(failure.path(), locked.join("report.csv"));
    assert!(failure.fix().contains(CALL), "{}", failure.fix());
    let source = std::error::Error::source(&error).unwrap();
    assert_eq!(
        source.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert_eq!(names(&locked), Vec::<String>::new());
}

/// Restores readable/writable permissions on a Unix directory when dropped.
#[cfg(unix)]
struct RestoreMode {
    dir: PathBuf,
}

#[cfg(unix)]
impl Drop for RestoreMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
    }
}

#[cfg(unix)]
#[test]
fn post_install_dir_open_eacces_reports_replaced_uncertain_durability_without_rollback() {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix_is_root() {
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().join("write-only");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("report.csv");
    std::fs::write(&path, b"prior contents before replacement").unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    let guard = RestoreMode { dir: dir.clone() };

    let mut saving = FileSaving::create(&path, CALL).unwrap();
    saving.write(b"installed-bytes").unwrap();
    let error = saving.finish().unwrap_err();

    drop(guard);

    let (details, of_path) = failure(&error);
    assert!(
        !of_path,
        "post-install EACCES must not be path_not_writable: {error:?}"
    );
    assert!(!error.retryable());
    assert_eq!(
        (
            details.reason(),
            details.os_code(),
            details.side(),
            details.replaced(),
            details.durability(),
        ),
        (
            "permission_denied",
            Some("EACCES"),
            Some("program"),
            true,
            Some(WriteDurability::Uncertain),
        ),
        "{error:?}"
    );
    assert_eq!(details.path(), path);
    assert!(details.fix().contains(CALL), "{}", details.fix());
    assert!(
        !error.message().contains("holds what it held before"),
        "post-install failure must not claim prior bytes survived: {}",
        error.message()
    );
    let source = std::error::Error::source(&error).unwrap();
    assert_eq!(
        source.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"installed-bytes");
    assert_eq!(names(&dir), ["report.csv"]);
}

#[cfg(unix)]
#[test]
fn post_install_failure_leaves_an_intervening_writer_untouched() {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix_is_root() {
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().join("intervening");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("shared.csv");
    std::fs::write(&path, b"initial").unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    let guard = RestoreMode { dir: dir.clone() };

    let mut writer_a = FileSaving::create(&path, CALL).unwrap();
    writer_a.write(b"writer-A").unwrap();
    let err_a = writer_a.finish().unwrap_err();
    let (details, of_path) = failure(&err_a);
    assert!(!of_path);
    assert!(details.replaced());
    assert_eq!(details.durability(), Some(WriteDurability::Uncertain));
    assert_eq!(std::fs::read(&path).unwrap(), b"writer-A");

    let mut writer_b = FileSaving::create(&path, CALL).unwrap();
    writer_b.write(b"writer-B").unwrap();
    let _ = writer_b.finish();
    drop(guard);

    assert_eq!(std::fs::read(&path).unwrap(), b"writer-B");
    assert_eq!(names(&dir), ["shared.csv"]);
}

/// Whether the test runs as root, whom no permission stops.
#[cfg(unix)]
fn rustix_is_root() -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let folder = tempfile::tempdir().unwrap();
    std::fs::metadata(folder.path()).unwrap().uid() == 0
}

#[test]
fn a_path_that_cannot_hold_a_file_is_the_path_s_failure() {
    let folder = tempfile::tempdir().unwrap();
    let a_file = folder.path().join("a-file");
    std::fs::write(&a_file, b"").unwrap();
    let mut trailing = folder.path().join("named").into_os_string();
    trailing.push(std::path::MAIN_SEPARATOR_STR);

    let cases: [(PathBuf, &str); 3] = [
        (folder.path().to_owned(), "is_a_directory"),
        (a_file.join("report.csv"), "not_a_directory"),
        (PathBuf::from(trailing), "invalid_filename"),
    ];
    for (path, reason) in cases {
        let error = FileSaving::create(&path, CALL).err().unwrap();
        let (failure, of_path) = failure(&error);
        assert!(of_path, "{path:?}: {error:?}");
        assert_eq!(failure.reason(), reason, "{path:?}");
    }
    assert_eq!(names(folder.path()), ["a-file"]);
}

#[cfg(target_os = "linux")]
#[test]
fn a_full_storage_fails_the_write_on_the_program_s_side_and_leaves_no_partial_file() {
    let small = SmallFilesystem::mount(64 * 1024);
    let path = small.inside("report.csv");

    let error = (|| {
        let mut saving = FileSaving::create(&path, CALL)?;
        saving.write(&vec![7_u8; 256 * 1024])?;
        saving.finish()
    })()
    .err()
    .unwrap();

    let (failure, of_path) = failure(&error);
    assert!(!of_path, "{error:?}");
    assert_eq!(
        (failure.reason(), failure.os_code(), failure.side()),
        ("storage_full", Some("ENOSPC"), Some("program"))
    );
    assert!(std::error::Error::source(&error).is_some());
    assert_eq!(names(path.parent().unwrap()), Vec::<String>::new());
}

/// A tmpfs of a fixed size over a folder of the test's, mounted in a user
/// and mount namespace of a `sleep` the test starts and kills.
#[cfg(target_os = "linux")]
struct SmallFilesystem {
    sleeper: std::process::Child,
    folder: PathBuf,
    _parent: tempfile::TempDir,
}

#[cfg(target_os = "linux")]
impl SmallFilesystem {
    /// The test-only `unshare` that `ci/os-services.sh setup` installs.
    const TEST_UNSHARE: &str = "/usr/local/libexec/goodfetch-test-tools/unshare";

    #[expect(
        clippy::disallowed_methods,
        reason = "a test waits for the mount it started, outside any async worker"
    )]
    fn mount(size: u64) -> Self {
        let parent = tempfile::tempdir().unwrap();
        let folder = parent.path().join("small");
        std::fs::create_dir_all(&folder).unwrap();
        let unshare = if Path::new(Self::TEST_UNSHARE).exists() {
            Self::TEST_UNSHARE
        } else {
            "unshare"
        };
        let sleeper = std::process::Command::new(unshare)
            .args(["--user", "--map-root-user", "--mount", "sh", "-c"])
            .arg("mount -t tmpfs -o size=\"$2\" tmpfs \"$1\" && touch \"$1/.mounted\" && exec sleep 600")
            .arg("sh")
            .arg(&folder)
            .arg(size.to_string())
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mounted = Self {
            sleeper,
            folder,
            _parent: parent,
        };
        let marker = mounted.inside(".mounted");
        for _ in 0..500 {
            if marker.exists() {
                std::fs::remove_file(&marker).unwrap();
                return mounted;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!(
            "`{unshare}` mounted no tmpfs over {}: run `ci/os-services.sh setup`",
            mounted.folder.display()
        );
    }

    /// The file `name` of the tmpfs, as the test's process reaches it.
    fn inside(&self, name: &str) -> PathBuf {
        let relative = self.folder.strip_prefix("/").unwrap_or(&self.folder);
        Path::new("/proc")
            .join(self.sleeper.id().to_string())
            .join("root")
            .join(relative)
            .join(name)
    }
}

#[cfg(target_os = "linux")]
impl Drop for SmallFilesystem {
    fn drop(&mut self) {
        let _ = self.sleeper.kill();
        let _ = self.sleeper.wait();
    }
}

/// The saver's tests: a Daemon the test scripts over a Unix socket.
#[cfg(unix)]
mod saver {
    use std::path::Path;
    use std::time::Duration;

    use goodfetch_collie_client::transport::{Endpoint, Network};
    use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, Error, ErrorCode};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{DaemonEndpoint, HelloParams, ProductVersion, Surface};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
    use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

    use super::{CALL, names};

    /// The Daemon's end of the Connection: the lines it reads and where
    /// it writes.
    pub(super) struct Daemon {
        lines: Lines<BufReader<OwnedReadHalf>>,
        writer: OwnedWriteHalf,
    }

    impl Daemon {
        /// The next message the client sent.
        pub(super) async fn read(&mut self) -> Value {
            serde_json::from_str(&self.lines.next_line().await.unwrap().unwrap()).unwrap()
        }

        /// Sends `message`.
        pub(super) async fn send(&mut self, message: &Value) {
            let mut line = serde_json::to_vec(message).unwrap();
            line.push(b'\n');
            self.writer.write_all(&line).await.unwrap();
        }

        /// Answers the call `request` with `result`.
        pub(super) async fn answer(&mut self, request: &Value, result: Value) {
            self.send(&json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
                .await;
        }

        /// Sends the `$/chunk` of the call `request` at `offset`.
        pub(super) async fn chunk(&mut self, request: &Value, offset: u64, data: &str) {
            self.send(&json!({
                "jsonrpc": "2.0",
                "method": "$/chunk",
                "params": {"id": request["id"], "offset": offset, "data": data},
            }))
            .await;
        }

        /// Reads the client's close.
        pub(super) async fn closed(mut self) {
            assert!(
                self.lines.next_line().await.unwrap().is_none(),
                "closing ends the input"
            );
            // On macOS/BSD, calling `shutdown()` on a Unix socket whose peer
            // already closed after EOF returns `ENOTCONN` (`ErrorKind::NotConnected`).
            match self.writer.shutdown().await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotConnected => {}
                Err(error) => panic!("daemon shutdown failed: {error}"),
            }
        }
    }

    /// Runs `script` as a Daemon on a Unix socket, after `hello`, and
    /// `program` with a Connection to it, on the test helper's runtime.
    pub(super) fn with_daemon<D, P, S, T>(
        script: impl FnOnce(Daemon) -> D,
        program: impl FnOnce(ClientConnection) -> P,
    ) -> (S, T)
    where
        D: Future<Output = S>,
        P: Future<Output = T>,
    {
        let folder = tempfile::tempdir().unwrap();
        let socket = folder.path().join("daemon.sock");
        let runtime = goodfetch_test_support::runtime();
        runtime.block_on(async {
            #[expect(
                clippy::disallowed_types,
                reason = "the test stands in for the Daemon, which listens on its socket"
            )]
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let daemon = async {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, writer) = stream.into_split();
                let mut daemon = Daemon {
                    lines: BufReader::new(reader).lines(),
                    writer,
                };
                let hello = daemon.read().await;
                daemon
                    .answer(
                        &hello,
                        json!({
                            "protocol_version": "0.1",
                            "product": "collie",
                            "product_version": "0.0.0",
                            "engine_instance": "01J0000000000000000000000",
                        }),
                    )
                    .await;
                script(daemon).await
            };
            let client = async {
                let hello = HelloParams {
                    needs: Some(Product::Collie),
                    token: Some("token".to_owned()),
                    ..HelloParams::new(Surface::Rust, ProductVersion::parse("0.0.0").unwrap())
                };
                let (connection, _) = ClientConnection::open(
                    ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                    &Network::Os,
                    &Endpoint::Daemon(DaemonEndpoint::Unix(socket.clone())),
                    hello,
                )
                .await
                .unwrap();
                let out = program(connection.clone()).await;
                connection.close().await.unwrap();
                out
            };
            tokio::join!(daemon, client)
        })
    }

    #[test]
    fn a_daemon_never_receives_the_client_path_and_streams_credited_chunks() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("report.csv");
        let (given, saved): (Value, Result<Value, Error>) = with_daemon(
            |mut daemon| async move {
                let call = daemon.read().await;
                let _granted = daemon.read().await;
                daemon.chunk(&call, 0, "YSxiCg==").await;
                let _granted = daemon.read().await;
                daemon.answer(&call, json!({"written": false})).await;
                daemon.closed().await;
                call["params"].clone()
            },
            |connection| {
                let path = path.clone();
                async move {
                    connection
                        .save_file("download.save_as", &json!({"download": "d1"}), &path, CALL)
                        .await
                }
            },
        );

        assert_eq!(saved.unwrap(), json!({"written": false}));
        assert_eq!(given, json!({"download": "d1"}));
        assert!(
            given.get("path").is_none(),
            "Daemon must not receive client path: {given}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"a,b\n");
    }

    #[test]
    fn a_daemon_post_install_dir_open_eacces_reports_replaced_uncertain_durability() {
        use std::os::unix::fs::PermissionsExt as _;

        if super::rustix_is_root() {
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path().join("write-only");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("report.csv");
        std::fs::write(&path, b"before-daemon").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        let guard = super::RestoreMode { dir: dir.clone() };

        let ((), saved): ((), Result<Value, Error>) = with_daemon(
            |mut daemon| async move {
                let call = daemon.read().await;
                let _granted = daemon.read().await;
                daemon.chunk(&call, 0, "YWZ0ZXItZGFlbW9u").await;
                let _granted = daemon.read().await;
                daemon.answer(&call, json!({"written": false})).await;
                daemon.closed().await;
            },
            |connection| {
                let path = path.clone();
                async move {
                    connection
                        .save_file(
                            "checkpoint.save_as",
                            &json!({"run_id": "r1"}),
                            &path,
                            "checkpoint.save_as",
                        )
                        .await
                }
            },
        );
        drop(guard);

        let error = saved.unwrap_err();
        let (details, of_path) = super::failure(&error);
        assert!(!of_path, "{error:?}");
        assert_eq!(error.code(), ErrorCode::FILE_WRITE_FAILED);
        assert!(!error.retryable());
        assert_eq!(
            (
                details.reason(),
                details.os_code(),
                details.side(),
                details.replaced(),
                details.durability(),
            ),
            (
                "permission_denied",
                Some("EACCES"),
                Some("program"),
                true,
                Some(goodfetch_protocol::checkpoint::WriteDurability::Uncertain),
            ),
            "{error:?}"
        );
        assert!(std::error::Error::source(&error).is_some());
        assert_eq!(std::fs::read(&path).unwrap(), b"after-daemon");
        assert_eq!(names(&dir), ["report.csv"]);
    }

    /// Runs `script` as an Attached (in-memory) engine after `hello`, and
    /// `program` with a Connection to it, on the test helper's runtime.
    #[expect(
        clippy::disallowed_types,
        reason = "test dialer hands off a single in-memory duplex link"
    )]
    fn with_attached<D, P, S, T>(
        script: impl FnOnce(AttachedPeer) -> D,
        program: impl FnOnce(ClientConnection) -> P,
    ) -> (S, T)
    where
        D: Future<Output = S>,
        P: Future<Output = T>,
    {
        struct DuplexNetwork(tokio::sync::Mutex<Option<goodfetch_collie_client::transport::Link>>);
        impl goodfetch_collie_client::transport::Dial for DuplexNetwork {
            fn dial(
                &self,
            ) -> std::pin::Pin<
                Box<
                    dyn Future<Output = std::io::Result<goodfetch_collie_client::transport::Link>>
                        + Send
                        + '_,
                >,
            > {
                Box::pin(async move {
                    self.0
                        .lock()
                        .await
                        .take()
                        .ok_or_else(|| std::io::Error::other("in-memory link already taken"))
                })
            }
        }
        let runtime = goodfetch_test_support::runtime();
        runtime.block_on(async {
            let (client_end, engine_end) = tokio::io::duplex(64 * 1024);
            let (client_reader, client_writer) = tokio::io::split(client_end);
            let (engine_reader, engine_writer) = tokio::io::split(engine_end);
            let link = goodfetch_collie_client::transport::Link::new(client_reader, client_writer);
            let network = Network::in_memory(DuplexNetwork(tokio::sync::Mutex::new(Some(link))));
            let engine = async {
                let mut peer = AttachedPeer {
                    lines: BufReader::new(engine_reader).lines(),
                    writer: engine_writer,
                };
                let hello = peer.read().await;
                peer.answer(
                    &hello,
                    json!({
                        "protocol_version": "0.1",
                        "product": "collie",
                        "product_version": "0.0.0",
                        "engine_instance": "01J0000000000000000000000",
                    }),
                )
                .await;
                script(peer).await
            };
            let client = async {
                let hello = HelloParams {
                    needs: Some(Product::Collie),
                    ..HelloParams::new(Surface::Rust, ProductVersion::parse("0.0.0").unwrap())
                };
                let (connection, _) = ClientConnection::open(
                    ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                    &network,
                    &Endpoint::InMemory,
                    hello,
                )
                .await
                .unwrap();
                let out = program(connection.clone()).await;
                connection.close().await.unwrap();
                out
            };
            tokio::join!(engine, client)
        })
    }

    struct AttachedPeer {
        lines: Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    }

    impl AttachedPeer {
        async fn read(&mut self) -> Value {
            serde_json::from_str(&self.lines.next_line().await.unwrap().unwrap()).unwrap()
        }

        async fn answer(&mut self, request: &Value, result: Value) {
            let mut line = serde_json::to_vec(
                &json!({"jsonrpc": "2.0", "id": request["id"], "result": result}),
            )
            .unwrap();
            line.push(b'\n');
            self.writer.write_all(&line).await.unwrap();
        }

        async fn closed(mut self) {
            assert!(
                self.lines.next_line().await.unwrap().is_none(),
                "closing ends the input"
            );
            self.writer.shutdown().await.unwrap();
        }
    }

    #[test]
    fn an_attached_engine_is_given_the_absolute_path_and_writes_it() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("report.csv");
        let (given, saved): (Value, Result<Value, Error>) = with_attached(
            |mut engine| async move {
                let call = engine.read().await;
                let _granted = engine.read().await;
                engine.answer(&call, json!({"written": true})).await;
                engine.closed().await;
                call["params"].clone()
            },
            |connection| {
                let path = path.clone();
                async move {
                    connection
                        .save_file("download.save_as", &json!({"download": "d1"}), &path, CALL)
                        .await
                }
            },
        );

        assert_eq!(saved.unwrap(), json!({"written": true}));
        assert_eq!(
            given,
            json!({"download": "d1", "path": path.to_str().unwrap()})
        );
        assert_eq!(names(folder.path()), Vec::<String>::new());
    }

    #[test]
    fn a_daemon_that_streams_the_bytes_under_credits_has_them_written_whole() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("nested/report.csv");
        let ((call_id, credits), saved): ((Value, Vec<Value>), Result<Value, Error>) = with_daemon(
            |mut daemon| async move {
                let call = daemon.read().await;
                let mut credits = vec![daemon.read().await];
                daemon.chunk(&call, 0, "YSxiCg==").await;
                daemon.chunk(&call, 4, "MSwyCg==").await;
                credits.push(daemon.read().await);
                credits.push(daemon.read().await);
                daemon.answer(&call, json!({"written": false})).await;
                daemon.closed().await;
                (call["id"].clone(), credits)
            },
            |connection| {
                let path = path.clone();
                async move {
                    connection
                        .save_file("download.save_as", &json!({}), &path, CALL)
                        .await
                }
            },
        );

        assert_eq!(saved.unwrap(), json!({"written": false}));
        assert_eq!(std::fs::read(&path).unwrap(), b"a,b\n1,2\n");
        assert_eq!(names(path.parent().unwrap()), ["report.csv"]);
        let granted = |credits: u32| json!({"jsonrpc": "2.0", "method": "$/credit", "params": {"id": call_id, "credits": credits}});
        assert_eq!(credits, [granted(16), granted(1), granted(1)]);
    }

    #[test]
    fn a_daemon_that_streams_nothing_leaves_an_empty_file() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("empty.csv");
        let ((), saved): ((), Result<Value, Error>) = with_daemon(
            |mut daemon| async move {
                let call = daemon.read().await;
                let _granted = daemon.read().await;
                daemon.answer(&call, json!({"written": false})).await;
                daemon.closed().await;
            },
            |connection| {
                let path = path.clone();
                async move {
                    connection
                        .save_file("download.save_as", &json!({}), &path, CALL)
                        .await
                }
            },
        );

        saved.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
    }

    /// Covers: story:6-18
    #[test]
    fn a_failure_of_the_engine_mid_stream_leaves_the_path_as_it_was() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("report.csv");
        std::fs::write(&path, b"before").unwrap();
        let ((), saved): ((), Result<Value, Error>) = with_daemon(
            |mut daemon| async move {
                let call = daemon.read().await;
                let _granted = daemon.read().await;
                daemon.chunk(&call, 0, "YSxiCg==").await;
                let _granted = daemon.read().await;
                daemon
                    .send(&json!({
                        "jsonrpc": "2.0",
                        "id": call["id"],
                        "error": {
                            "code": -32000,
                            "message": "The page crashed.",
                            "data": {
                                "code": "page_crashed",
                                "group": "unavailable",
                                "retryable": false,
                                "fix": "Open a new page.",
                            },
                        },
                    }))
                    .await;
                daemon.closed().await;
            },
            |connection| {
                let path = path.clone();
                async move {
                    connection
                        .save_file("download.save_as", &json!({}), &path, CALL)
                        .await
                }
            },
        );

        assert!(
            matches!(&saved, Err(error) if error.code() == ErrorCode::PAGE_CRASHED),
            "{saved:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"before");
        assert_eq!(names(folder.path()), ["report.csv"]);
    }

    #[test]
    fn a_save_cancelled_mid_stream_over_existing_file_preserves_prior_bytes() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("report.csv");
        std::fs::write(&path, b"prior-intact").unwrap();
        let (written, chunk_written) = tokio::sync::oneshot::channel::<()>();
        let mut written = Some(written);
        let ((call_id, cancel), left): ((Value, Value), Vec<String>) = with_daemon(
            |mut daemon| async move {
                let call = daemon.read().await;
                let _granted = daemon.read().await;
                daemon.chunk(&call, 0, "cGFydGlhbA==").await;
                let _granted = daemon.read().await;
                written.take().unwrap().send(()).unwrap();
                let cancel = daemon.read().await;
                daemon.closed().await;
                (call["id"].clone(), cancel)
            },
            |connection| {
                let path = path.clone();
                let folder = folder.path().to_owned();
                async move {
                    let saving = connection.save_file::<Value>(
                        "checkpoint.save_as",
                        &json!({}),
                        &path,
                        CALL,
                    );
                    tokio::select! {
                        saved = saving => panic!("the save ended: {saved:?}"),
                        _ = chunk_written => {}
                    }
                    names(&folder)
                }
            },
        );

        assert_eq!(left, ["report.csv"]);
        assert_eq!(std::fs::read(&path).unwrap(), b"prior-intact");
        assert_eq!(
            cancel,
            json!({"jsonrpc": "2.0", "method": "$/cancel", "params": {"id": call_id}})
        );
    }

    #[test]
    fn a_save_cancelled_mid_stream_removes_its_partial_file() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("report.csv");
        let (written, chunk_written) = tokio::sync::oneshot::channel::<()>();
        let mut written = Some(written);
        let ((call_id, cancel), left): ((Value, Value), Vec<String>) = with_daemon(
            |mut daemon| async move {
                let call = daemon.read().await;
                let _granted = daemon.read().await;
                daemon.chunk(&call, 0, "YSxiCg==").await;
                let _granted = daemon.read().await;
                written.take().unwrap().send(()).unwrap();
                let cancel = daemon.read().await;
                daemon.closed().await;
                (call["id"].clone(), cancel)
            },
            |connection| {
                let path = path.clone();
                let folder = folder.path().to_owned();
                async move {
                    let saving =
                        connection.save_file::<Value>("download.save_as", &json!({}), &path, CALL);
                    tokio::select! {
                        saved = saving => panic!("the save ended: {saved:?}"),
                        _ = chunk_written => {}
                    }
                    names(&folder)
                }
            },
        );

        assert_eq!(left, Vec::<String>::new());
        assert!(!Path::new(&path).exists());
        assert_eq!(
            cancel,
            json!({"jsonrpc": "2.0", "method": "$/cancel", "params": {"id": call_id}})
        );
    }

    #[test]
    fn public_checkpoint_and_trace_save_as_stream_over_daemon_and_report_post_install_eacces() {
        use std::os::unix::fs::PermissionsExt as _;

        let folder = tempfile::tempdir().unwrap();
        let cp_path = folder.path().join("nested/cp.sqlite");
        let trace_path = folder.path().join("nested/trace.zip");
        let eacces_dir = folder.path().join("write-only");
        std::fs::create_dir(&eacces_dir).unwrap();
        let eacces_path = eacces_dir.join("cp-eacces.sqlite");
        std::fs::write(&eacces_path, b"prior-cp").unwrap();
        let test_eacces = !super::rustix_is_root();
        if test_eacces {
            std::fs::set_permissions(&eacces_dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        }
        let guard = super::RestoreMode {
            dir: eacces_dir.clone(),
        };

        let (sent_params, (cp_saved, trace_saved, eacces_err)): (
            Vec<Value>,
            (
                goodfetch_protocol::checkpoint::CheckpointSaved,
                goodfetch_protocol::run_trace::TraceSaved,
                Option<Error>,
            ),
        ) = with_daemon(
            |mut daemon| async move {
                let mut save_params = Vec::new();
                // 1. run.start
                let start = daemon.read().await;
                daemon
                    .answer(
                        &start,
                        json!({
                            "run_id": "daemon-pub-1",
                            "lifecycle": "running",
                            "needs": "collie",
                            "started_as": "new",
                        }),
                    )
                    .await;
                // 2. run.checkpoint
                let cp_req = daemon.read().await;
                daemon
                    .answer(
                        &cp_req,
                        json!({
                            "run_id": "daemon-pub-1",
                            "location": "/engine/cp.sqlite",
                            "size": 10,
                            "digest": "0000000000000000000000000000000000000000000000000000000000000001",
                            "run_epoch": 1,
                            "journal_position": 1,
                            "time": "2026-12-16T00:00:00Z",
                        }),
                    )
                    .await;
                // 3. checkpoint.save_as (normal)
                let cp_save = daemon.read().await;
                save_params.push(cp_save["params"].clone());
                let _ = daemon.read().await;
                daemon.chunk(&cp_save, 0, "Y3AtYnl0ZXMhIQ==").await;
                let _ = daemon.read().await;
                daemon
                    .answer(
                        &cp_save,
                        json!({
                            "size": 10,
                            "digest": "0000000000000000000000000000000000000000000000000000000000000001",
                            "written": false,
                            "run_epoch": 1,
                        }),
                    )
                    .await;
                // 4. run.trace
                let tr_req = daemon.read().await;
                daemon
                    .answer(
                        &tr_req,
                        json!({
                            "trace": {
                                "run_id": "daemon-pub-1",
                                "location": "/engine/trace.zip",
                                "size": 12,
                                "digest": "0000000000000000000000000000000000000000000000000000000000000002",
                            }
                        }),
                    )
                    .await;
                // 5. trace.save_as (normal)
                let tr_save = daemon.read().await;
                save_params.push(tr_save["params"].clone());
                let _ = daemon.read().await;
                daemon.chunk(&tr_save, 0, "dHJhY2UtYnl0ZXMh").await;
                let _ = daemon.read().await;
                daemon
                    .answer(
                        &tr_save,
                        json!({
                            "size": 12,
                            "digest": "0000000000000000000000000000000000000000000000000000000000000002",
                            "written": false,
                        }),
                    )
                    .await;
                // 6. checkpoint.save_as (0o300 EACCES)
                if test_eacces {
                    let eacces_save = daemon.read().await;
                    save_params.push(eacces_save["params"].clone());
                    let _ = daemon.read().await;
                    daemon.chunk(&eacces_save, 0, "bmV3LWNwLWJ5dGVz").await;
                    let _ = daemon.read().await;
                    daemon
                        .answer(
                            &eacces_save,
                            json!({
                                "size": 12,
                                "digest": "0000000000000000000000000000000000000000000000000000000000000003",
                                "written": false,
                                "run_epoch": 1,
                            }),
                        )
                        .await;
                }
                // 7. run.finish
                let finish = daemon.read().await;
                assert_eq!(finish["method"], "run.finish");
                daemon
                    .answer(
                        &finish,
                        json!({
                            "run_id": "daemon-pub-1",
                            "kind": "collie",
                            "lifecycle": "finished",
                            "verdict": "verified",
                            "completeness": "complete",
                            "started_at": "2026-12-16T00:00:00Z",
                            "ended_at": "2026-12-16T00:00:01Z",
                            "usage": {
                                "model": {
                                    "calls": 0, "tokens": 0, "input_tokens": 0,
                                    "cache_read_tokens": 0, "cache_write_tokens": 0,
                                    "output_tokens": 0, "reasoning_tokens": 0, "price": null
                                },
                                "browser_time": 0, "proxy_bytes": 0, "requests": 0
                            }
                        }),
                    )
                    .await;
                daemon.closed().await;
                save_params
            },
            |connection| {
                let cp_path = cp_path.clone();
                let trace_path = trace_path.clone();
                let eacces_path = eacces_path.clone();
                async move {
                    let run = connection.start().await.unwrap();
                    let cp = run.checkpoint().await.unwrap();
                    let cp_saved = cp.save_as(&cp_path).await.unwrap();
                    let trace = run.trace().await.unwrap().expect("trace present");
                    let trace_saved = trace.save_as(&trace_path).await.unwrap();
                    let eacces_err = if test_eacces {
                        Some(cp.save_as(&eacces_path).await.unwrap_err())
                    } else {
                        None
                    };
                    run.finish().await.unwrap();
                    (cp_saved, trace_saved, eacces_err)
                }
            },
        );
        drop(guard);

        assert!(!cp_saved.written);
        assert!(!trace_saved.written);
        assert_eq!(std::fs::read(&cp_path).unwrap(), b"cp-bytes!!");
        assert_eq!(std::fs::read(&trace_path).unwrap(), b"trace-bytes!");
        for params in &sent_params {
            assert!(
                params.get("path").is_none(),
                "Daemon save_as must not send client path: {params}"
            );
        }
        if let Some(error) = eacces_err {
            let (details, of_path) = super::failure(&error);
            assert!(!of_path, "{error:?}");
            assert_eq!(error.code(), ErrorCode::FILE_WRITE_FAILED);
            assert!(!error.retryable());
            assert_eq!(
                (
                    details.reason(),
                    details.os_code(),
                    details.side(),
                    details.replaced(),
                    details.durability(),
                ),
                (
                    "permission_denied",
                    Some("EACCES"),
                    Some("program"),
                    true,
                    Some(goodfetch_protocol::checkpoint::WriteDurability::Uncertain),
                ),
                "{error:?}"
            );
            assert!(std::error::Error::source(&error).is_some());
            assert_eq!(std::fs::read(&eacces_path).unwrap(), b"new-cp-bytes");
            assert_eq!(names(&eacces_dir), ["cp-eacces.sqlite"]);
        }
    }

    #[test]
    fn a_save_timed_out_mid_stream_removes_its_partial_file_and_stops_the_call() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("report.csv");
        let ((call_id, cancel), saved): ((Value, Value), Result<Value, Error>) = with_daemon(
            |mut daemon| async move {
                let call = daemon.read().await;
                let _granted = daemon.read().await;
                daemon.chunk(&call, 0, "YSxiCg==").await;
                let _granted = daemon.read().await;
                let cancel = daemon.read().await;
                daemon.closed().await;
                (call["id"].clone(), cancel)
            },
            |connection| {
                let path = path.clone();
                async move {
                    connection
                        .save_file("download.save_as", &json!({}), &path, CALL)
                        .timeout(Duration::from_millis(200))
                        .await
                }
            },
        );

        assert!(
            matches!(&saved, Err(error) if error.code() == ErrorCode::DEADLINE_EXCEEDED),
            "{saved:?}"
        );
        assert_eq!(names(folder.path()), Vec::<String>::new());
        assert_eq!(
            cancel,
            json!({"jsonrpc": "2.0", "method": "$/cancel", "params": {"id": call_id}})
        );
    }

    #[test]
    fn remote_drop_interrupts_credited_save_without_auto_resend_and_requires_explicit_rerequest() {
        let folder = tempfile::tempdir().unwrap();
        let target = folder.path().join("cp.sqlite");
        std::fs::write(&target, b"prior-cp-bytes").unwrap();
        let hello = HelloParams {
            needs: Some(Product::Collie),
            token: Some("remote-daemon-token".to_owned()),
            ..HelloParams::new(Surface::Rust, ProductVersion::parse("0.0.0").unwrap())
        };

        let regrant_seen = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = std::sync::Arc::clone(&regrant_seen);
        let (dropped_err, saved, revoked_err) = crate::reconnect::play_corpus_in_memory(
            "connect/remote-drop-interrupts-credited-save.json",
            hello,
            move |entry| {
                if entry.pointer("/from") == Some(&json!("client"))
                    && entry.pointer("/message/method") == Some(&json!("$/credit"))
                    && entry.pointer("/message/params/credits") == Some(&json!(1))
                {
                    signal.notify_one();
                }
            },
            |network, endpoint, hello| {
                let target = target.clone();
                let dir = folder.path().to_owned();
                let regrant_seen = std::sync::Arc::clone(&regrant_seen);
                async move {
                    let (connection, _) = ClientConnection::open(
                        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                        &network,
                        &endpoint,
                        hello,
                    )
                    .await
                    .unwrap();
                    let run = connection.start().await.unwrap();
                    let cp = run.checkpoint().await.unwrap();

                    // 1. Mid-transfer link drop alongside a read (`run.list`):
                    //    the read resends after reconnect while the credited save fails with
                    //    connection_lost, is never auto-resent, keeps prior bytes and zero .partial.
                    let (dropped, listed) = tokio::join!(cp.save_as(&target), async {
                        // Wait deterministically until the scripted engine has consumed the
                        // first chunk's `$/credit (1)` before issuing `run.list`.
                        regrant_seen.notified().await;
                        connection.raw_call("run.list").await
                    });
                    let dropped_err = dropped.unwrap_err();
                    assert_eq!(listed.unwrap(), json!({"runs": []}));
                    assert_eq!(std::fs::read(&target).unwrap(), b"prior-cp-bytes");
                    assert_eq!(names(&dir), ["cp.sqlite"]);

                    // 2. Explicit authorized re-request on reconnected link succeeds with digest.
                    let saved = cp.save_as(&target).await.unwrap();

                    // 3. Explicit request after source removal/revocation is refused.
                    let revoked_err = cp.save_as(&target).await.unwrap_err();

                    run.finish().await.unwrap();
                    connection.close().await.unwrap();
                    (dropped_err, saved, revoked_err)
                }
            },
        );

        assert_eq!(dropped_err.code(), ErrorCode::CONNECTION_LOST);
        assert!(
            dropped_err
                .details::<goodfetch_protocol::checkpoint::FileWriteFailedDetails>()
                .is_none()
        );
        assert!(!saved.written);
        assert_eq!(saved.size, 10);
        assert_eq!(
            saved.digest,
            "7e9d53e5d32d3a547bb3e00e69ace25e695c7b1bafcd43ce2a96a26509145fde"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"cp-bytes!!");
        assert_eq!(revoked_err.code(), ErrorCode::RUN_NOT_FOUND);
        assert_eq!(std::fs::read(&target).unwrap(), b"cp-bytes!!");
        assert_eq!(names(folder.path()), ["cp.sqlite"]);
    }

    #[test]
    fn local_daemon_drop_mid_transfer_on_absent_file_leaves_absent_and_no_partial() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("absent.sqlite");
        let ((), saved): ((), Result<Value, Error>) = with_daemon(
            |mut daemon| async move {
                let call = daemon.read().await;
                let _ = daemon.read().await;
                daemon.chunk(&call, 0, "cGFydGlhbA==").await;
                let _ = daemon.read().await;
                // Drop the local Daemon socket before answering.
                drop(daemon);
            },
            |connection| {
                let path = path.clone();
                async move {
                    connection
                        .save_file("checkpoint.save_as", &json!({"run_id": "r1"}), &path, CALL)
                        .await
                }
            },
        );

        let err = saved.unwrap_err();
        assert_eq!(err.code(), ErrorCode::CLOSED);
        assert!(!path.exists());
        assert_eq!(names(folder.path()), Vec::<String>::new());
    }

    #[test]
    fn simulated_browser_download_failed_is_preserved_verbatim_without_touching_destination() {
        let folder = tempfile::tempdir().unwrap();
        let existing = folder.path().join("report.pdf");
        std::fs::write(&existing, b"prior-pdf").unwrap();
        let ((), saved): ((), Result<Value, Error>) = with_daemon(
            |mut daemon| async move {
                let call = daemon.read().await;
                let _ = daemon.read().await;
                daemon.chunk(&call, 0, "cGFydGlhbA==").await;
                let _ = daemon.read().await;
                daemon
                    .send(&json!({
                        "jsonrpc": "2.0",
                        "id": call["id"],
                        "error": {
                            "code": -32000,
                            "message": "The browser download failed before completion.",
                            "data": {
                                "code": "download_failed",
                                "group": "unavailable",
                                "retryable": false,
                                "reason": "browser_aborted",
                                "fix": "Start a new Download after checking the source.",
                            },
                        },
                    }))
                    .await;
                daemon.closed().await;
            },
            |connection| {
                let existing = existing.clone();
                async move {
                    connection
                        .save_file(
                            "download.save_as",
                            &json!({"download_id": "r1.download-1"}),
                            &existing,
                            CALL,
                        )
                        .await
                }
            },
        );

        let error = saved.unwrap_err();
        assert_eq!(error.code().as_str(), "download_failed");
        assert_ne!(error.code(), ErrorCode::CONNECTION_LOST);
        assert_ne!(error.code(), ErrorCode::FILE_WRITE_FAILED);
        assert!(!error.retryable());
        assert_eq!(std::fs::read(&existing).unwrap(), b"prior-pdf");
        assert_eq!(names(folder.path()), ["report.pdf"]);
    }

    #[test]
    fn lost_ack_after_attached_replacement_keeps_outcome_unknown_distinct_from_dir_sync_failure() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("attached-cp.sqlite");
        std::fs::write(&path, b"before-attached").unwrap();

        let ((), lost_ack): ((), Result<Value, Error>) = with_attached(
            |mut engine| {
                let path = path.clone();
                async move {
                    let call = engine.read().await;
                    let _ = engine.read().await;
                    assert_eq!(call["params"]["path"], json!(path.to_str().unwrap()));
                    // Engine installs new bytes, then drops the link before sending the reply.
                    std::fs::write(&path, b"installed-before-ack-lost").unwrap();
                    drop(engine);
                }
            },
            |connection| {
                let path = path.clone();
                async move {
                    connection
                        .save_file(
                            "checkpoint.save_as",
                            &json!({"run_id": "r1", "location": "/engine/cp.sqlite"}),
                            &path,
                            "checkpoint.save_as",
                        )
                        .await
                }
            },
        );

        let err = lost_ack.unwrap_err();
        // Outcome is unknown (connection ended without reply), NOT confirmed replaced: true
        // and NOT claiming prior bytes survived.
        assert_ne!(err.code(), ErrorCode::FILE_WRITE_FAILED);
        assert_ne!(err.code(), ErrorCode::PATH_NOT_WRITABLE);
        assert!(
            err.details::<goodfetch_protocol::checkpoint::FileWriteFailedDetails>()
                .is_none()
        );
        assert!(!err.message().contains("holds what it held before"));
        assert!(!err.message().contains("nothing was written there"));
        // Independent reader inspects destination separately and observes the installed bytes.
        assert_eq!(std::fs::read(&path).unwrap(), b"installed-before-ack-lost");
    }

    #[test]
    fn capture_bytes_with_path_writer_returns_no_bytes_on_pre_and_post_install_failure() {
        use std::os::unix::fs::PermissionsExt as _;

        // Public writer contract for capture bytes + path (#4921 AC 4):
        // returns Ok(()) on success, or Err(Error) without leaking capture bytes on failure.
        fn write_capture(bytes: &[u8], path: &Path) -> Result<(), Error> {
            let mut saving = super::FileSaving::create(path, "page.screenshot")?;
            saving.write(bytes)?;
            saving.finish()
        }

        let folder = tempfile::tempdir().unwrap();
        let png = b"\x89PNG\r\n\x1a\ncapture-payload";

        // 1. Success writes capture bytes whole.
        let ok_path = folder.path().join("ok.png");
        write_capture(png, &ok_path).unwrap();
        assert_eq!(std::fs::read(&ok_path).unwrap(), png);

        // 2. Pre-replacement failure (directory at target) returns Err (no bytes), preserves dir.
        let dir_target = folder.path().join("is-dir");
        std::fs::create_dir(&dir_target).unwrap();
        let pre_err = write_capture(png, &dir_target).unwrap_err();
        let (pre_details, is_path) = super::failure(&pre_err);
        assert!(is_path);
        assert_eq!(pre_err.code(), ErrorCode::PATH_NOT_WRITABLE);
        assert_eq!(pre_details.reason(), "is_a_directory");
        assert!(pre_details.fix().contains("page.screenshot"));
        assert!(dir_target.is_dir());

        // 3. Post-install dir-open EACCES returns Err (no bytes) with replaced=true & uncertain.
        if !super::rustix_is_root() {
            let write_only = folder.path().join("write-only");
            std::fs::create_dir(&write_only).unwrap();
            let post_path = write_only.join("shot.png");
            std::fs::write(&post_path, b"old-shot").unwrap();
            std::fs::set_permissions(&write_only, std::fs::Permissions::from_mode(0o300)).unwrap();
            let guard = super::RestoreMode {
                dir: write_only.clone(),
            };

            let post_err = write_capture(png, &post_path).unwrap_err();
            drop(guard);

            let (post_details, is_path) = super::failure(&post_err);
            assert!(!is_path);
            assert_eq!(post_err.code(), ErrorCode::FILE_WRITE_FAILED);
            assert!(!post_err.retryable());
            assert_eq!(
                (
                    post_details.reason(),
                    post_details.os_code(),
                    post_details.side(),
                    post_details.replaced(),
                    post_details.durability(),
                ),
                (
                    "permission_denied",
                    Some("EACCES"),
                    Some("program"),
                    true,
                    Some(goodfetch_protocol::checkpoint::WriteDurability::Uncertain),
                )
            );
            assert!(post_details.fix().contains("page.screenshot"));
            assert_eq!(std::fs::read(&post_path).unwrap(), png);
            assert_eq!(names(&write_only), ["shot.png"]);
        }
    }

    fn run_started_reply(run_id: &str) -> Value {
        json!({
            "run_id": run_id,
            "started_as": "new",
            "lifecycle": "running",
            "needs": "collie",
        })
    }

    fn run_report_reply(
        run_id: &str,
        lifecycle: &str,
        error: Option<Value>,
        warnings: &[Value],
    ) -> Value {
        let mut report = json!({
            "run_id": run_id,
            "kind": "collie",
            "lifecycle": lifecycle,
            "verdict": if lifecycle == "failed" { "needs_review" } else { "verified" },
            "completeness": if lifecycle == "finished" { "complete" } else { "incomplete" },
            "started_at": "2026-12-16T00:00:00Z",
            "ended_at": "2026-12-16T00:00:01Z",
            "usage": {
                "model": {
                    "calls": 0, "tokens": 0, "input_tokens": 0,
                    "cache_read_tokens": 0, "cache_write_tokens": 0,
                    "output_tokens": 0, "reasoning_tokens": 0, "price": null
                },
                "browser_time": 0, "proxy_bytes": 0, "requests": 0
            },
            "warnings": warnings,
        });
        if let Some(error) = error {
            report["error"] = error;
        }
        report
    }

    /// Daemon recording Run endings (#4923):
    /// - Clean `finish()` whose program-side write fails raises the file error
    ///   AND sends `recording.report_write_failure` with path + details so
    ///   `open_run(id).report()` retains the `RunWarning`, and `save_recording`
    ///   recovers without re-running.
    /// - Failed `finish()` raises the Run's own error (never masked!) AND still
    ///   sends `recording.report_write_failure` distinguishing pre-replacement
    ///   unchanged output from post-install `replaced: true, durability: "uncertain"`.
    /// - Healthy ordinary and successful recording Runs send ZERO
    ///   `recording.report_write_failure` calls.
    #[cfg(unix)]
    #[test]
    fn daemon_recording_run_endings_report_write_failure_warnings_without_masking_run_error() {
        use goodfetch_protocol::run::Recording;
        use std::os::unix::fs::PermissionsExt as _;

        let folder = tempfile::tempdir().unwrap();
        let dir_target = folder.path().join("blocked-dir");
        std::fs::create_dir(&dir_target).unwrap();
        let good_target = folder.path().join("healthy.warc");
        let recovered_target = folder.path().join("recovered.warc");

        // Base64 of "WARC/1.1\r\n".
        let warc_b64 = "V0FSQy8xLjENCg==".to_owned();

        // 1. Clean Run with pre-replacement dir failure + healthy ordinary Run + healthy recording Run.
        let (reported_warnings, (clean_err, clean_report, recovered)) = with_daemon(
            |mut daemon| {
                let warc_b64 = warc_b64.clone();
                async move {
                    let mut reported_warnings: Vec<Value> = Vec::new();
                    // Start clean recording Run (pre-replacement fail)
                    let start = daemon.read().await;
                    assert_eq!(start["method"], "run.start");
                    daemon
                        .answer(&start, run_started_reply("run-clean-pre"))
                        .await;

                    // finish() -> clean RunReport
                    let finish = daemon.read().await;
                    assert_eq!(finish["method"], "run.finish");
                    daemon
                        .answer(
                            &finish,
                            run_report_reply("run-clean-pre", "finished", None, &[]),
                        )
                        .await;

                    // SDK triggers recording.save_as (dir target fails before first chunk completes or during create)
                    // FileSaving::create fails immediately on directory before streaming completes, or sends cancel.
                    let mut saved_warnings = Vec::new();
                    loop {
                        let msg = daemon.read().await;
                        match msg["method"].as_str() {
                            Some("recording.save_as") => {
                                let _credit = daemon.read().await;
                                daemon.chunk(&msg, 0, &warc_b64).await;
                                // Client may cancel on create error or re-grant credit then finish.
                                daemon
                                    .answer(
                                        &msg,
                                        json!({
                                            "size": 10,
                                            "digest": "0".repeat(64),
                                            "written": false,
                                        }),
                                    )
                                    .await;
                            }
                            Some("$/cancel" | "$/credit") => {}
                            Some("recording.report_write_failure") => {
                                reported_warnings.push(msg["params"].clone());
                                saved_warnings.push(json!({
                                    "code": msg["params"]["code"],
                                    "message": msg["params"]["message"],
                                    "path": msg["params"]["path"],
                                    "details": msg["params"]["details"],
                                }));
                                daemon
                                    .answer(&msg, json!({ "run_id": "run-clean-pre" }))
                                    .await;
                            }
                            Some("run.report") => {
                                daemon
                                    .answer(
                                        &msg,
                                        run_report_reply(
                                            "run-clean-pre",
                                            "finished",
                                            None,
                                            &saved_warnings,
                                        ),
                                    )
                                    .await;
                                break;
                            }
                            other => panic!("unexpected daemon message: {other:?} {msg}"),
                        }
                    }

                    // Authorized recovery via open_run(id).save_recording(recovered_target)
                    let rec = daemon.read().await;
                    assert_eq!(rec["method"], "recording.save_as");
                    let _credit = daemon.read().await;
                    daemon.chunk(&rec, 0, &warc_b64).await;
                    let _regrant = daemon.read().await;
                    daemon
                        .answer(
                            &rec,
                            json!({ "size": 10, "digest": "0".repeat(64), "written": false }),
                        )
                        .await;

                    // Healthy recording Run: must send ZERO recording.report_write_failure calls!
                    let start_ok = daemon.read().await;
                    assert_eq!(start_ok["method"], "run.start");
                    daemon.answer(&start_ok, run_started_reply("run-ok")).await;
                    let finish_ok = daemon.read().await;
                    assert_eq!(finish_ok["method"], "run.finish");
                    daemon
                        .answer(
                            &finish_ok,
                            run_report_reply("run-ok", "finished", None, &[]),
                        )
                        .await;
                    let save_ok = daemon.read().await;
                    assert_eq!(save_ok["method"], "recording.save_as");
                    let _credit = daemon.read().await;
                    daemon.chunk(&save_ok, 0, &warc_b64).await;
                    let _regrant = daemon.read().await;
                    daemon
                        .answer(
                            &save_ok,
                            json!({ "size": 10, "digest": "0".repeat(64), "written": false }),
                        )
                        .await;

                    // Ordinary non-recording Run: zero recording RPCs.
                    let start_ord = daemon.read().await;
                    assert_eq!(start_ord["method"], "run.start");
                    daemon
                        .answer(&start_ord, run_started_reply("run-ord"))
                        .await;
                    let finish_ord = daemon.read().await;
                    assert_eq!(finish_ord["method"], "run.finish");
                    daemon
                        .answer(
                            &finish_ord,
                            run_report_reply("run-ord", "finished", None, &[]),
                        )
                        .await;

                    daemon.closed().await;
                    reported_warnings
                }
            },
            |connection| {
                let dir_target = dir_target.clone();
                let good_target = good_target.clone();
                let recovered_target = recovered_target.clone();
                async move {
                    let run = connection
                        .start()
                        .recording(Recording::record(dir_target.display().to_string()))
                        .await
                        .unwrap();
                    let run_id = run.id().clone();
                    let clean_err = run.finish().await.unwrap_err();
                    let view = connection.open_run(&run_id).unwrap();
                    let clean_report = view.report().await.unwrap();
                    let recovered = view.save_recording(&recovered_target).await.unwrap();

                    let ok_run = connection
                        .start()
                        .recording(Recording::record(good_target.display().to_string()))
                        .await
                        .unwrap();
                    ok_run.finish().await.unwrap();

                    let ord_run = connection.start().await.unwrap();
                    ord_run.finish().await.unwrap();

                    (clean_err, clean_report, recovered)
                }
            },
        );

        assert_eq!(clean_err.code(), ErrorCode::PATH_NOT_WRITABLE);
        assert_eq!(reported_warnings.len(), 1);
        assert_eq!(reported_warnings[0]["code"], json!("path_not_writable"));
        assert_eq!(
            reported_warnings[0]["path"],
            json!(dir_target.display().to_string())
        );
        assert!(reported_warnings[0]["details"].get("replaced").is_none());
        assert_eq!(clean_report.warnings.len(), 1);
        assert_eq!(clean_report.warnings[0].code, "path_not_writable");
        assert_eq!(
            clean_report.warnings[0].path.as_deref(),
            Some(dir_target.to_string_lossy().as_ref())
        );
        assert!(!recovered.written);
        assert_eq!(std::fs::read(&recovered_target).unwrap(), b"WARC/1.1\r\n");
        assert_eq!(std::fs::read(&good_target).unwrap(), b"WARC/1.1\r\n");

        // 2. Failed Run with post-install dir-open EACCES (0o300): raises Run's own error,
        //    persists RunWarning with replaced=true, durability=uncertain, leaves destination installed.
        if super::rustix_is_root() {
            return;
        }
        let write_only = folder.path().join("write-only-4923");
        std::fs::create_dir(&write_only).unwrap();
        let post_target = write_only.join("failed-post.warc");
        std::fs::write(&post_target, b"prior-warc").unwrap();
        std::fs::set_permissions(&write_only, std::fs::Permissions::from_mode(0o300)).unwrap();
        let guard = super::RestoreMode {
            dir: write_only.clone(),
        };

        let (post_reported, (failed_err, failed_report)) = with_daemon(
            |mut daemon| {
                let warc_b64 = warc_b64.clone();
                async move {
                    let start = daemon.read().await;
                    daemon
                        .answer(&start, run_started_reply("run-fail-post"))
                        .await;
                    let finish = daemon.read().await;
                    assert_eq!(finish["method"], "run.finish");
                    daemon
                        .send(&json!({
                            "jsonrpc": "2.0",
                            "id": finish["id"],
                            "error": {
                                "code": -32000,
                                "message": "the Run hit its limit",
                                "data": {
                                    "code": "limit_reached",
                                    "group": "limit",
                                    "retryable": false,
                                },
                            },
                        }))
                        .await;
                    let save = daemon.read().await;
                    assert_eq!(save["method"], "recording.save_as");
                    let _credit = daemon.read().await;
                    daemon.chunk(&save, 0, &warc_b64).await;
                    let _regrant = daemon.read().await;
                    daemon
                        .answer(
                            &save,
                            json!({ "size": 10, "digest": "0".repeat(64), "written": false }),
                        )
                        .await;
                    let warn_rpc = daemon.read().await;
                    assert_eq!(warn_rpc["method"], "recording.report_write_failure");
                    let warn_params = warn_rpc["params"].clone();
                    daemon
                        .answer(&warn_rpc, json!({ "run_id": "run-fail-post" }))
                        .await;
                    let rep = daemon.read().await;
                    assert_eq!(rep["method"], "run.report");
                    daemon
                        .answer(
                            &rep,
                            run_report_reply(
                                "run-fail-post",
                                "failed",
                                Some(json!({
                                    "code": "limit_reached",
                                    "message": "the Run hit its limit",
                                })),
                                &[json!({
                                    "code": warn_params["code"],
                                    "message": warn_params["message"],
                                    "path": warn_params["path"],
                                    "details": warn_params["details"],
                                })],
                            ),
                        )
                        .await;
                    let abort = daemon.read().await;
                    assert_eq!(abort["method"], "run.abort");
                    daemon
                        .answer(
                            &abort,
                            run_report_reply(
                                "run-fail-post",
                                "failed",
                                Some(json!({
                                    "code": "limit_reached",
                                    "message": "the Run hit its limit",
                                })),
                                &[],
                            ),
                        )
                        .await;
                    daemon.closed().await;
                    warn_params
                }
            },
            |connection| {
                let post_target = post_target.clone();
                async move {
                    let run = connection
                        .start()
                        .recording(Recording::record(post_target.display().to_string()))
                        .await
                        .unwrap();
                    let run_id = run.id().clone();
                    let err = run.finish().await.unwrap_err();
                    let report = connection
                        .open_run(&run_id)
                        .unwrap()
                        .report()
                        .await
                        .unwrap();
                    run.close().await.unwrap();
                    (err, report)
                }
            },
        );
        drop(guard);

        assert_eq!(failed_err.code(), ErrorCode::LIMIT_REACHED);
        assert_eq!(post_reported["code"], json!("file_write_failed"));
        assert_eq!(
            post_reported["path"],
            json!(post_target.display().to_string())
        );
        assert_eq!(post_reported["details"]["replaced"], json!(true));
        assert_eq!(post_reported["details"]["durability"], json!("uncertain"));
        assert_eq!(post_reported["details"]["os_code"], json!("EACCES"));
        assert_eq!(
            failed_report.error.as_ref().map(|e| e.code.as_str()),
            Some("limit_reached")
        );
        assert_eq!(failed_report.warnings.len(), 1);
        assert_eq!(failed_report.warnings[0].code, "file_write_failed");
        assert_eq!(
            failed_report.warnings[0]
                .details
                .as_ref()
                .and_then(|d| d.get("replaced")),
            Some(&json!(true))
        );
        assert_eq!(
            failed_report.warnings[0]
                .details
                .as_ref()
                .and_then(|d| d.get("durability")),
            Some(&json!("uncertain"))
        );
        assert_eq!(std::fs::read(&post_target).unwrap(), b"WARC/1.1\r\n");
    }

    /// Exercises `FileSaving` with serialized Plan JSON bytes and an intervening
    /// writer after post-install directory-open `EACCES` (#4923).
    #[cfg(unix)]
    #[test]
    fn plan_json_bytes_publication_leaves_intervening_writer_untouched() {
        use std::os::unix::fs::PermissionsExt as _;

        if super::rustix_is_root() {
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let write_only = folder.path().join("plan-dir");
        std::fs::create_dir(&write_only).unwrap();
        let plan_path = write_only.join("site.plan.json");
        let plan_a = serde_json::to_vec(&json!({ "version": 2, "steps": ["open"] })).unwrap();
        let plan_b = serde_json::to_vec(&json!({ "version": 3, "steps": ["submit"] })).unwrap();
        std::fs::write(&plan_path, b"{\"version\":1}").unwrap();
        std::fs::set_permissions(&write_only, std::fs::Permissions::from_mode(0o300)).unwrap();
        let guard = super::RestoreMode {
            dir: write_only.clone(),
        };

        let mut writer_a = super::FileSaving::create(&plan_path, "plan.save").unwrap();
        writer_a.write(&plan_a).unwrap();
        let err = writer_a.finish().unwrap_err();
        assert_eq!(err.code(), ErrorCode::FILE_WRITE_FAILED);
        let (details, is_path) = super::failure(&err);
        assert!(!is_path);
        assert!(details.replaced());
        assert_eq!(
            details.durability(),
            Some(goodfetch_protocol::checkpoint::WriteDurability::Uncertain)
        );
        assert_eq!(std::fs::read(&plan_path).unwrap(), plan_a);

        // Intervening Writer B replaces the Plan file; Writer A never rolled back.
        std::fs::write(&plan_path, &plan_b).unwrap();
        drop(guard);
        assert_eq!(std::fs::read(&plan_path).unwrap(), plan_b);
        assert_eq!(names(&write_only), ["site.plan.json"]);
    }
}

#[test]
fn every_hostile_export_name_in_the_path_table_is_refused_with_path_not_writable() {
    use goodfetch_test_support::{HostileTables, PathTarget};

    let folder = tempfile::tempdir().unwrap();
    let tables = HostileTables::committed().unwrap();
    let cases: Vec<_> = tables
        .paths
        .cases
        .iter()
        .filter(|case| case.input.targets.contains(&PathTarget::ExportName))
        .collect();
    assert_ne!(cases.len(), 0);

    let mut misses = Vec::new();
    for case in &cases {
        let name = &case.input.name;
        if goodfetch_saved_file::check_path(Path::new(name), goodfetch_saved_file::PathShape::Name)
            .is_ok()
        {
            misses.push(format!("{}: check_path accepted {name:?}", case.name));
        }
        let native_absolute = if cfg!(windows) {
            Path::new(name).has_root()
        } else {
            case.name == "absolute_path"
        };
        if !native_absolute {
            let joined = folder.path().join(name);
            match FileSaving::create(&joined, "export.saveAs") {
                Ok(_) => misses.push(format!("{}: FileSaving accepted {joined:?}", case.name)),
                Err(error) => {
                    let (_, is_path) = failure(&error);
                    if !is_path {
                        misses.push(format!(
                            "{}: FileSaving returned non-path error {error:?}",
                            case.name
                        ));
                    }
                }
            }
        }
    }
    assert_eq!(misses, Vec::<String>::new());
    assert_eq!(names(folder.path()), Vec::<String>::new());

    // Positive control: an ordinary name inside the folder works.
    goodfetch_saved_file::check_path(
        Path::new("report.csv"),
        goodfetch_saved_file::PathShape::Name,
    )
    .unwrap();
    let safe = folder.path().join("report.csv");
    let mut saving = FileSaving::create(&safe, "export.saveAs").unwrap();
    saving.write(b"a,b\n1,2\n").unwrap();
    saving.finish().unwrap();
    assert_eq!(std::fs::read(&safe).unwrap(), b"a,b\n1,2\n");
}
