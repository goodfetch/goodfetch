//! Per-parent-directory durability state for [`super::CrashVfs`]: models
//! unsynced `create`, `rename`, and `unlink` directory mutations so a power cut
//! drops or reverts them unless the parent directory was synced (ALICE, Pillai
//! et al. OSDI '14).

use std::collections::BTreeMap;

use chacha20::ChaCha20Rng;

use super::draw;

/// An inode backing one file's bytes, independent of the directory entry names
/// that point to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct InodeId(pub(super) u64);

/// One directory's unsynced metadata mutations at a crash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashedDirectory {
    /// The normalized parent directory path (`""` for bare relative names).
    pub path: String,
    /// How many directory mutations (`create`, `rename`, `unlink`) were unsynced.
    pub unsynced: usize,
    /// Which of them landed.
    pub landed: LandedDir,
}

/// Which unsynced directory mutations of a parent directory landed, numbered
/// from 0 in the order they were made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandedDir {
    /// All of them (a process crash).
    All,
    /// None of them: every unsynced `create`, `rename`, and `unlink` reverted.
    None,
    /// Only the first `count` mutations landed (strictly fewer than `unsynced`).
    Prefix {
        /// How many leading directory mutations landed.
        count: usize,
    },
    /// A reordered subset of mutations landed, omitting at least one.
    Reordered {
        /// The indices of the mutations that landed.
        changes: Vec<usize>,
    },
}

/// One parent directory's durable and live entry tables plus its unsynced
/// metadata journal.
#[derive(Debug, Default)]
pub(super) struct Directory {
    /// Entries durable as of the last parent-directory sync (or process crash).
    pub(super) durable: BTreeMap<String, InodeId>,
    /// Live entries visible to the running instance.
    pub(super) current: BTreeMap<String, InodeId>,
    /// Unsynced `create`, `rename`, and `unlink` mutations since the last sync.
    pub(super) unsynced: Vec<DirChange>,
}

impl Directory {
    /// Makes all live entries in this directory durable and clears the journal.
    pub(super) fn sync(&mut self) {
        self.durable.clone_from(&self.current);
        self.unsynced.clear();
    }

    /// Lands the directory mutations a crash let through onto `durable`, which
    /// then becomes what the next instance observes.
    pub(super) fn land(&mut self, landed: &LandedDir) {
        match landed {
            LandedDir::All => self.durable.clone_from(&self.current),
            LandedDir::None => {}
            LandedDir::Prefix { count } => {
                for change in &self.unsynced[..*count] {
                    change.apply(&mut self.durable);
                }
            }
            LandedDir::Reordered { changes } => {
                for index in changes {
                    self.unsynced[*index].apply(&mut self.durable);
                }
            }
        }
        self.current.clone_from(&self.durable);
        self.unsynced.clear();
    }
}

/// One unsynced directory-entry mutation within a single parent directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DirChange {
    Create { name: String, inode: InodeId },
    Rename { from: String, to: String },
    Unlink { name: String },
}

impl DirChange {
    fn apply(&self, entries: &mut BTreeMap<String, InodeId>) {
        match self {
            Self::Create { name, inode } => {
                entries.insert(name.clone(), *inode);
            }
            Self::Rename { from, to } => {
                if let Some(inode) = entries.remove(from) {
                    entries.insert(to.clone(), inode);
                }
            }
            Self::Unlink { name } => {
                entries.remove(name);
            }
        }
    }
}

/// Which of a directory's `count` unsynced mutations a power cut lands, drawn
/// deterministically from `stream`: none, a strict prefix, or a reordered
/// subset, never all of them.
pub(super) fn draw_landed_dir(stream: &mut ChaCha20Rng, count: usize) -> LandedDir {
    debug_assert!(count > 0);
    if count == 1 {
        return LandedDir::None;
    }
    match draw(stream, 3) {
        0 => LandedDir::None,
        1 => LandedDir::Prefix {
            count: draw(stream, count),
        },
        _ => {
            let lost = draw(stream, count);
            let changes = (0..count)
                .filter(|change| *change != lost && draw(stream, 2) == 1)
                .collect();
            LandedDir::Reordered { changes }
        }
    }
}

/// Whether `character` is a Unix or Windows path separator.
fn is_separator(character: char) -> bool {
    matches!(character, '/' | '\\')
}

/// Whether `prefix` is a two-character Windows drive specifier such as `C:`.
fn is_windows_drive(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Splits `path` into its normalized parent directory and entry name,
/// handling both Unix (`/`) and Windows (`\`) separators on every OS.
pub(super) fn split_parent(path: &str) -> (String, String) {
    let trimmed = strip_trailing_separators(path);
    match trimmed.rfind(is_separator) {
        None => (String::new(), trimmed.to_owned()),
        Some(0) => (trimmed[..1].to_owned(), trimmed[1..].to_owned()),
        Some(index) => {
            let raw_parent = &trimmed[..index];
            let name = trimmed[index + 1..].to_owned();
            let parent = if is_windows_drive(raw_parent) {
                trimmed[..=index].to_owned()
            } else {
                normalize_dir(raw_parent)
            };
            (parent, name)
        }
    }
}

/// Normalizes a parent directory path so `"."` and `""` name the same root
/// working directory and trailing Unix or Windows separators do not create
/// distinct directory keys (while preserving `/` and Windows drive roots such
/// as `C:\`).
pub(super) fn normalize_dir(dir: &str) -> String {
    let trimmed = strip_trailing_separators(dir);
    if trimmed.is_empty() || trimmed == "." {
        String::new()
    } else {
        trimmed.to_owned()
    }
}

/// Strips trailing `/` and `\` while preserving a root prefix (`/`, `\`, `C:\`, `C:/`).
fn strip_trailing_separators(path: &str) -> &str {
    let stripped = path.trim_end_matches(is_separator);
    if stripped.is_empty() && !path.is_empty() {
        // Pure root separator(s): preserve the first separator.
        &path[..1]
    } else if is_windows_drive(stripped) && stripped.len() < path.len() {
        // Windows drive root (`C:\` or `C:/`): preserve one trailing separator.
        &path[..=stripped.len()]
    } else {
        stripped
    }
}

/// Reconstructs a path from its normalized parent directory and entry name,
/// preserving Windows `\` separators when `dir` uses them.
pub(super) fn join_path(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else if dir.ends_with(is_separator) {
        format!("{dir}{name}")
    } else {
        let separator = if dir.contains('\\') { '\\' } else { '/' };
        format!("{dir}{separator}{name}")
    }
}
