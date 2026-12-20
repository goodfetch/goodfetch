//! Unit tests for per-profile locking, cross-target LRU ordering, and re-stat
//! safety in `sweep_target::sweep_to_line_with_free` (spec #4542 / ticket #4544).

use std::cell::Cell;
use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::sweep_to_line_with_free;

fn write_unit(profile: &Path, name: &str, hash: &str, age_hours: u64) -> Vec<PathBuf> {
    let fp = profile.join(".fingerprint").join(format!("{name}-{hash}"));
    let deps = profile.join("deps");
    fs::create_dir_all(&fp).unwrap();
    fs::create_dir_all(&deps).unwrap();
    let when = SystemTime::now() - Duration::from_hours(age_hours);
    let files = vec![
        fp.join(format!("lib-{name}")),
        deps.join(format!("lib{name}-{hash}.rlib")),
    ];
    for file in &files {
        fs::write(file, b"unit-bytes").unwrap();
        File::open(file)
            .unwrap()
            .set_times(FileTimes::new().set_accessed(when).set_modified(when))
            .unwrap();
    }
    File::open(&fp)
        .unwrap()
        .set_times(FileTimes::new().set_accessed(when).set_modified(when))
        .unwrap();
    files
}

fn touch_now(profile: &Path, name: &str, hash: &str) {
    let fp = profile.join(".fingerprint").join(format!("{name}-{hash}"));
    let now = SystemTime::now();
    for entry in fs::read_dir(&fp).unwrap() {
        let path = entry.unwrap().path();
        File::open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_accessed(now).set_modified(now))
            .unwrap();
    }
    File::open(&fp)
        .unwrap()
        .set_times(FileTimes::new().set_accessed(now).set_modified(now))
        .unwrap();
}

fn lock_held_by_another_fd(lock_path: &Path) -> bool {
    let file = File::options()
        .read(true)
        .write(true)
        .open(lock_path)
        .unwrap();
    match file.try_lock() {
        Ok(()) => {
            drop(file);
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(err)) => panic!("try_lock error: {err}"),
    }
}

#[test]
fn preserves_cross_target_lru_and_holds_at_most_one_profile_lock_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let target_a = dir.path().join("target-a");
    let target_b = dir.path().join("target-b");
    let prof_a = target_a.join("debug");
    let prof_b = target_b.join("debug");
    let oldest_a = write_unit(&prof_a, "oldest", "0000000000000001", 90);
    let newest_a = write_unit(&prof_a, "newest", "0000000000000003", 40);
    let middle_b = write_unit(&prof_b, "middle", "0000000000000002", 60);
    let lock_a = prof_a.join(".cargo-lock");
    let lock_b = prof_b.join(".cargo-lock");
    fs::write(&lock_a, b"").unwrap();
    fs::write(&lock_b, b"").unwrap();

    let both_locked_observed = Cell::new(false);
    let since = SystemTime::now() - Duration::from_hours(3);

    // Stop once 2 units have been deleted (oldest_a in target_a, then middle_b in target_b).
    let results = sweep_to_line_with_free(
        &[target_a.clone(), target_b.clone()],
        100,
        since,
        &[],
        false,
        |_path| {
            if lock_held_by_another_fd(&lock_a) && lock_held_by_another_fd(&lock_b) {
                both_locked_observed.set(true);
            }
            let gone_oldest = !oldest_a[0].exists();
            let gone_middle = !middle_b[0].exists();
            let gone_newest = !newest_a[0].exists();
            let removed = u64::from(gone_oldest) + u64::from(gone_middle) + u64::from(gone_newest);
            Ok(removed * 50)
        },
    )
    .unwrap();

    assert!(
        !both_locked_observed.get(),
        "sweep must never hold locks for two profiles simultaneously"
    );
    assert!(
        !oldest_a[0].exists(),
        "oldest unit in target-a must go first"
    );
    assert!(
        !middle_b[0].exists(),
        "second-oldest unit in target-b must go second (global cross-target LRU)"
    );
    assert!(
        newest_a[0].exists(),
        "third unit in target-a must stay once line is reached"
    );
    assert_eq!(results[0].0.units, 1);
    assert_eq!(results[1].0.units, 1);
}

#[test]
fn restats_recency_under_profile_lock_and_skips_freshly_touched_unit() {
    let dir = tempfile::tempdir().unwrap();
    let target_a = dir.path().join("target-a");
    let target_b = dir.path().join("target-b");
    let prof_a = target_a.join("debug");
    let prof_b = target_b.join("debug");
    let oldest_a = write_unit(&prof_a, "oldest", "0000000000000011", 90);
    let middle_b = write_unit(&prof_b, "middle", "0000000000000012", 60);
    let third_a = write_unit(&prof_a, "third", "0000000000000013", 40);

    let touched_middle = Cell::new(false);
    let since = SystemTime::now() - Duration::from_hours(3);

    // After oldest_a is removed, simulate a concurrent build touching middle_b
    // before sweep acquires target_b's lock. Re-statting under lock must spare
    // middle_b and move on to third_a instead.
    let results = sweep_to_line_with_free(
        &[target_a.clone(), target_b.clone()],
        100,
        since,
        &[],
        false,
        |_path| {
            let gone_oldest = !oldest_a[0].exists();
            if gone_oldest && !touched_middle.replace(true) {
                touch_now(&prof_b, "middle", "0000000000000012");
            }
            let gone_middle = !middle_b[0].exists();
            let gone_third = !third_a[0].exists();
            let removed = u64::from(gone_oldest) + u64::from(gone_middle) + u64::from(gone_third);
            Ok(removed * 50)
        },
    )
    .unwrap();

    assert!(!oldest_a[0].exists(), "oldest unit must be evicted");
    assert!(
        middle_b[0].exists(),
        "freshly touched unit in target-b must be spared by re-stat under lock"
    );
    assert!(
        !third_a[0].exists(),
        "next oldest unit must be evicted to reach the free-space line"
    );
    assert_eq!(results[0].0.units, 2);
    assert_eq!(results[1].0.units, 0);
}

#[test]
fn rearm_does_not_rewind_atime_updated_between_scan_and_rearm() {
    let dir = tempfile::tempdir().unwrap();
    let target_a = dir.path().join("target-a");
    let target_b = dir.path().join("target-b");
    let prof_a = target_a.join("debug");
    let prof_b = target_b.join("debug");
    let oldest_a = write_unit(&prof_a, "oldest", "0000000000000021", 90);
    // Keep unit in target-b with old mtime, then read its fingerprint after a
    // short tick so atime > ctime (needs_rearm() == true) at Phase 1 scan.
    let kept_b = write_unit(&prof_b, "kept", "0000000000000022", 40);
    let tick = Duration::from_millis(25);
    std::thread::sleep(tick);
    fs::read(&kept_b[0]).unwrap();
    let scan_atime = fs::symlink_metadata(&kept_b[0])
        .unwrap()
        .accessed()
        .unwrap();
    let original_mtime = fs::symlink_metadata(&kept_b[0])
        .unwrap()
        .modified()
        .unwrap();

    // During Phase 2 (after Phase 1 scan, before Phase 3 rearm), simulate a
    // concurrent read advancing kept_b's atime while preserving its old mtime.
    let fresh_atime = SystemTime::now() + Duration::from_secs(60);
    let recorded_fresh_atime = Cell::new(None);
    let since = SystemTime::now() - Duration::from_hours(3);

    sweep_to_line_with_free(
        &[target_a.clone(), target_b.clone()],
        50,
        since,
        &[],
        false,
        |_path| {
            let gone_oldest = !oldest_a[0].exists();
            if gone_oldest && recorded_fresh_atime.get().is_none() {
                File::open(&kept_b[0])
                    .unwrap()
                    .set_times(FileTimes::new().set_accessed(fresh_atime))
                    .unwrap();
                let on_disk = fs::symlink_metadata(&kept_b[0])
                    .unwrap()
                    .accessed()
                    .unwrap();
                recorded_fresh_atime.set(Some(on_disk));
            }
            Ok(u64::from(gone_oldest) * 50)
        },
    )
    .unwrap();

    let expected_atime = recorded_fresh_atime
        .get()
        .expect("test setup must trigger concurrent atime update");
    let after_meta = fs::symlink_metadata(&kept_b[0]).unwrap();
    let accessed_after = after_meta.accessed().unwrap();
    let modified_after = after_meta.modified().unwrap();
    assert!(
        accessed_after >= expected_atime,
        "Phase 3 rearm rewound concurrently updated atime: scan={scan_atime:?}, expected={expected_atime:?}, after={accessed_after:?}"
    );
    assert_eq!(
        modified_after, original_mtime,
        "rearm must preserve the fingerprint's mtime"
    );

    // A subsequent sweep must still spare kept_b because its fresh atime was not rewound.
    sweep_to_line_with_free(
        &[target_b],
        100,
        SystemTime::now() - Duration::from_hours(2),
        &[],
        false,
        |_path| Ok(0),
    )
    .unwrap();
    assert!(
        kept_b[0].exists(),
        "unit whose atime was freshly updated must survive a subsequent sweep"
    );
}

#[test]
fn long_lived_recently_read_unit_survives_repeated_free_space_and_time_sweeps() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    let profile = target.join("debug");
    // Simulate a long-lived dependency crate compiled 48h ago and read 10m ago.
    let hot = write_unit(&profile, "hot_dep", "0000000000000031", 48);
    let recent_atime = SystemTime::now() - Duration::from_secs(600);
    let original_mtime = fs::symlink_metadata(&hot[0]).unwrap().modified().unwrap();
    File::open(&hot[0])
        .unwrap()
        .set_times(FileTimes::new().set_accessed(recent_atime))
        .unwrap();
    let expected_atime = fs::symlink_metadata(&hot[0]).unwrap().accessed().unwrap();

    // Sweep 1 (under free-space line, default 2h keep window): keeps `hot` and
    // must never rewind its recent `atime` back toward its 48h-old `mtime`.
    let since = SystemTime::now() - Duration::from_hours(2);
    sweep_to_line_with_free(
        std::slice::from_ref(&target),
        100,
        since,
        &[],
        false,
        |_path| Ok(0),
    )
    .unwrap();
    assert!(hot[0].exists(), "sweep 1 must keep recently read unit");
    let meta_after = fs::symlink_metadata(&hot[0]).unwrap();
    assert!(
        meta_after.accessed().unwrap() >= expected_atime,
        "free-space sweep must not rewind atime on a long-lived unit"
    );
    assert_eq!(meta_after.modified().unwrap(), original_mtime);

    // Sweep 2 immediately after: still inside `--keep-hours`, must stay.
    sweep_to_line_with_free(
        std::slice::from_ref(&target),
        100,
        since,
        &[],
        false,
        |_path| Ok(0),
    )
    .unwrap();
    assert!(
        hot[0].exists(),
        "sweep 2 must still keep recently read unit"
    );

    // Follow-up time-based sweep (`--unused-hours 48`): `sweep_profile` relies
    // on intact `atime` and must also keep the unit.
    let cutoff = SystemTime::now() - Duration::from_hours(48);
    super::sweep(&target, cutoff, &[], false).unwrap();
    assert!(
        hot[0].exists(),
        "time-based sweep must still see intact recent atime"
    );
}
