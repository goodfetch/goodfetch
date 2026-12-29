//! The versioned copies of executables a Daemon runs from (ADRs 0024 and
//! 0098): a Product's executable, copied into the Browser cache under the
//! kind `executable_copy`, named by its Product and its Product version and
//! the start of its file's digest, so an update of the package never
//! replaces the file a running Daemon runs from, which Windows forbids. Its
//! entry in the list of installed executables pins it, and the Daemon holds
//! it under a shared lock while it runs, so the clean-up deletes it only
//! once nothing uses it. Read and written by blocking calls, which an
//! executable makes before its runtime starts.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind, BrowserCacheEntry};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::formats::BROWSER_CACHE;

use super::HeldArtifact;
use super::artifact::{file_digest, single_file_tree_digest};
use super::record;
use super::store::{self, Locking, Read};

/// How many hex digits of the file's digest a copy's build ID carries.
const DIGEST_DIGITS: usize = 16;

/// A versioned copy in the Browser cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutableCopy {
    /// Its artifact.
    pub id: ArtifactId,
    /// The copied executable's path, which the Daemon runs.
    pub executable: PathBuf,
}

/// The versioned copy of the executable at `source`, `product`'s at
/// `version`, in the cache at `root`: the one there when its files are
/// whole, otherwise copied there now, installed and used at `now`.
///
/// # Errors
///
/// When the executable cannot be read, or the cache cannot be written.
pub fn place_executable_copy(
    root: &Path,
    source: &Path,
    product: Product,
    version: &ProductVersion,
    now: jiff::Timestamp,
) -> io::Result<ExecutableCopy> {
    let name = source
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "an executable is a file"))?
        .to_owned();
    let name_str = name
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "a file name is not UTF-8"))?;
    let source_before = record::stat_target(source)?;
    let source_digest = file_digest(source)?;
    let hex = source_digest.hex();
    let id = ArtifactId {
        kind: ArtifactKind::ExecutableCopy,
        name: product.executable_name().to_owned(),
        build: format!("{version}-{}", &hex[..DIGEST_DIGITS.min(hex.len())]),
    };
    let folder = store::entry_folder(root, &id);
    let executable = store::files(&folder).join(&name);
    match store::read_entry(&folder, &id) {
        Read::Entry(entry) => {
            let existing_files = store::files(&folder);
            let record_matches = record::walk_stats(&existing_files).is_ok_and(|current| {
                record::read(&folder).is_some_and(|saved| saved.matches(&entry.digest, &current))
            });
            if record_matches {
                return Ok(ExecutableCopy { id, executable });
            }
            if let Ok((found, stats)) = record::digest_with_stats(&existing_files)
                && found.to_string() == entry.digest
            {
                if let Some(stats) = stats {
                    let _ = record::write(&folder, &entry.digest, stats);
                }
                return Ok(ExecutableCopy { id, executable });
            }
            store::delete(root, &folder, None)?.gone(&folder)?;
        }
        Read::Absent => {}
        // An entry it cannot read is never touched: this engine cannot
        // make the copy there, so it says so.
        Read::Unreadable => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} holds an entry this engine cannot read",
                    folder.display()
                ),
            ));
        }
    }
    let partial = store::partial(root)?;
    let files = store::files(partial.path());
    #[expect(
        clippy::disallowed_methods,
        reason = "an executable places its copy before its runtime starts"
    )]
    fs::create_dir_all(&files)?;
    let destination = files.join(&name);
    // `fs::copy` keeps the executable's permissions.
    #[expect(
        clippy::disallowed_methods,
        reason = "an executable places its copy before its runtime starts"
    )]
    fs::copy(source, &destination)?;
    let source_unchanged = record::stat_target(source)
        .ok()
        .zip(record::stat_target(&destination).ok())
        .is_some_and(|(source_after, dest_stat)| {
            source_after == source_before && dest_stat.size == source_before.size
        });
    let (digest, stats) = if source_unchanged {
        (
            single_file_tree_digest(name_str, source_digest),
            record::walk_stats(&files).ok(),
        )
    } else {
        record::digest_with_stats(&files)?
    };
    let digest_text = digest.to_string();
    if let Some(stats) = stats {
        record::write(partial.path(), &digest_text, stats)?;
    }
    let entry = BrowserCacheEntry {
        format_version: BROWSER_CACHE.version,
        artifact: id.clone(),
        digest: digest_text,
        installed_at: SystemTime::from(now),
        used_at: SystemTime::from(now),
    };
    store::install(root, partial, &id, &entry)?;
    Ok(ExecutableCopy { id, executable })
}

/// Whether the cache at `root` holds `id` in an entry this engine reads.
pub fn entry_present(root: &Path, id: &ArtifactId) -> bool {
    let folder = store::entry_folder(root, id);
    matches!(store::read_entry(&folder, id), Read::Entry(_)) && store::files(&folder).is_dir()
}

/// The copy `id` in the cache at `root`, held under a shared lock while a
/// Daemon runs from it; `None` when it is not there or a deletion holds it.
///
/// # Errors
///
/// When its lock cannot be opened.
pub fn hold(root: &Path, id: &ArtifactId) -> io::Result<Option<HeldArtifact>> {
    let folder = store::entry_folder(root, id);
    Ok(match store::lock_shared(&folder)? {
        Locking::Taken(lock) => Some(HeldArtifact {
            folder,
            _lock: Some(lock),
        }),
        Locking::Held | Locking::Missing => None,
    })
}
