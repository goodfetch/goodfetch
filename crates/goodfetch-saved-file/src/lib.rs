//! The operating-system part of a Saved file (ADR 0116), which is written
//! whole or not at all: the hidden temporary file a save writes beside its
//! path and renames over it, the folder sync that keeps its name, and the
//! reason and OS code a failed write reports. Each side keeps its own
//! errors over it: the engine's for a kept file, Collie's client crate's
//! for the bytes a Daemon streams.
//!
//! Its own crate because the compiler must keep one implementation on both
//! sides of a dependency direction (STYLE.md, reason 2): the engine and
//! Collie's client crate each save a file, and the client never links the
//! engine.

mod bundle;
mod failure;
mod folder;
mod partial;
mod path;

pub use bundle::{
    FOLDER_BUNDLE_MAGIC, FOLDER_BUNDLE_MAX_PATH_BYTES, FolderBundleDecoder,
    unpack_bundle_to_folder, write_bundle_entry, write_bundle_header, write_bundle_trailer,
};
pub use failure::{blames_path, os_code, reason_for_path, reason_of, unix_code};
pub use folder::{FolderError, PartialFolder, StagedFile};
pub use partial::{PartialSave, persist, sync_folder};
pub use path::{PathIssue, PathShape, check_path, is_windows_device_name};
