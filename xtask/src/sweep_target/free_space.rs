//! Free-space target sweeping (`--free-gb`) with per-profile lazy locking,
//! global cross-target LRU ordering, re-stat verification under lock, and
//! per-profile `relatime` re-arming (spec #4542 / ticket #4544).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, FileTimes};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, Result};

use super::recency::{Candidate, CandidateKind, Times, least_read_first};
use super::{
    HASHED, Swept, device, find_profiles, free_bytes, hash_of, last_written_if_present, lock,
    records_access_times, remove_if_present, sorted_entries_if_present,
};

/// A unit's fingerprint folder and its files, which the sweep re-arms
/// unless it removes the unit.
struct Fingerprint {
    profile: usize,
    folder: PathBuf,
    files: Vec<(PathBuf, Times)>,
    removed: bool,
}

/// Result of re-statting a candidate under its profile lock right before
/// deletion.
enum Evictability {
    Evictable,
    Fresh,
    Vanished,
}

/// Removes, from each of `targets`, while its file system has less than
/// `line` bytes free as `free` reads them, the units, hashed files with no
/// fingerprint and incremental folders no build has read since `since`, the
/// least recently read first; then re-arms the units each kept. Each
/// target's sweep comes with its free bytes once done (estimated, with
/// `dry_run`, which removes and re-arms nothing), or none for a target that
/// is no folder.
pub(crate) fn sweep_to_line(
    targets: &[PathBuf],
    line: u64,
    since: SystemTime,
    leave: &[String],
    dry_run: bool,
) -> Result<Vec<(Swept, Option<u64>)>> {
    sweep_to_line_with_free(targets, line, since, leave, dry_run, free_bytes)
}

struct ScanResult {
    profiles: Vec<(usize, PathBuf)>,
    candidates: Vec<Candidate>,
    fingerprints: Vec<Fingerprint>,
    devices: Vec<Option<u64>>,
    start: Vec<u64>,
}

/// Phase 1: lock-free scan across all targets with a quick non-blocking probe
/// per profile to skip profiles currently held by an active build.
fn scan_targets(
    targets: &[PathBuf],
    since: SystemTime,
    leave: &[String],
    read_free_bytes: &impl Fn(&Path) -> Result<u64>,
    swept: &mut [Swept],
) -> Result<ScanResult> {
    let mut profiles: Vec<(usize, PathBuf)> = Vec::new();
    let mut candidates = Vec::new();
    let mut fingerprints = Vec::new();
    let mut devices = Vec::new();
    let mut start = Vec::new();
    for (index, target) in targets.iter().enumerate() {
        if !target.is_dir() {
            devices.push(None);
            start.push(0);
            continue;
        }
        records_access_times(target)?;
        devices.push(Some(device(target)?));
        start.push(read_free_bytes(target)?);
        let mut target_profiles = Vec::new();
        find_profiles(target, 0, leave, &mut target_profiles)?;
        for profile in target_profiles {
            match lock(&profile)? {
                Ok(probe_locks) => {
                    drop(probe_locks);
                    let profile_idx = profiles.len();
                    profiles.push((index, profile.clone()));
                    list_profile(
                        &profile,
                        index,
                        profile_idx,
                        since,
                        &mut candidates,
                        &mut fingerprints,
                    )?;
                }
                Err(reason) => swept[index].skipped.push((profile, reason)),
            }
        }
    }
    Ok(ScanResult {
        profiles,
        candidates,
        fingerprints,
        devices,
        start,
    })
}

/// Like [`sweep_to_line`], with an injected free-space reader so callers such
/// as `gate::target_pool` can test low-disk multi-slot sweeping deterministically.
pub(crate) fn sweep_to_line_with_free(
    targets: &[PathBuf],
    line: u64,
    since: SystemTime,
    leave: &[String],
    dry_run: bool,
    read_free_bytes: impl Fn(&Path) -> Result<u64>,
) -> Result<Vec<(Swept, Option<u64>)>> {
    let mut swept: Vec<Swept> = targets.iter().map(|_| Swept::default()).collect();
    let ScanResult {
        profiles,
        mut candidates,
        mut fingerprints,
        devices,
        start,
    } = scan_targets(targets, since, leave, &read_free_bytes, &mut swept)?;
    // A dry run removes nothing, so its free bytes are those it started
    // with plus what it would have removed on the same file system.
    let free_now = |target: usize, swept: &[Swept]| -> Result<u64> {
        if !dry_run {
            return read_free_bytes(&targets[target]);
        }
        let would = (0..targets.len())
            .filter(|other| devices[*other] == devices[target])
            .map(|other| swept[other].bytes)
            .sum::<u64>();
        Ok(start[target].saturating_add(would))
    };
    // Phase 2: delete in global cross-target LRU order, holding at most one
    // profile's Cargo lock at a time and re-statting under lock before unlinking.
    let mut active_lock: Option<(usize, Vec<File>)> = None;
    let mut skipped_profiles: BTreeSet<usize> = BTreeSet::new();
    least_read_first(
        &mut candidates,
        |target, swept| Ok(free_now(target, swept)? < line),
        |candidate, swept| {
            if skipped_profiles.contains(&candidate.profile) {
                return Ok(());
            }
            if active_lock
                .as_ref()
                .is_none_or(|(held_idx, _)| *held_idx != candidate.profile)
            {
                // Release the previous profile's lock before acquiring the next
                // so at most one profile lock is ever held at once.
                active_lock = None;
                let profile_path = &profiles[candidate.profile].1;
                match lock(profile_path)? {
                    Ok(locks) => active_lock = Some((candidate.profile, locks)),
                    Err(reason) => {
                        swept[candidate.target]
                            .skipped
                            .push((profile_path.clone(), reason));
                        skipped_profiles.insert(candidate.profile);
                        return Ok(());
                    }
                }
            }
            let profile_path = &profiles[candidate.profile].1;
            match candidate_still_evictable(candidate, profile_path, &fingerprints, since)? {
                Evictability::Evictable => {}
                Evictability::Fresh => return Ok(()),
                Evictability::Vanished => {
                    if let CandidateKind::Unit(unit) = candidate.kind {
                        fingerprints[unit].removed = true;
                    }
                    return Ok(());
                }
            }
            let target = &mut swept[candidate.target];
            for path in &candidate.paths {
                remove_if_present(path, dry_run, target)?;
            }
            if let CandidateKind::Unit(unit) = candidate.kind {
                let fingerprint = &mut fingerprints[unit];
                remove_if_present(&fingerprint.folder, dry_run, target)?;
                fingerprint.removed = true;
                target.units += 1;
            }
            Ok(())
        },
        &mut swept,
    )?;
    drop(active_lock);
    // Phase 3: re-arm kept units, acquiring each profile's Cargo lock only for
    // profiles that actually need re-arming (and never holding more than one).
    rearm_kept_profiles(
        &profiles,
        &fingerprints,
        &skipped_profiles,
        dry_run,
        &mut swept,
    )?;
    let mut ended = Vec::new();
    for (index, device) in devices.iter().enumerate() {
        ended.push(match device {
            Some(_) => Some(free_now(index, &swept)?),
            None => None,
        });
    }
    Ok(swept.into_iter().zip(ended).collect())
}

fn rearm_kept_profiles(
    profiles: &[(usize, PathBuf)],
    fingerprints: &[Fingerprint],
    skipped_profiles: &BTreeSet<usize>,
    dry_run: bool,
    swept: &mut [Swept],
) -> Result<()> {
    let mut kept_by_profile: BTreeMap<usize, Vec<&Fingerprint>> = BTreeMap::new();
    for fingerprint in fingerprints
        .iter()
        .filter(|unit| !unit.removed && !skipped_profiles.contains(&unit.profile))
    {
        kept_by_profile
            .entry(fingerprint.profile)
            .or_default()
            .push(fingerprint);
    }
    for (profile_idx, kept_units) in kept_by_profile {
        let (target_idx, ref profile_path) = profiles[profile_idx];
        let any_needs_rearm = kept_units
            .iter()
            .any(|unit| unit.files.iter().any(|(_, times)| times.needs_rearm()));
        if dry_run || !any_needs_rearm {
            let target = &mut swept[target_idx];
            target.kept += kept_units.len();
            if any_needs_rearm {
                target.rearmed += kept_units
                    .iter()
                    .filter(|unit| unit.files.iter().any(|(_, times)| times.needs_rearm()))
                    .count();
            }
            continue;
        }
        match lock(profile_path)? {
            Ok(locks) => {
                let target = &mut swept[target_idx];
                for fingerprint in kept_units {
                    target.kept += 1;
                    if fingerprint
                        .files
                        .iter()
                        .any(|(_, times)| times.needs_rearm())
                        && rearm(fingerprint)?
                    {
                        target.rearmed += 1;
                    }
                }
                drop(locks);
            }
            Err(reason) => {
                swept[target_idx]
                    .skipped
                    .push((profile_path.clone(), reason));
            }
        }
    }
    Ok(())
}

/// Re-stats `candidate` under its profile lock to confirm no concurrent build
/// touched it between the lock-free scan and eviction.
fn candidate_still_evictable(
    candidate: &Candidate,
    profile: &Path,
    fingerprints: &[Fingerprint],
    since: SystemTime,
) -> Result<Evictability> {
    match candidate.kind {
        CandidateKind::Unit(unit) => {
            let folder = &fingerprints[unit].folder;
            let folder_meta = match std::fs::symlink_metadata(folder) {
                Ok(meta) => meta,
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    return Ok(Evictability::Vanished);
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", folder.display()));
                }
            };
            if folder_meta.modified()? >= since {
                return Ok(Evictability::Fresh);
            }
            let Some(entries) = sorted_entries_if_present(folder)? else {
                return Ok(Evictability::Vanished);
            };
            for file in entries {
                let meta = match std::fs::symlink_metadata(&file) {
                    Ok(meta) => meta,
                    Err(error) if error.kind() == ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(error).with_context(|| format!("reading {}", file.display()));
                    }
                };
                if !Times::of(&meta)?.unread_since(since) {
                    return Ok(Evictability::Fresh);
                }
            }
            Ok(Evictability::Evictable)
        }
        CandidateKind::Orphan => {
            let Some(path) = candidate.paths.first() else {
                return Ok(Evictability::Vanished);
            };
            if let Err(error) = std::fs::symlink_metadata(path) {
                if error.kind() == ErrorKind::NotFound {
                    return Ok(Evictability::Vanished);
                }
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
            if let Some(hash) = hash_of(path)
                && let Some(entries) = sorted_entries_if_present(&profile.join(".fingerprint"))?
                && entries
                    .iter()
                    .any(|entry| hash_of(entry).is_some_and(|fp_hash| fp_hash == hash))
            {
                return Ok(Evictability::Fresh);
            }
            Ok(Evictability::Evictable)
        }
        CandidateKind::Incremental => {
            let Some(folder) = candidate.paths.first() else {
                return Ok(Evictability::Vanished);
            };
            match last_written_if_present(folder)? {
                None => Ok(Evictability::Vanished),
                Some(last) if last < since => Ok(Evictability::Evictable),
                Some(_) => Ok(Evictability::Fresh),
            }
        }
    }
}

/// Lists the free-space sweep's candidates in `profile`, of target `target`,
/// and every unit's fingerprint. Tolerates entries disappearing concurrently
/// because the scan runs lock-free.
fn list_profile(
    profile: &Path,
    target: usize,
    profile_idx: usize,
    since: SystemTime,
    candidates: &mut Vec<Candidate>,
    fingerprints: &mut Vec<Fingerprint>,
) -> Result<()> {
    // Each unit's hash, with its candidate's index when no build read it
    // since `since`.
    let mut units: BTreeMap<String, Option<usize>> = BTreeMap::new();
    let Some(fp_folders) = sorted_entries_if_present(&profile.join(".fingerprint"))? else {
        return Ok(());
    };
    for folder in fp_folders {
        let Some(hash) = hash_of(&folder) else {
            continue;
        };
        // The folder's own change too: Cargo makes it before the unit's
        // compile and writes the fingerprint after.
        let made = match std::fs::symlink_metadata(&folder) {
            Ok(meta) => meta.modified()?,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", folder.display()));
            }
        };
        let Some(fp_files) = sorted_entries_if_present(&folder)? else {
            continue;
        };
        let mut last = made;
        let mut unread = made < since;
        let mut files = Vec::new();
        for file in fp_files {
            let meta = match std::fs::symlink_metadata(&file) {
                Ok(meta) => meta,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", file.display()));
                }
            };
            let times = Times::of(&meta)?;
            last = last.max(times.accessed).max(times.modified);
            unread &= times.unread_since(since);
            files.push((file, times));
        }
        let hash = hash.to_owned();
        fingerprints.push(Fingerprint {
            profile: profile_idx,
            folder,
            files,
            removed: false,
        });
        let candidate = unread.then(|| {
            candidates.push(Candidate {
                last,
                target,
                profile: profile_idx,
                paths: Vec::new(),
                kind: CandidateKind::Unit(fingerprints.len() - 1),
            });
            candidates.len() - 1
        });
        units.insert(hash, candidate);
    }
    for folder in HASHED {
        let folder = profile.join(folder);
        let Some(entries) = sorted_entries_if_present(&folder)? else {
            continue;
        };
        for entry in entries {
            let Some(hash) = hash_of(&entry) else {
                continue;
            };
            match units.get(hash) {
                Some(Some(candidate)) => candidates[*candidate].paths.push(entry),
                Some(None) => {}
                // Cargo never takes a file with no fingerprint as fresh.
                None => candidates.push(Candidate {
                    last: SystemTime::UNIX_EPOCH,
                    target,
                    profile: profile_idx,
                    paths: vec![entry],
                    kind: CandidateKind::Orphan,
                }),
            }
        }
    }
    let incremental = profile.join("incremental");
    if let Some(entries) = sorted_entries_if_present(&incremental)? {
        for folder in entries {
            let Some(last) = last_written_if_present(&folder)? else {
                continue;
            };
            if last < since {
                candidates.push(Candidate {
                    last,
                    target,
                    profile: profile_idx,
                    paths: vec![folder],
                    kind: CandidateKind::Incremental,
                });
            }
        }
    }
    Ok(())
}

/// Opens `file` with the permissions needed to inspect metadata and update
/// access times on every OS (including `FILE_READ_ATTRIBUTES |
/// FILE_WRITE_ATTRIBUTES` on Windows).
fn open_for_rearm(file: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_READ_ATTRIBUTES: u32 = 0x0080;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
            .open(file)
    }
    #[cfg(not(windows))]
    {
        File::open(file)
    }
}

/// Re-stats each kept fingerprint file under the profile lock and writes back
/// its fresh access time when it still needs re-arming: the write moves the
/// file's last change to now without rewinding any concurrent read's access
/// time, so the next read moves the access time again.
///
/// On macOS APFS (without `APFS_FEATURE_STRICTATIME`), reads update `atime`
/// strictly only when `atime < mtime` rather than `atime <= ctime`. Setting
/// `atime` to `mtime - 1s` (leaving `mtime` untouched for Cargo freshness)
/// arms APFS while moving `ctime` to now; if a concurrent read already
/// advanced `atime` after our scan, re-arming is deferred so that fresh read
/// timestamp is never rewound.
fn rearm(fingerprint: &Fingerprint) -> Result<bool> {
    let mut rearmed_any = false;
    for (file, times) in &fingerprint.files {
        if !times.needs_rearm() {
            continue;
        }
        let open = match open_for_rearm(file) {
            Ok(open) => open,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("re-arming {}", file.display()));
            }
        };
        let meta = open
            .metadata()
            .with_context(|| format!("re-arming {}", file.display()))?;
        let current = Times::of(&meta)?;
        if !current.needs_rearm() {
            continue;
        }
        #[cfg(target_os = "macos")]
        let target_atime = {
            if current.accessed > times.accessed {
                continue;
            }
            current
                .modified
                .checked_sub(std::time::Duration::from_secs(1))
                .unwrap_or(SystemTime::UNIX_EPOCH)
        };
        #[cfg(not(target_os = "macos"))]
        let target_atime = current.accessed;
        open.set_times(FileTimes::new().set_accessed(target_atime))
            .with_context(|| format!("re-arming {}", file.display()))?;
        rearmed_any = true;
    }
    Ok(rearmed_any)
}
