#![expect(
    clippy::disallowed_methods,
    reason = "a test sets its folders up on its own thread, outside any async worker"
)]

use std::io::{self, Read as _, Write as _};

use super::{copy_atomic, create_and_replace, create_folder, persist, replace};
#[cfg(unix)]
use super::{replace_with_mode, sync_folder};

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

#[test]
fn persist_removes_the_temporary_file_when_rename_fails() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target-is-a-folder");
    std::fs::create_dir(&target).unwrap();

    let mut temp = tempfile::NamedTempFile::new_in(root.path()).unwrap();
    temp.write_all(b"payload").unwrap();
    temp.as_file().sync_all().unwrap();

    let error = persist(temp, &target)
        .expect_err("renaming a temporary file over an existing folder must fail");
    assert_ne!(error.kind(), io::ErrorKind::NotFound);

    let remaining: Vec<_> = std::fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(remaining, vec![target.file_name().unwrap().to_owned()]);
}

#[test]
fn replace_removes_the_temporary_file_when_rename_fails() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target-is-a-folder");
    std::fs::create_dir(&target).unwrap();

    let error = replace(&target, b"payload")
        .expect_err("replacing an existing folder with a file must fail");
    assert_ne!(error.kind(), io::ErrorKind::NotFound);

    let remaining: Vec<_> = std::fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(remaining, vec![target.file_name().unwrap().to_owned()]);
}

/// A reader holding the target open while `replace` rewrites it reads the old
/// bytes whole and never blocks the replacement: on Windows, `std::fs::rename`
/// uses POSIX rename semantics (`FILE_RENAME_FLAG_POSIX_SEMANTICS`), whereas
/// `NamedTempFile::persist`'s `MoveFileExW` is refused with `Access is denied`
/// (#3515). Skipped under Wine (`ci/windows/skips.toml`, issue 1590).
#[test]
fn replace_while_a_reader_holds_the_target_open_never_cuts_the_read() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("configuration.toml");
    let before = b"version = \"0.1\"\n\n[settings]\nlog.level = \"info\"\n";
    let after = b"version = \"0.1\"\n\n[settings]\nlog.level = \"trace\"\n";
    replace(&path, before).unwrap();

    let mut reading = std::fs::File::open(&path).unwrap();
    let mut begun = [0_u8; 10];
    reading.read_exact(&mut begun).unwrap();

    replace(&path, after).unwrap();

    let mut read = begun.to_vec();
    reading.read_to_end(&mut read).unwrap();
    assert_eq!(read, before);
    assert_eq!(std::fs::read(&path).unwrap(), after);

    let remaining: Vec<_> = std::fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(remaining, vec![path.file_name().unwrap().to_owned()]);
}

#[cfg(unix)]
#[test]
fn replace_preserves_owner_only_permissions_on_unix() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("secret.toml");
    std::fs::write(&path, b"old").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    replace(&path, b"new").unwrap();

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
}

#[test]
fn create_and_replace_creates_missing_parents_and_replaces_atomically() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("nested").join("dir").join("state.json");

    create_and_replace(&path, b"first").unwrap();
    create_and_replace(&path, b"second").unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), b"second");
    let entries: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![path.file_name().unwrap().to_owned()]);
}

#[cfg(unix)]
#[test]
fn replace_with_mode_strips_setuid_and_setgid_bits() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("bin").join("helper");

    replace_with_mode(&path, b"elf", 0o6755).unwrap();

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o755);
    assert_eq!(std::fs::read(&path).unwrap(), b"elf");
}

#[test]
fn copy_atomic_copies_bytes_and_leaves_no_partial_file() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("old.toml");
    let target = root.path().join("next").join("new.toml");
    std::fs::write(&source, b"payload").unwrap();

    copy_atomic(&source, &target).unwrap();

    assert_eq!(std::fs::read(&source).unwrap(), b"payload");
    assert_eq!(std::fs::read(&target).unwrap(), b"payload");
    let entries: Vec<_> = std::fs::read_dir(target.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![target.file_name().unwrap().to_owned()]);
}
