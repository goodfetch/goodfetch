#![expect(
    clippy::disallowed_methods,
    reason = "a test's own statements, on no Shared path (ADR 0140)"
)]

use std::collections::BTreeMap;

use rstest::rstest;
use rusqlite::{Connection, ErrorCode, OpenFlags};

use super::dir::{DirChange, Directory, InodeId, join_path, normalize_dir, split_parent};
use super::{
    AfterCrashError, Change, Crash, CrashKind, CrashVfs, CrashVfsError, File, IoFault, Landed,
    LandedDir, after_crash,
};
use crate::env::TestEnv;

const DATABASE: &str = "run.sqlite";

fn open(vfs: &CrashVfs) -> Connection {
    Connection::open_with_flags_and_vfs(
        DATABASE,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        vfs.name(),
    )
    .unwrap()
}

fn values(connection: &Connection) -> Vec<String> {
    let mut statement = connection
        .prepare("SELECT value FROM item ORDER BY rowid")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn a_database_opened_by_the_vfs_name_reads_back_what_it_committed() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("crash-vfs"), env.seed()).unwrap();
    let connection = open(&vfs);

    connection
        .execute_batch("CREATE TABLE item (value TEXT); INSERT INTO item VALUES ('first');")
        .unwrap();

    assert_eq!(values(&open(&vfs)), ["first"]);
}

#[test]
fn a_reader_sees_what_another_connection_commits_to_a_wal_database() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("crash-vfs"), env.seed()).unwrap();
    let writer = wal_database(&vfs);
    let reader = open(&vfs);
    let reading = reader.unchecked_transaction().unwrap();
    assert_eq!(values(&reading), Vec::<String>::new());

    insert(&writer, &["committed while a reader reads"]);

    reading.commit().unwrap();
    assert_eq!(values(&reader), ["committed while a reader reads"]);
}

/// A WAL database whose table is synced, then written with no sync.
fn wal_database_with_an_unsynced_row(vfs: &CrashVfs) -> Connection {
    let connection = open(vfs);
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;
             CREATE TABLE item (value TEXT); INSERT INTO item VALUES ('synced');
             PRAGMA synchronous = OFF; INSERT INTO item VALUES ('unsynced');",
        )
        .unwrap();
    connection
}

/// Commits each value in its own transaction.
fn insert(connection: &Connection, values: &[&str]) {
    for value in values {
        connection
            .execute("INSERT INTO item VALUES (?1)", [value])
            .unwrap();
    }
}

fn landed<'a>(crash: &'a Crash, path: &str) -> Option<&'a Landed> {
    crash
        .files
        .iter()
        .find(|file| file.path == path)
        .map(|file| &file.landed)
}

/// A WAL database whose table is synced, then that syncs only at
/// checkpoints, as `synchronous = NORMAL` does.
fn wal_database(vfs: &CrashVfs) -> Connection {
    let connection = open(vfs);
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;
             CREATE TABLE item (value TEXT); PRAGMA synchronous = NORMAL;",
        )
        .unwrap();
    connection
}

/// A seed whose power cut, after [`wal_database`] and four commits, tears
/// one of the WAL's unsynced writes (found by trying seeds).
const TORN_WAL_SEED: u64 = 0;

#[test]
fn a_torn_write_leaves_a_wal_database_passing_its_integrity_check() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("crash-vfs"), TORN_WAL_SEED).unwrap();
    let crashed = wal_database(&vfs);
    insert(&crashed, &["one", "two", "three", "four"]);

    let crash = vfs.crash(CrashKind::PowerCut);

    // Torn mid-write: some but not all of one write's bytes landed, which
    // a VFS that only drops whole writes never gives.
    assert!(
        matches!(
            landed(&crash, "run.sqlite-wal"),
            Some(Landed::Torn { bytes, .. }) if *bytes > 0
        ),
        "the seed tears a WAL write mid-way: {crash:?}"
    );
    after_crash(&vfs, DATABASE).unwrap();
}

/// The crash and the values left after a power cut drawn from `seed`.
fn power_cut(env: &TestEnv, seed: u64) -> (Crash, Vec<String>) {
    let vfs = CrashVfs::register(&env.unique_name("crash-vfs"), seed).unwrap();
    let crashed = wal_database(&vfs);
    insert(&crashed, &["one", "two", "three", "four"]);
    let crash = vfs.crash(CrashKind::PowerCut);
    (crash, values(&after_crash(&vfs, DATABASE).unwrap()))
}

#[test]
fn the_same_seed_gives_the_same_power_cut_twice() {
    let env = TestEnv::new();

    let (first, second) = (power_cut(&env, env.seed()), power_cut(&env, env.seed()));

    assert_eq!(first, second);
}

#[test]
fn another_seed_can_give_another_power_cut() {
    let env = TestEnv::new();

    let (first, second) = (power_cut(&env, TORN_WAL_SEED), power_cut(&env, 4));

    assert_ne!(first, second);
}

/// A seed whose power cut lands part of a journal-less database's writes
/// (found by trying seeds; a seed that drops them all leaves an empty, whole
/// database).
const DAMAGING_SEED: u64 = 3;

#[test]
fn after_crash_fails_a_database_written_without_a_journal_through_a_power_cut() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("crash-vfs"), DAMAGING_SEED).unwrap();
    let crashed = open(&vfs);
    // Persist the file's directory entry first so the power cut exercises torn
    // writes on an existing file rather than dropping the file's creation.
    vfs.sync_dir("");
    crashed
        .execute_batch(
            "PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;
             CREATE TABLE item (value TEXT); CREATE INDEX item_value ON item (value);
             WITH RECURSIVE counter(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM counter WHERE n < 2000)
             INSERT INTO item SELECT printf('value %d', n) FROM counter;",
        )
        .unwrap();
    vfs.crash(CrashKind::PowerCut);

    let checked = after_crash(&vfs, DATABASE);

    assert!(
        matches!(checked, Err(AfterCrashError::Damaged { .. })),
        "{checked:?}"
    );
}

#[test]
fn after_crash_fails_when_the_database_is_missing() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("crash-vfs"), env.seed()).unwrap();

    let checked = after_crash(&vfs, DATABASE);

    assert!(
        matches!(checked, Err(AfterCrashError::Open(_))),
        "{checked:?}"
    );
}

#[test]
fn a_second_crash_vfs_under_one_name_is_refused() {
    let env = TestEnv::new();
    let name = env.unique_name("crash-vfs");
    let _first = CrashVfs::register(&name, env.seed()).unwrap();

    let second = CrashVfs::register(&name, env.seed());

    assert!(
        matches!(second, Err(CrashVfsError::NameTaken { .. })),
        "{second:?}"
    );
}

fn error_code(error: &rusqlite::Error) -> Option<ErrorCode> {
    error.sqlite_error_code()
}

#[rstest]
#[case::process(CrashKind::Process)]
#[case::power_cut(CrashKind::PowerCut)]
fn a_connection_opened_before_a_crash_fails_its_next_io(#[case] kind: CrashKind) {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("crash-vfs"), env.seed()).unwrap();
    let crashed = wal_database_with_an_unsynced_row(&vfs);
    vfs.crash(kind);

    let write = crashed.execute("INSERT INTO item VALUES ('after the crash')", []);

    assert_eq!(
        write.as_ref().map_err(error_code),
        Err(Some(ErrorCode::SystemIoFailure))
    );
}

#[rstest]
#[case::error(IoFault::Error, ErrorCode::SystemIoFailure)]
#[case::full(IoFault::Full, ErrorCode::DiskFull)]
fn an_injected_fault_reaches_the_caller_as_its_io_error(
    #[case] fault: IoFault,
    #[case] code: ErrorCode,
) {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("crash-vfs"), env.seed()).unwrap();
    let connection = open(&vfs);
    connection
        .execute_batch("CREATE TABLE item (value TEXT);")
        .unwrap();
    vfs.fail_at(vfs.operations(), fault);

    let write = connection.execute("INSERT INTO item VALUES ('refused')", []);

    assert_eq!(write.as_ref().map_err(error_code), Err(Some(code)));
}

#[test]
fn an_unsynced_write_survives_a_process_crash() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("crash-vfs"), env.seed()).unwrap();
    let _crashed = wal_database_with_an_unsynced_row(&vfs);

    vfs.crash(CrashKind::Process);

    let reopened = after_crash(&vfs, DATABASE).unwrap();
    assert_eq!(values(&reopened), ["synced", "unsynced"]);
}

#[test]
fn an_unsynced_write_is_gone_after_a_power_cut() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("crash-vfs"), env.seed()).unwrap();
    let _crashed = wal_database_with_an_unsynced_row(&vfs);

    vfs.crash(CrashKind::PowerCut);

    let reopened = after_crash(&vfs, DATABASE).unwrap();
    assert_eq!(values(&reopened), ["synced"]);
}

/// `Debug` names the VFS and reads nothing behind it: neither the disk's
/// bytes nor the shared memory SQLite may be writing through its address.
#[test]
fn a_vfs_debugs_as_its_name_alone() {
    let env = TestEnv::new();
    let name = env.unique_name("crash-vfs");
    let vfs = CrashVfs::register(&name, 1).unwrap();
    let connection = wal_database(&vfs);
    insert(&connection, &["one"]);

    let shown = format!("{vfs:?}");

    assert_eq!(shown, format!("CrashVfs {{ name: {name:?}, .. }}"));
}

/// A file whose durable bytes are `abc` and whose unsynced changes are
/// a write of `XY` at 1, a truncation to 2 bytes and a write of `Z` at 3.
fn file_with_three_changes() -> File {
    File {
        durable: b"abc".to_vec(),
        current: b"aXY Z".to_vec(),
        unsynced: vec![
            Change::Write {
                offset: 1,
                data: b"XY".to_vec(),
            },
            Change::Truncate { size: 2 },
            Change::Write {
                offset: 3,
                data: b"Z".to_vec(),
            },
        ],
    }
}

#[rstest]
#[case::none(Landed::None, b"abc".as_slice())]
#[case::reordered(Landed::Reordered { changes: vec![2, 0] }, b"aXYZ".as_slice())]
#[case::torn_at_a_truncation(Landed::Torn { whole: 1, bytes: 0 }, b"aXY".as_slice())]
#[case::torn_mid_write(Landed::Torn { whole: 0, bytes: 1 }, b"aXc".as_slice())]
fn a_power_cut_lands_on_the_durable_bytes_what_it_drew(
    #[case] landed: Landed,
    #[case] expected: &[u8],
) {
    let mut file = file_with_three_changes();

    file.land(&landed);

    assert_eq!(file.durable, expected);
    assert_eq!(file.current, expected);
}

/// A benchmark reads what a commit at SQLite's full sync costs from here
/// (ADR 0140).
#[test]
fn the_vfs_counts_each_sync_of_a_commit() {
    let vfs = CrashVfs::register("counts-syncs", 0).unwrap();
    let connection = open(&vfs);
    connection
        .execute_batch("PRAGMA journal_mode = DELETE; PRAGMA synchronous = FULL; CREATE TABLE item (value TEXT);")
        .unwrap();
    let before = vfs.syncs();

    connection
        .execute("INSERT INTO item (value) VALUES ('one')", [])
        .unwrap();

    assert!(vfs.syncs() > before);
}

#[test]
fn unsynced_create_disappears_on_power_cut() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("dir-create-unsynced"), env.seed()).unwrap();
    vfs.write_file("state/head.json", b"v1");
    assert!(vfs.sync_file("state/head.json"));

    let crash = vfs.crash(CrashKind::PowerCut);

    assert!(!vfs.exists("state/head.json"));
    assert_eq!(crash.directories.len(), 1);
    assert_eq!(crash.directories[0].path, "state");
    assert_eq!(crash.directories[0].landed, LandedDir::None);
}

#[test]
fn synced_create_survives_power_cut() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("dir-create-synced"), env.seed()).unwrap();
    vfs.write_file("state/head.json", b"v1");
    assert!(vfs.sync_file("state/head.json"));
    vfs.sync_dir("state");

    let crash = vfs.crash(CrashKind::PowerCut);

    assert_eq!(crash.directories, []);
    assert_eq!(
        vfs.read_file("state/head.json").as_deref(),
        Some(b"v1".as_slice())
    );
}

#[test]
fn unsynced_rename_reverts_on_power_cut() {
    let env = TestEnv::new();

    for seed in 0..16 {
        let vfs = CrashVfs::register(
            &env.unique_name(&format!("dir-rename-unsynced-{seed}")),
            seed,
        )
        .unwrap();
        vfs.write_file("state/head.json", b"old");
        assert!(vfs.sync_file("state/head.json"));
        vfs.sync_dir("state");
        vfs.write_file("state/.head.tmp", b"new");
        assert!(vfs.sync_file("state/.head.tmp"));
        assert!(vfs.rename_file("state/.head.tmp", "state/head.json"));

        let crash = vfs.crash(CrashKind::PowerCut);

        assert_eq!(
            vfs.read_file("state/head.json").as_deref(),
            Some(b"old".as_slice()),
            "seed {seed}: unsynced rename must not be durable: {crash:?}"
        );
    }
}

#[test]
fn synced_rename_survives_power_cut() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("dir-rename-synced"), env.seed()).unwrap();
    vfs.write_file("state/head.json", b"old");
    assert!(vfs.sync_file("state/head.json"));
    vfs.sync_dir("state");
    vfs.write_file("state/.head.tmp", b"new");
    assert!(vfs.sync_file("state/.head.tmp"));
    assert!(vfs.rename_file("state/.head.tmp", "state/head.json"));
    vfs.sync_dir("state");

    vfs.crash(CrashKind::PowerCut);

    assert_eq!(
        vfs.read_file("state/head.json").as_deref(),
        Some(b"new".as_slice())
    );
    assert!(!vfs.exists("state/.head.tmp"));
}

#[test]
fn unsynced_unlink_reverts_on_power_cut() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("dir-unlink-unsynced"), env.seed()).unwrap();
    vfs.write_file("state/lock", b"held");
    assert!(vfs.sync_file("state/lock"));
    vfs.sync_dir("state");
    assert!(vfs.unlink_file("state/lock"));

    vfs.crash(CrashKind::PowerCut);

    assert_eq!(
        vfs.read_file("state/lock").as_deref(),
        Some(b"held".as_slice())
    );
}

#[test]
fn synced_unlink_persists_through_power_cut() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("dir-unlink-synced"), env.seed()).unwrap();
    vfs.write_file("state/lock", b"held");
    assert!(vfs.sync_file("state/lock"));
    vfs.sync_dir("state");
    assert!(vfs.unlink_file("state/lock"));
    vfs.sync_dir("state");

    vfs.crash(CrashKind::PowerCut);

    assert!(!vfs.exists("state/lock"));
}

#[rstest]
#[case::only_source_synced(true, false, false, false)]
#[case::only_destination_synced(false, true, true, true)]
#[case::both_dirs_synced(true, true, false, true)]
fn cross_directory_rename_requires_both_parent_dirs_synced(
    #[case] sync_src: bool,
    #[case] sync_dst: bool,
    #[case] expect_src: bool,
    #[case] expect_dst: bool,
) {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("dir-cross-rename"), env.seed()).unwrap();
    vfs.write_file("src/item", b"moved");
    assert!(vfs.sync_file("src/item"));
    vfs.sync_dir("src");
    assert!(vfs.rename_file("src/item", "dst/item"));
    if sync_src {
        vfs.sync_dir("src");
    }
    if sync_dst {
        vfs.sync_dir("dst");
    }

    vfs.crash(CrashKind::PowerCut);

    assert_eq!(
        (vfs.exists("src/item"), vfs.exists("dst/item")),
        (expect_src, expect_dst)
    );
    if expect_dst {
        assert_eq!(
            vfs.read_file("dst/item").as_deref(),
            Some(b"moved".as_slice())
        );
    }
}

#[rstest]
#[case::none(LandedDir::None, &[("kept", 0)])]
#[case::prefix_one(LandedDir::Prefix { count: 1 }, &[("kept", 0), ("tmp", 1)])]
#[case::prefix_two(LandedDir::Prefix { count: 2 }, &[("kept", 1)])]
#[case::reordered_rename_without_create(
    LandedDir::Reordered { changes: vec![1] },
    &[("kept", 0)],
)]
#[case::reordered_create_and_unlink(
    LandedDir::Reordered { changes: vec![0, 2] },
    &[("tmp", 1)],
)]
#[case::all(LandedDir::All, &[])]
fn directory_land_applies_the_drawn_mutations(
    #[case] landed: LandedDir,
    #[case] expected: &[(&str, u64)],
) {
    let mut directory = Directory {
        durable: BTreeMap::from([("kept".to_owned(), InodeId(0))]),
        current: BTreeMap::new(),
        unsynced: vec![
            DirChange::Create {
                name: "tmp".to_owned(),
                inode: InodeId(1),
            },
            DirChange::Rename {
                from: "tmp".to_owned(),
                to: "kept".to_owned(),
            },
            DirChange::Unlink {
                name: "kept".to_owned(),
            },
        ],
    };

    directory.land(&landed);

    let expected: BTreeMap<String, InodeId> = expected
        .iter()
        .map(|(name, id)| ((*name).to_owned(), InodeId(*id)))
        .collect();
    assert_eq!(directory.durable, expected);
    assert_eq!(directory.current, expected);
    assert_eq!(directory.unsynced, []);
}

#[test]
fn resurrected_unlinked_create_still_lands_and_clears_its_unsynced_writes_on_power_cut() {
    let env = TestEnv::new();
    let payload = b"unsynced-bytes-must-not-survive-whole";
    let mut saw_resurrected = false;

    for seed in 0_u64..64 {
        let vfs = CrashVfs::register(&env.unique_name(&format!("resurrect-{seed}")), seed).unwrap();
        vfs.write_file("state/ephemeral", payload);
        assert!(vfs.unlink_file("state/ephemeral"));

        let crash = vfs.crash(CrashKind::PowerCut);

        assert!(
            crash
                .files
                .iter()
                .any(|file| file.path == "state/ephemeral"),
            "seed {seed}: unlinked-before-sync_dir inode must be landed and reported in crash.files"
        );
        if let Some(bytes) = vfs.read_file("state/ephemeral") {
            saw_resurrected = true;
            assert_ne!(
                bytes.as_slice(),
                payload.as_slice(),
                "seed {seed}: resurrected file must not retain 100% of unsynced bytes across PowerCut"
            );
            // Second crash must see zero stale unsynced writes left over from before the first crash.
            let second = vfs.crash(CrashKind::PowerCut);
            assert_eq!(
                second.files,
                [],
                "seed {seed}: no stale unsynced writes after crash"
            );
        }
    }

    assert!(
        saw_resurrected,
        "seed sweep must exercise at least one resurrected Create after unlink"
    );
}

#[test]
fn windows_paths_normalize_sync_dir_and_preserve_separators_in_crash_reports() {
    assert_eq!(
        split_parent(r"C:\tmp\seed-0\audit.sqlite"),
        (r"C:\tmp\seed-0".to_owned(), "audit.sqlite".to_owned())
    );
    assert_eq!(normalize_dir(r"C:\tmp\seed-0\"), r"C:\tmp\seed-0");
    assert_eq!(
        join_path(r"C:\tmp\seed-0", "audit.sqlite"),
        r"C:\tmp\seed-0\audit.sqlite"
    );
    assert_eq!(
        split_parent(r"C:\audit.sqlite"),
        (r"C:\".to_owned(), "audit.sqlite".to_owned())
    );
    assert_eq!(normalize_dir(r"C:\"), r"C:\");
    assert_eq!(join_path(r"C:\", "audit.sqlite"), r"C:\audit.sqlite");

    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("windows-paths"), env.seed()).unwrap();
    vfs.write_file(r"C:\tmp\seed-0\state.json", b"unsynced");
    vfs.sync_dir(r"C:\tmp\seed-0\");

    let crash = vfs.crash(CrashKind::PowerCut);

    assert_eq!(crash.directories, []);
    assert!(vfs.exists(r"C:\tmp\seed-0\state.json"));
    assert_eq!(crash.files.len(), 1);
    assert_eq!(crash.files[0].path, r"C:\tmp\seed-0\state.json");
}

#[test]
fn process_crash_preserves_unsynced_create_rename_and_unlink() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("dir-process-crash"), env.seed()).unwrap();
    vfs.write_file("state/keep", b"old");
    vfs.write_file("state/remove", b"gone");
    assert!(vfs.sync_file("state/keep"));
    assert!(vfs.sync_file("state/remove"));
    vfs.sync_dir("state");

    vfs.write_file("state/created", b"fresh");
    vfs.write_file("state/tmp", b"renamed");
    assert!(vfs.rename_file("state/tmp", "state/keep"));
    assert!(vfs.unlink_file("state/remove"));
    let crash = vfs.crash(CrashKind::Process);

    assert_eq!(crash.directories.len(), 1);
    assert_eq!(crash.directories[0].landed, LandedDir::All);
    assert_eq!(
        vfs.read_file("state/created").as_deref(),
        Some(b"fresh".as_slice())
    );
    assert_eq!(
        vfs.read_file("state/keep").as_deref(),
        Some(b"renamed".as_slice())
    );
    assert!(!vfs.exists("state/tmp"));
    assert!(!vfs.exists("state/remove"));
}

#[test]
fn sqlite_create_without_sync_disappears_on_power_cut() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("sqlite-unsynced-create"), env.seed()).unwrap();
    let connection = open(&vfs);
    connection
        .execute_batch(
            "PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF; CREATE TABLE item (value TEXT);",
        )
        .unwrap();

    vfs.crash(CrashKind::PowerCut);

    assert!(!vfs.exists(DATABASE));
    assert!(matches!(
        after_crash(&vfs, DATABASE),
        Err(AfterCrashError::Open(_))
    ));
}
