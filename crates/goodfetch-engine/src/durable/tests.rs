#![expect(
    clippy::disallowed_methods,
    reason = "a test sets its folders up on its own thread, outside any async worker"
)]

use std::io;

use rstest::rstest;

use super::{create_folder, ignore_unsupported_dir_sync, replace, sync_folder};

#[test]
fn a_folder_is_created_with_each_missing_folder_above_it_and_an_existing_one_is_kept() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("0.0").join("runs").join("cut");
    std::fs::create_dir(root.path().join("0.0")).unwrap();
    std::fs::write(root.path().join("0.0").join("kept"), "kept").unwrap();

    create_folder(&folder).unwrap();
    create_folder(&folder).unwrap();

    assert_eq!(
        (
            folder.is_dir(),
            std::fs::read_to_string(root.path().join("0.0").join("kept")).unwrap(),
        ),
        (true, "kept".to_owned())
    );
}

#[cfg(unix)]
#[test]
fn replace_propagates_parent_folder_sync_error() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("unreadable");
    std::fs::create_dir(&folder).unwrap();
    // Write + execute without read: creating, syncing, and renaming the temp
    // file all succeed, while opening the folder to fsync it fails with EACCES.
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o300)).unwrap();

    let result = replace(&folder.join("state.json"), b"payload");

    // Restore permissions before assertions so tempdir cleanup always succeeds.
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();

    let error = result.expect_err("replace must surface parent-folder sync failure");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

#[cfg(unix)]
#[test]
fn create_folder_propagates_parent_folder_sync_error() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("unreadable");
    std::fs::create_dir(&parent).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o300)).unwrap();

    let result = create_folder(&parent.join("child"));

    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();

    let error = result.expect_err("create_folder must surface parent-folder sync failure");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

#[cfg(unix)]
#[test]
fn sync_folder_propagates_open_error_for_missing_folder() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("does-not-exist");

    let error = sync_folder(&missing).expect_err("missing folder must fail sync_folder");
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[cfg(unix)]
#[test]
fn sync_folder_treats_unsupported_special_file_einval_as_ok() {
    // `/dev/null` opens cleanly on Unix, while `fsync(2)` returns `EINVAL`.
    sync_folder(std::path::Path::new("/dev/null"))
        .expect("documented unsupported EINVAL on special files must not fail sync_folder");
}

#[rstest]
#[case::ok(Ok(()))]
#[case::einval(Err(io::Error::new(io::ErrorKind::InvalidInput, "EINVAL")))]
#[case::enotsup(Err(io::Error::new(io::ErrorKind::Unsupported, "ENOTSUP")))]
fn dir_sync_filter_accepts_ok_and_unsupported_kinds(#[case] input: io::Result<()>) {
    ignore_unsupported_dir_sync(input).unwrap();
}

#[rstest]
#[case::permission_denied(io::ErrorKind::PermissionDenied)]
#[case::storage_full(io::ErrorKind::StorageFull)]
#[case::read_only_filesystem(io::ErrorKind::ReadOnlyFilesystem)]
#[case::other(io::ErrorKind::Other)]
fn dir_sync_filter_propagates_real_io_errors(#[case] kind: io::ErrorKind) {
    let error = ignore_unsupported_dir_sync(Err(io::Error::new(kind, "real durability error")))
        .expect_err("real durability error must propagate");
    assert_eq!(error.kind(), kind);
}
