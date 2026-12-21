//! Crash dumps (ADR 0074): the folder in a test's Goodfetch home where a
//! browser it launches writes its crash dumps, and the files a crash left
//! there, which fail the test at teardown.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// The variable of the environment map naming the crash-dump folder:
/// Chromium's own, which its crash reporter reads on every desktop OS in
/// place of its default folder.
pub const CRASH_DUMP_VARIABLE: &str = "BREAKPAD_DUMP_LOCATION";

/// The crash-dump folder's name inside the Goodfetch home.
pub(crate) const FOLDER: &str = "crash-dumps";

/// The panic payload of a test whose crash-dump folder held files at
/// teardown: a launched browser crashed.
#[derive(Debug, PartialEq, Eq)]
pub struct CrashDumps {
    /// Every file in the folder and its subfolders, sorted.
    pub dumps: Vec<PathBuf>,
}

impl fmt::Display for CrashDumps {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "crash dumps in the test's crash-dump folder, so a browser it launched crashed (ADR 0074):"
        )?;
        for dump in &self.dumps {
            write!(formatter, " {}", dump.display())?;
        }
        Ok(())
    }
}

/// Root-level Crashpad database bookkeeping files that Chromium creates
/// whenever Crashpad runs, crash or no crash (`settings.dat` on all desktop
/// OSes, `metadata` on Windows `CrashReportDatabaseWin`, and root DB lock
/// files). Never matches files inside report subfolders (`reports/`,
/// `pending/`, `completed/`, `new/`, `attachments/`) or `*.dmp` files.
fn is_crashpad_bookkeeping(root: &Path, path: &Path) -> bool {
    if path.parent() != Some(root) {
        return false;
    }
    let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
        return false;
    };
    matches!(name, "settings.dat" | "metadata" | "lock")
        || path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
}

/// Every file in `folder` and its subfolders, sorted, except Crashpad's own
/// root database bookkeeping; none when the folder is gone.
pub(crate) fn find(folder: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dumps = Vec::new();
    let mut folders = vec![folder.to_owned()];
    while let Some(current) = folders.pop() {
        let entries = match std::fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                folders.push(path);
            } else if !is_crashpad_bookkeeping(folder, &path) {
                dumps.push(path);
            }
        }
    }
    dumps.sort();
    Ok(dumps)
}

#[cfg(test)]
mod tests {
    use super::find;

    #[test]
    fn ignores_crashpad_root_bookkeeping_files_with_empty_report_folders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["settings.dat", "metadata", "lock", "settings.dat.lock"] {
            std::fs::write(root.join(name), "bookkeeping").unwrap();
        }
        for subdir in ["reports", "new", "pending", "completed", "attachments"] {
            std::fs::create_dir(root.join(subdir)).unwrap();
        }

        assert_eq!(find(root).unwrap(), Vec::<std::path::PathBuf>::new());
    }

    #[test]
    fn fails_closed_on_actual_dumps_and_any_file_in_report_subfolders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("settings.dat"), "bookkeeping").unwrap();
        std::fs::write(root.join("metadata"), "bookkeeping").unwrap();

        let root_dump = root.join("renderer.dmp");
        std::fs::write(&root_dump, "dump").unwrap();

        let mut expected = vec![root_dump];
        for (subdir, file) in [
            ("reports", "abc.dmp"),
            ("reports", "metadata"),
            ("pending", "def.dmp"),
            ("completed", "ghi.dmp"),
            ("new", "jkl.dmp"),
            ("attachments", "extra.bin"),
        ] {
            let path = root.join(subdir).join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "crash-artifact").unwrap();
            expected.push(path);
        }
        expected.sort();

        assert_eq!(find(root).unwrap(), expected);
    }

    #[test]
    fn returns_empty_when_folder_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");

        assert_eq!(find(&missing).unwrap(), Vec::<std::path::PathBuf>::new());
    }
}
