//! A failure companion can explain a missing reply but provides no work or launch evidence.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read as _};
use std::path::Path;

use serde::Deserialize;

const MAX_BYTES: u64 = 256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StagehandFailure {
    phase: String,
    reason: String,
    spawn_observed: bool,
    cleanup_failed: bool,
}

impl StagehandFailure {
    fn diagnostic(&self) -> Option<String> {
        let Self {
            phase,
            reason,
            spawn_observed,
            cleanup_failed,
        } = self;
        match (phase.as_str(), reason.as_str()) {
            ("launch" | "create", "sdk_init_timeout")
            | (
                "setup" | "launch" | "create" | "page" | "navigation" | "close",
                "job_deadline" | "exception",
            ) => Some(format!(
                "stagehand phase={phase} reason={reason} spawn_observed={spawn_observed} cleanup_failed={cleanup_failed}"
            )),
            _ => None,
        }
    }
}

pub(super) fn stagehand(out: &Path) -> Option<String> {
    // The adapter has exited. Only use the exact sibling of an absent reply
    // in the controller's private scratch directory.
    if !out.parent()?.symlink_metadata().ok()?.is_dir()
        || out.symlink_metadata().err()?.kind() != ErrorKind::NotFound
    {
        return None;
    }
    let path = out.with_added_extension("failure.json");
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file() || !(1..=MAX_BYTES).contains(&metadata.len()) {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.len() != metadata.len() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if opened.nlink() != 1 || opened.dev() != metadata.dev() || opened.ino() != metadata.ino() {
            return None;
        }
    }
    let mut json = String::new();
    let size = file.take(MAX_BYTES + 1).read_to_string(&mut json).ok()?;
    // Serde also accepts positional arrays for structs. The companion is an object.
    if size as u64 != opened.len() || !json.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str::<StagehandFailure>(&json)
        .ok()?
        .diagnostic()
}
