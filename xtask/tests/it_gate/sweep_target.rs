//! `xtask sweep-target` removes a Cargo target folder's dead units, those
//! whose fingerprint no build has read for `--unused-hours` or since the day
//! before `--read-since`, with every file
//! carrying their hash, and keeps whole each unit a build read, so the next
//! build reuses it (TESTING.md, Commands). The fixture target is written by
//! hand, with its files' access and modification times set back.

use std::fs::{File, FileTimes};
use std::time::{Duration, SystemTime};

use crate::common::workspace::{Outcome, Workspace};

const DEAD: &str = "0123456789abcdef";
const LIVE: &str = "fedcba9876543210";
const ORPHAN: &str = "00112233aabbccdd";

/// Opens a file or folder with the permissions needed to update its timestamps
/// on every OS (including `FILE_WRITE_ATTRIBUTES` + `FILE_FLAG_BACKUP_SEMANTICS`
/// for directories on Windows).
fn open_for_set_times(path: &std::path::Path) -> File {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options.access_mode(FILE_WRITE_ATTRIBUTES);
        if path.is_dir() {
            options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        }
    }
    #[cfg(not(windows))]
    {
        options.read(true);
    }
    options.open(path).unwrap()
}

/// Sets a file's or a folder's access and modification times `hours` back.
fn age(workspace: &Workspace, relative: &str, hours: u64) {
    let when = SystemTime::now() - Duration::from_hours(hours);
    open_for_set_times(&workspace.path().join(relative))
        .set_times(FileTimes::new().set_accessed(when).set_modified(when))
        .unwrap();
}

/// A library unit of `profile`, its fingerprint last read `hours` ago, with
/// its `deps/` files; returns those files' paths.
fn library(
    workspace: &Workspace,
    profile: &str,
    name: &str,
    hash: &str,
    hours: u64,
) -> Vec<String> {
    let fingerprint = format!("{profile}/.fingerprint/{name}-{hash}");
    let files = vec![
        format!("{fingerprint}/lib-{name}"),
        format!("{fingerprint}/lib-{name}.json"),
        format!("{profile}/deps/lib{name}-{hash}.rlib"),
        format!("{profile}/deps/lib{name}-{hash}.rmeta"),
        format!("{profile}/deps/{name}-{hash}.d"),
    ];
    for file in &files {
        workspace.write(file, b"unit");
        age(workspace, file, hours);
    }
    age(workspace, &fingerprint, hours);
    files
}

fn sweep(workspace: &Workspace, args: &[&str]) -> Outcome {
    let mut all = vec!["sweep-target", "--target", "target"];
    all.extend_from_slice(args);
    workspace.xtask(&all)
}

fn exists(workspace: &Workspace, relative: &str) -> bool {
    workspace.path().join(relative).symlink_metadata().is_ok()
}

#[test]
fn a_unit_no_build_read_goes_with_its_files_and_a_unit_a_build_read_stays_whole() {
    let workspace = Workspace::from_fixture("empty");
    let dead = library(&workspace, "target/debug", "old", DEAD, 72);
    let live = library(&workspace, "target/debug", "new", LIVE, 1);
    // A read unit keeps its test executable, build-script output and
    // example, however old the files themselves are.
    let kept = [
        format!("target/debug/deps/new-{LIVE}"),
        format!("target/debug/build/new-{LIVE}/out/generated.rs"),
        format!("target/debug/examples/demo-{LIVE}"),
    ];
    for file in &kept {
        workspace.write(file, b"kept");
        age(&workspace, file, 500);
    }
    // A hashed file whose unit has no fingerprint is never fresh to Cargo;
    // a file without a hash, such as an uplifted executable, is no unit's.
    workspace.write(
        &format!("target/debug/deps/liborphan-{ORPHAN}.rlib"),
        b"orphan",
    );
    workspace.write("target/debug/xtask", b"uplifted");
    // An incremental folder no compile wrote within the hours goes; a fresh one stays.
    workspace.write(
        "target/debug/incremental/old-1abc/s-old/query-cache.bin",
        b"i",
    );
    age(
        &workspace,
        "target/debug/incremental/old-1abc/s-old/query-cache.bin",
        72,
    );
    let stale = workspace.path().join("target/debug/incremental/old-1abc");
    for folder in [stale.join("s-old"), stale.clone()] {
        open_for_set_times(&folder)
            .set_times(FileTimes::new().set_modified(SystemTime::now() - Duration::from_hours(72)))
            .unwrap();
    }
    workspace.write(
        "target/debug/incremental/new-2def/s-new/query-cache.bin",
        b"i",
    );
    // A target triple's profile is swept the same way.
    let musl = library(
        &workspace,
        "target/x86_64-unknown-linux-musl/debug",
        "old",
        DEAD,
        72,
    );

    let outcome = sweep(&workspace, &[]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    for file in dead.iter().chain(&musl) {
        assert!(!exists(&workspace, file), "{file} was kept");
    }
    assert!(!exists(
        &workspace,
        &format!("target/debug/.fingerprint/old-{DEAD}")
    ));
    assert!(!exists(
        &workspace,
        &format!("target/debug/deps/liborphan-{ORPHAN}.rlib")
    ));
    assert!(!exists(&workspace, "target/debug/incremental/old-1abc"));
    for file in live.iter().chain(&kept) {
        assert!(exists(&workspace, file), "{file} was removed");
    }
    assert!(exists(&workspace, "target/debug/xtask"));
    assert!(exists(&workspace, "target/debug/incremental/new-2def"));
    assert!(
        outcome.stdout.contains("2 units no build read for 48 h")
            && outcome.stdout.contains("kept 1 units"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn unused_hours_set_how_long_unread_a_unit_is_dead() {
    let workspace = Workspace::from_fixture("empty");
    let recent = library(&workspace, "target/debug", "recent", LIVE, 29);
    let older = library(&workspace, "target/debug", "older", DEAD, 31);

    let outcome = sweep(&workspace, &["--unused-hours", "30"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(recent.iter().all(|file| exists(&workspace, file)));
    assert!(older.iter().all(|file| !exists(&workspace, file)));
}

/// `--read-since` keeps every unit read since that Unix time, less the day
/// `relatime` may lag: the gate's sweep passes the gate's start.
#[test]
fn read_since_keeps_what_was_read_since_the_day_before_it() {
    let workspace = Workspace::from_fixture("empty");
    let since = SystemTime::now() - Duration::from_hours(6);
    let recent = library(&workspace, "target/debug", "recent", LIVE, 29);
    let older = library(&workspace, "target/debug", "older", DEAD, 31);
    let seconds = since
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string();

    let outcome = sweep(&workspace, &["--read-since", &seconds]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(recent.iter().all(|file| exists(&workspace, file)));
    assert!(older.iter().all(|file| !exists(&workspace, file)));
}

/// A time to come would put the cutoff inside the day `relatime` lags.
#[test]
fn a_read_since_after_now_is_refused() {
    let workspace = Workspace::from_fixture("empty");
    let unit = library(&workspace, "target/debug", "old", DEAD, 72);
    let later = (SystemTime::now() + Duration::from_hours(48))
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string();

    let outcome = sweep(&workspace, &["--read-since", &later]);

    assert_ne!(outcome.code, 0, "{}", outcome.stdout);
    assert!(
        outcome
            .stderr
            .contains(&format!("--read-since {later} is after now")),
        "{}",
        outcome.stderr
    );
    assert!(unit.iter().all(|file| exists(&workspace, file)));
}

/// Under `relatime` a read moves the access time only once it is a day old,
/// so a window of a day or less could take a unit read today for dead.
#[test]
fn a_window_of_a_day_or_less_is_refused() {
    let workspace = Workspace::from_fixture("empty");
    let unit = library(&workspace, "target/debug", "old", DEAD, 72);

    let outcome = sweep(&workspace, &["--unused-hours", "24"]);

    assert_eq!(outcome.code, 2, "{}", outcome.stdout);
    assert!(
        outcome
            .stderr
            .contains("invalid value '24' for '--unused-hours"),
        "{}",
        outcome.stderr
    );
    assert!(unit.iter().all(|file| exists(&workspace, file)));
}

#[test]
fn a_dry_run_lists_what_would_go_and_removes_nothing() {
    let workspace = Workspace::from_fixture("empty");
    let dead = library(&workspace, "target/debug", "old", DEAD, 72);

    let outcome = sweep(&workspace, &["--dry-run"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(dead.iter().all(|file| exists(&workspace, file)));
    assert!(outcome.stdout.contains("would free"), "{}", outcome.stdout);
}

/// A build running beside the sweep holds Cargo's lock of its profile, which
/// the sweep then leaves whole and reports with the holding process on Linux.
#[test]
fn a_profile_a_cargo_process_has_locked_is_left_whole() {
    let workspace = Workspace::from_fixture("empty");
    let dead = library(&workspace, "target/debug", "old", DEAD, 72);
    workspace.write("target/debug/.cargo-lock", b"");
    let lock = File::options()
        .write(true)
        .open(workspace.path().join("target/debug/.cargo-lock"))
        .unwrap();
    lock.lock().unwrap();

    let outcome = sweep(&workspace, &[]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(dead.iter().all(|file| exists(&workspace, file)));
    #[cfg(target_os = "linux")]
    {
        let expected_pid = format!("left whole, pid {} (", std::process::id());
        assert!(
            outcome.stdout.contains(&expected_pid)
                && outcome.stdout.contains(") holds its .cargo-lock"),
            "{}",
            outcome.stdout
        );
    }
    #[cfg(not(target_os = "linux"))]
    assert!(
        outcome
            .stdout
            .contains("left whole, another process holds its .cargo-lock"),
        "{}",
        outcome.stdout
    );
}

/// The stress run's base build (`just stress`) is never entered, nor is a
/// linked folder followed out of the target folder.
#[cfg(unix)]
#[test]
fn the_stress_base_build_and_linked_folders_are_never_entered() {
    let workspace = Workspace::from_fixture("empty");
    let base = library(&workspace, "target/stress-base/debug", "old", DEAD, 72);
    let elsewhere = library(&workspace, "elsewhere/debug", "old", DEAD, 72);
    std::os::unix::fs::symlink(
        workspace.path().join("elsewhere"),
        workspace.path().join("target/linked"),
    )
    .unwrap();

    let outcome = sweep(&workspace, &[]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        base.iter()
            .chain(&elsewhere)
            .all(|file| exists(&workspace, file))
    );
}

/// `--leave` names a folder the sweep never enters, wherever it is under the
/// target folder: a two-day sweep can leave the weekly constrained
/// test-health run's `ci-test` profile untouched.
#[test]
fn a_folder_the_sweep_is_told_to_leave_is_never_entered() {
    let workspace = Workspace::from_fixture("empty");
    let left = library(&workspace, "target/ci-test", "old", DEAD, 72);
    let under_a_triple = library(
        &workspace,
        "target/x86_64-unknown-linux-gnu/ci-test",
        "old",
        DEAD,
        72,
    );
    let swept = library(&workspace, "target/debug", "old", DEAD, 72);

    let outcome = sweep(&workspace, &["--leave", "ci-test"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        left.iter()
            .chain(&under_a_triple)
            .all(|file| exists(&workspace, file))
    );
    assert!(swept.iter().all(|file| !exists(&workspace, file)));
}

/// A profile folder swept as the target itself takes that sweep's own
/// window, as the backstop gives `ci-test` a longer one.
#[test]
fn a_profile_folder_is_swept_as_the_target_with_a_window_of_its_own() {
    let workspace = Workspace::from_fixture("empty");
    let last_week = library(&workspace, "target/ci-test", "recent", LIVE, 200);
    let long_ago = library(&workspace, "target/ci-test", "older", DEAD, 400);
    let elsewhere = library(&workspace, "target/debug", "older", DEAD, 400);

    let outcome = workspace.xtask(&[
        "sweep-target",
        "--target",
        "target/ci-test",
        "--unused-hours",
        "384",
    ]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        last_week
            .iter()
            .chain(&elsewhere)
            .all(|file| exists(&workspace, file))
    );
    assert!(long_ago.iter().all(|file| !exists(&workspace, file)));
}

/// Cargo makes a unit's fingerprint folder before it compiles the unit and
/// writes the fingerprint after: a folder made within the hours, empty or
/// not, is a unit a build reached.
#[test]
fn a_unit_whose_fingerprint_a_build_has_not_written_yet_stays() {
    let workspace = Workspace::from_fixture("empty");
    std::fs::create_dir_all(
        workspace
            .path()
            .join(format!("target/debug/.fingerprint/new-{LIVE}")),
    )
    .unwrap();
    let output = format!("target/debug/deps/libnew-{LIVE}.rmeta");
    workspace.write(&output, b"unit");

    let outcome = sweep(&workspace, &[]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(exists(&workspace, &output));
}

/// More free bytes than any file system has: a target is always under it.
#[cfg(unix)]
const ALWAYS_UNDER: &str = "1000000000";

/// Reads each fingerprint file of a unit, as a build checking it does.
#[cfg(unix)]
fn read_fingerprint(workspace: &Workspace, profile: &str, name: &str, hash: &str) {
    let folder = workspace
        .path()
        .join(format!("{profile}/.fingerprint/{name}-{hash}"));
    for entry in std::fs::read_dir(folder).unwrap() {
        std::fs::read(entry.unwrap().path()).unwrap();
    }
}

/// Under `--free-gb`, a target whose file system has less free than the line
/// loses the units no build read longest ago, keeping each one a build may
/// have read within `--keep-hours`: with no re-arm yet, `relatime` may lag a
/// day, so a unit read five hours ago stays as well.
#[cfg(unix)]
#[test]
fn under_the_free_space_line_what_no_build_read_within_the_keep_hours_goes() {
    let workspace = Workspace::from_fixture("empty");
    let old = library(&workspace, "target/debug", "old", DEAD, 30);
    let recent = library(&workspace, "target/debug", "recent", LIVE, 5);
    let orphan = format!("target/debug/deps/liborphan-{ORPHAN}.rlib");
    workspace.write(&orphan, b"orphan");

    let outcome = sweep(
        &workspace,
        &["--free-gb", ALWAYS_UNDER, "--keep-hours", "3"],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(old.iter().all(|file| !exists(&workspace, file)));
    assert!(!exists(&workspace, &orphan));
    assert!(recent.iter().all(|file| exists(&workspace, file)));
    assert!(
        outcome.stdout.contains("no build read in the last 3 h")
            && outcome.stdout.contains(&format!("line {ALWAYS_UNDER} GB")),
        "{}",
        outcome.stdout
    );
}

#[cfg(unix)]
#[test]
fn at_or_over_the_free_space_line_nothing_goes() {
    let workspace = Workspace::from_fixture("empty");
    let old = library(&workspace, "target/debug", "old", DEAD, 72);

    let outcome = sweep(&workspace, &["--free-gb", "0"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(old.iter().all(|file| exists(&workspace, file)));
}

/// Each `--free-gb` run re-arms the access times of the units it keeps when
/// the file system supports `ctime`-armed `relatime` (Linux), so the next read
/// is recorded at once instead of up to a day late: a unit unread since a
/// re-arm goes once the keep window has passed it, and one read since stays.
/// On macOS default APFS (which only updates `atime` when `atime < mtime` and
/// ignores `ctime`), re-arming is skipped and recent units stay safely inside
/// the 24h lag window instead of falsely evicting live reads.
#[cfg(unix)]
#[test]
fn a_unit_re_armed_then_unread_goes_and_one_read_since_stays() {
    let workspace = Workspace::from_fixture("empty");
    let idle = library(&workspace, "target/debug", "idle", DEAD, 0);
    let busy = library(&workspace, "target/debug", "busy", LIVE, 0);
    // Read once after their last change, as a build does: `relatime` now
    // records no later read of them for a day.
    let tick = Duration::from_millis(50);
    std::thread::sleep(tick);
    read_fingerprint(&workspace, "target/debug", "idle", DEAD);
    read_fingerprint(&workspace, "target/debug", "busy", LIVE);
    std::thread::sleep(tick);
    let armed = sweep(&workspace, &["--free-gb", "0"]);
    assert_eq!(armed.code, 0, "{}", armed.stderr);
    std::thread::sleep(tick);
    read_fingerprint(&workspace, "target/debug", "busy", LIVE);

    let outcome = sweep(
        &workspace,
        &["--free-gb", ALWAYS_UNDER, "--keep-hours", "0"],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(busy.iter().all(|file| exists(&workspace, file)));
    #[cfg(target_os = "linux")]
    {
        assert!(
            armed.stdout.contains("re-armed 2"),
            "expected Linux relatime to re-arm both units: {}",
            armed.stdout
        );
        assert!(idle.iter().all(|file| !exists(&workspace, file)));
    }
    #[cfg(not(target_os = "linux"))]
    {
        if armed.stdout.contains("re-armed 2") {
            assert!(idle.iter().all(|file| !exists(&workspace, file)));
        } else {
            assert!(
                armed.stdout.contains("re-armed 0"),
                "expected non-ctime-rearm FS (e.g. default macOS APFS) to report re-armed 0: {}",
                armed.stdout
            );
            assert!(idle.iter().all(|file| exists(&workspace, file)));
        }
    }
}

/// Under the line, a profile another process holds is left whole too, and
/// reports the actual holding PID/comm on Linux.
#[cfg(unix)]
#[test]
fn under_the_free_space_line_a_profile_a_cargo_process_has_locked_is_left_whole() {
    let workspace = Workspace::from_fixture("empty");
    let dead = library(&workspace, "target/debug", "old", DEAD, 72);
    workspace.write("target/debug/.cargo-lock", b"");
    let lock = File::options()
        .write(true)
        .open(workspace.path().join("target/debug/.cargo-lock"))
        .unwrap();
    lock.lock().unwrap();

    let outcome = sweep(&workspace, &["--free-gb", ALWAYS_UNDER]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(dead.iter().all(|file| exists(&workspace, file)));
    #[cfg(target_os = "linux")]
    {
        let expected_pid = format!("left whole, pid {} (", std::process::id());
        assert!(
            outcome.stdout.contains(&expected_pid)
                && outcome.stdout.contains(") holds its .cargo-lock"),
            "{}",
            outcome.stdout
        );
    }
    #[cfg(not(target_os = "linux"))]
    assert!(
        outcome
            .stdout
            .contains("left whole, another process holds its .cargo-lock"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn nested_cross_target_profiles_are_pruned_under_time_and_free_space_sweeps() {
    let profiles = [
        "target/x86_64-unknown-linux-musl/debug",
        "target/aarch64-apple-darwin/debug",
        "target/windows-check/x86_64-pc-windows-msvc/debug",
    ];

    // Time-based sweep (--unused-hours)
    {
        let workspace = Workspace::from_fixture("empty");
        let mut dead = Vec::new();
        let mut live = Vec::new();
        for profile in profiles {
            dead.extend(library(&workspace, profile, "stale", DEAD, 72));
            live.extend(library(&workspace, profile, "fresh", LIVE, 1));
        }

        let outcome = sweep(&workspace, &[]);
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
        for file in &dead {
            assert!(!exists(&workspace, file), "time sweep kept stale {file}");
        }
        for file in &live {
            assert!(exists(&workspace, file), "time sweep dropped fresh {file}");
        }
    }

    // Free-space sweep (--free-gb)
    #[cfg(unix)]
    {
        let workspace = Workspace::from_fixture("empty");
        let mut dead = Vec::new();
        let mut live = Vec::new();
        for profile in profiles {
            dead.extend(library(&workspace, profile, "stale", DEAD, 30));
            live.extend(library(&workspace, profile, "fresh", LIVE, 5));
        }

        let outcome = sweep(
            &workspace,
            &["--free-gb", ALWAYS_UNDER, "--keep-hours", "3"],
        );
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
        for file in &dead {
            assert!(
                !exists(&workspace, file),
                "free-space sweep kept stale {file}"
            );
        }
        for file in &live {
            assert!(
                exists(&workspace, file),
                "free-space sweep dropped fresh {file}"
            );
        }
    }
}

/// Multi-target `--free-gb` sweep across an active `target/` and multiple parked
/// target-slot pool directories removes stale units across all targets while
/// protecting recently-read units within `--keep-hours` and `stress-base` (`TC2`, `#4366`).
#[cfg(unix)]
#[test]
fn multi_target_free_space_sweep_cleans_active_and_parked_slots_while_protecting_recent_and_stress_base()
 {
    let workspace = Workspace::from_fixture("empty");
    let active_old = library(&workspace, "target/debug", "active_old", DEAD, 30);
    let active_recent = library(&workspace, "target/debug", "active_recent", LIVE, 1);
    let parked1_old = library(&workspace, "pool/slots/pr-1/debug", "parked1_old", DEAD, 30);
    let parked1_recent = library(
        &workspace,
        "pool/slots/pr-1/debug",
        "parked1_recent",
        LIVE,
        1,
    );
    let parked2_old = library(&workspace, "pool/slots/pr-2/debug", "parked2_old", DEAD, 30);
    let parked2_stress_base = library(
        &workspace,
        "pool/slots/pr-2/stress-base/debug",
        "stress_base",
        DEAD,
        72,
    );

    let outcome = workspace.xtask(&[
        "sweep-target",
        "--target",
        "target",
        "--target",
        "pool/slots/pr-1",
        "--target",
        "pool/slots/pr-2",
        "--free-gb",
        ALWAYS_UNDER,
        "--keep-hours",
        "3",
        "--leave",
        "stress-base",
    ]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    for stale in active_old.iter().chain(&parked1_old).chain(&parked2_old) {
        assert!(!exists(&workspace, stale), "expected stale {stale} removed");
    }
    for kept in active_recent
        .iter()
        .chain(&parked1_recent)
        .chain(&parked2_stress_base)
    {
        assert!(exists(&workspace, kept), "expected kept {kept} preserved");
    }
}

/// Holding a lock on one target directory leaves that profile whole without
/// blocking sweeping of unlocked sibling target directories (spec #4542 / #4544).
#[cfg(unix)]
#[test]
fn a_locked_target_leaves_its_profile_whole_without_blocking_unlocked_targets() {
    let workspace = Workspace::from_fixture("empty");
    let locked_old = library(&workspace, "target-a/debug", "locked_old", DEAD, 30);
    let unlocked_old = library(&workspace, "target-b/debug", "unlocked_old", DEAD, 30);
    workspace.write("target-a/debug/.cargo-lock", b"");
    let lock = File::options()
        .write(true)
        .open(workspace.path().join("target-a/debug/.cargo-lock"))
        .unwrap();
    lock.lock().unwrap();

    let outcome = workspace.xtask(&[
        "sweep-target",
        "--target",
        "target-a",
        "--target",
        "target-b",
        "--free-gb",
        ALWAYS_UNDER,
        "--keep-hours",
        "3",
    ]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        locked_old.iter().all(|file| exists(&workspace, file)),
        "locked target-a must stay whole"
    );
    assert!(
        unlocked_old.iter().all(|file| !exists(&workspace, file)),
        "unlocked target-b must still be swept"
    );
    #[cfg(target_os = "linux")]
    {
        let expected_pid = format!("left whole, pid {} (", std::process::id());
        assert!(
            outcome.stdout.contains(&expected_pid),
            "expected Linux holder PID in stdout: {}",
            outcome.stdout
        );
    }
}

/// A `>24h`-old competitor profile under `target/competitors/spider-system/release`
/// is evicted by `--read-since` when `--leave competitors` is omitted, and
/// preserved when `--leave competitors` is passed while sibling stale profiles
/// are still swept (`R-3`, `#4526`).
#[test]
fn read_since_evicts_stale_competitor_profile_without_leave_and_preserves_it_with_leave_competitors()
 {
    let since = (SystemTime::now() - Duration::from_hours(6))
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string();

    // Negative control: omitting `--leave competitors` deletes the >24h-old competitor profile.
    {
        let workspace = Workspace::from_fixture("empty");
        let spider = library(
            &workspace,
            "target/competitors/spider-system/release",
            "spider",
            DEAD,
            72,
        );
        let outcome = sweep(&workspace, &["--read-since", &since]);
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
        assert!(
            spider.iter().all(|file| !exists(&workspace, file)),
            "expected stale competitor profile to be evicted without --leave competitors"
        );
    }

    // With `--leave competitors`: competitor release profile survives while sibling stale debug goes.
    {
        let workspace = Workspace::from_fixture("empty");
        let spider = library(
            &workspace,
            "target/competitors/spider-system/release",
            "spider",
            DEAD,
            72,
        );
        let debug = library(&workspace, "target/debug", "old", DEAD, 72);
        let outcome = sweep(
            &workspace,
            &["--read-since", &since, "--leave", "competitors"],
        );
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
        assert!(
            spider.iter().all(|file| exists(&workspace, file)),
            "expected competitor profile to survive --leave competitors"
        );
        assert!(
            debug.iter().all(|file| !exists(&workspace, file)),
            "expected stale debug profile to still be swept"
        );
    }
}
