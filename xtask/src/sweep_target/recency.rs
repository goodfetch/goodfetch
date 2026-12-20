//! How recently a build read what the free-space sweep may remove: when a
//! file's times prove no build read it since a moment under `relatime`,
//! which files a run re-arms, and the order and the stop of what goes under
//! the line.

use std::fs::Metadata;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::Result;

use super::{AccessTimeMode, RELATIME_LAG, Swept};

/// A file's times, as the free-space sweep reads them.
#[derive(Clone, Copy, Debug)]
pub(super) struct Times {
    pub(super) accessed: SystemTime,
    pub(super) modified: SystemTime,
    /// The last change of the file or of its metadata.
    pub(super) changed: SystemTime,
}

impl Times {
    pub(super) fn of(metadata: &Metadata) -> Result<Self> {
        Ok(Self {
            accessed: metadata.accessed()?,
            modified: metadata.modified()?,
            changed: changed(metadata)?,
        })
    }

    /// Whether no process has read or written the file since `since`, as
    /// `relatime` records reads: a read moves the access time when it is no
    /// later than the last change (when `mode` is [`AccessTimeMode::CtimeRearm`]),
    /// or a day old.
    pub(super) fn unread_since(self, since: SystemTime, mode: AccessTimeMode) -> bool {
        // Unread since its last change, which came before `since`. Only valid
        // when the file system updates `atime` on reads while `atime <= ctime`;
        // default macOS APFS ignores `ctime`, so `atime < ctime` does not prove
        // unread there.
        let armed = mode == AccessTimeMode::CtimeRearm
            && self.accessed < self.changed
            && self.changed <= since;
        // Any read since `since` would have found the access time a day old.
        let lagged = since
            .checked_sub(RELATIME_LAG)
            .is_some_and(|lag| self.accessed.max(self.modified) < lag);
        armed || lagged
    }

    /// Whether a read since the last change left the access time where the
    /// next read may not move it for a day (only actionable when `mode`
    /// supports `ctime` re-arming).
    pub(super) fn needs_rearm(self, mode: AccessTimeMode) -> bool {
        mode == AccessTimeMode::CtimeRearm && self.accessed >= self.changed
    }
}

/// What kind of removable artifact a [`Candidate`] represents, so deletion can
/// re-stat recency under its profile lock before unlinking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CandidateKind {
    /// A build unit indexed in the sweep's fingerprints table.
    Unit(usize),
    /// A hashed artifact with no matching fingerprint folder.
    Orphan,
    /// A crate's `incremental/<crate>` folder.
    Incremental,
}

/// What the free-space sweep may remove: a unit's hashed files, then its
/// fingerprint, or a file with no unit, or an incremental folder.
#[derive(Debug)]
pub(super) struct Candidate {
    /// When a build last read it, as far as the file system tells.
    pub(super) last: SystemTime,
    /// Its target's index.
    pub(super) target: usize,
    /// Its profile's index in the sweep's scanned profile list.
    pub(super) profile: usize,
    pub(super) paths: Vec<PathBuf>,
    /// What kind of candidate this is (unit fingerprint, orphan file, or incremental dir).
    pub(super) kind: CandidateKind,
}

/// Takes `candidates`, least recently read first, each while `under_line`
/// says its target's file system is still under the line.
pub(super) fn least_read_first(
    candidates: &mut [Candidate],
    mut under_line: impl FnMut(usize, &[Swept]) -> Result<bool>,
    mut take: impl FnMut(&Candidate, &mut [Swept]) -> Result<()>,
    swept: &mut [Swept],
) -> Result<()> {
    candidates.sort_by_key(|candidate| candidate.last);
    for candidate in candidates.iter() {
        if under_line(candidate.target, swept)? {
            take(candidate, swept)?;
        }
    }
    Ok(())
}

/// The last change of a file or of its metadata.
#[cfg(unix)]
fn changed(metadata: &Metadata) -> Result<SystemTime> {
    use std::os::unix::fs::MetadataExt as _;
    use std::time::Duration;

    use anyhow::Context as _;

    let seconds = u64::try_from(metadata.ctime()).context("a change before 1970")?;
    let nanos = u32::try_from(metadata.ctime_nsec()).context("a change's nanoseconds")?;
    Ok(SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos))
}

#[cfg(windows)]
fn changed(metadata: &Metadata) -> Result<SystemTime> {
    use anyhow::Context as _;

    metadata
        .modified()
        .context("reading a file's modification time")
}

#[cfg(not(any(unix, windows)))]
fn changed(_metadata: &Metadata) -> Result<SystemTime> {
    anyhow::bail!("--free-gb reads a file's last change, which only a Unix or Windows host gives")
}

#[cfg(test)]
mod tests;
