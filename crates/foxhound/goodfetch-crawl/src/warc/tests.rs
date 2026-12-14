//! Crash VFS property tests for WARC committed-length cut-back on resume
//! (spec #582, #1037; ADRs 0060, 0105 and 0122): pairs real SQLite `warc_files`
//! on [`CrashVfs`] with [`RunTrace`]'s WARC writer across random sequences of
//! commits, rollovers, whole uncommitted appends, mid-record torn bytes, and
//! process/power-cut kills, proving that resuming cuts every file back to its
//! committed length with zero torn records and clean replay.
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous CrashVfs test inspecting WARC files and SQLite directly"
)]

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::mask::{Masks, Redaction};
use goodfetch_engine::response_cache::{CacheRequest, ResponseHead};
use goodfetch_engine::response_recording::{Answer, Replay, SanitizedExchange};
use goodfetch_engine::run_trace::{CommittedWarcFile, RunTrace, WarcOutputConfig, warc_filename};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::warc::{self, RecordType};
use goodfetch_frontier::Url;
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::{CrashKind, CrashVfs, TestEnv, after_crash};
use proptest::prelude::*;
use rusqlite::{Connection, OpenFlags};
use tokio_util::bytes::Bytes;

use super::{TABLES, read_committed, record_committed};

#[derive(Clone, Debug)]
enum Step {
    /// Append an exchange to WARC and commit its length in SQLite (with or
    /// without an immediate SQLite sync to exercise unsynced power-cut rollback).
    Commit { synced: bool },
    /// Append a whole exchange to WARC without committing it in SQLite.
    UncommittedAppend,
    /// Write `torn_bytes` random partial bytes onto either the active WARC file
    /// or a rolled-over next-sequence file without committing in SQLite.
    TearTail {
        next_sequence: bool,
        torn_bytes: usize,
    },
    /// Crash SQLite via `CrashVfs`, recover via `after_crash`, resume
    /// `RunTrace` with `warc_configure`, and assert zero torn records.
    CrashAndResume(CrashKind),
}

fn step_strategy() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => any::<bool>().prop_map(|synced| Step::Commit { synced }),
        2 => Just(Step::UncommittedAppend),
        3 => (any::<bool>(), 1_usize..=192).prop_map(|(next_sequence, torn_bytes)| {
            Step::TearTail {
                next_sequence,
                torn_bytes,
            }
        }),
        3 => prop_oneof![Just(CrashKind::Process), Just(CrashKind::PowerCut)]
            .prop_map(Step::CrashAndResume),
    ]
}

fn make_exchange(seq: u64) -> SanitizedExchange {
    let url = Url::parse(&format!("https://warc-crash.test/page/{seq}")).unwrap();
    let request = CacheRequest::new("GET", &url, &[], Bytes::new());
    let head = ResponseHead {
        status: 200,
        headers: vec![("content-type".to_owned(), "text/html".to_owned())],
    };
    let body = Bytes::from(format!(
        "<!doctype html><html><body><h1>Page {seq}</h1><p>{}</p></body></html>",
        "payload-".repeat(8)
    ));
    SanitizedExchange::from_raw(
        &Masks::new(),
        request,
        head,
        body,
        false,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seq),
    )
}

fn open_crash_db(vfs: &CrashVfs, db_path: &str, init: bool) -> Connection {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags_and_vfs(db_path, flags, vfs.name())
        .expect("open crash VFS database");
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;")
        .expect("enable WAL and FULL sync on crash VFS");
    if init {
        for stmt in TABLES.statements {
            conn.execute_batch(stmt).expect("create warc_files table");
        }
    }
    conn
}

fn configure_trace(
    owner: &Arc<TaskOwner>,
    env: &TestEnv,
    warc_dir: &Path,
    run_id: &RunId,
    gzip: bool,
    max_file_size: u64,
    committed: Vec<CommittedWarcFile>,
) -> RunTrace {
    let trace = RunTrace::new(
        Arc::clone(owner),
        env.folder(),
        Masks::new().for_run(Redaction::On),
        CountedWork::default(),
        false,
    );
    let config = WarcOutputConfig {
        folder: warc_dir.to_path_buf(),
        run_id: run_id.clone(),
        software: "Foxhound test".to_owned(),
        gzip,
        max_file_size,
        now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        id_seed: 42,
        committed,
    };
    goodfetch_test_support::runtime()
        .block_on(trace.warc_configure(config))
        .expect("warc_configure must succeed on fresh start or resume");
    trace
}

fn warc_files_in(dir: &Path) -> Vec<PathBuf> {
    if !dir.exists() {
        return Vec::new();
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            path.is_file().then_some(path)
        })
        .collect();
    files.sort();
    files
}

fn verify_warc_matches_committed(warc_dir: &Path, committed: &[CommittedWarcFile]) {
    let disk_files = warc_files_in(warc_dir);
    let disk_names: BTreeSet<String> = disk_files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    let expected_names: BTreeSet<String> = committed.iter().map(|c| c.filename.clone()).collect();
    assert_eq!(
        disk_names, expected_names,
        "uncommitted WARC files must be removed on resume"
    );

    let mut all_response_urls = Vec::new();
    for entry in committed {
        let path = warc_dir.join(&entry.filename);
        let bytes = Bytes::from(std::fs::read(&path).expect("read committed WARC file"));
        assert_eq!(
            u64::try_from(bytes.len()).unwrap(),
            entry.committed_length,
            "WARC file {} must match its committed length exactly",
            entry.filename
        );
        let parsed = warc::read(&bytes, 100).unwrap_or_else(|e| {
            panic!(
                "resumed WARC {} must hold no torn record: {e}",
                entry.filename
            )
        });
        assert_eq!(
            parsed.first().map(warc::Record::record_type),
            Some(RecordType::Warcinfo),
            "every committed WARC file starts with warcinfo"
        );
        let replay = Replay::open(&bytes, Masks::new(), 100)
            .expect("resumed WARC file must open cleanly as a Response recording");
        for record in &parsed {
            if record.record_type() == RecordType::Response
                && let Some(uri) = record.target_uri()
            {
                let url = Url::parse(uri).unwrap();
                let req = CacheRequest::new("GET", &url, &[], Bytes::new());
                assert!(
                    matches!(replay.answer(&req), Answer::Answered { .. }),
                    "recorded response for {uri} must replay cleanly without truncation"
                );
                all_response_urls.push(uri.to_owned());
            }
        }
    }
    assert!(
        committed.is_empty() || !all_response_urls.is_empty(),
        "committed WARC files must hold at least one complete response record"
    );
}

proptest! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    /// Across random sequences of commits, rollovers, uncommitted appends,
    /// mid-record torn bytes, and `CrashVfs` process/power-cut crashes, resuming
    /// cuts every WARC file back to its SQLite-committed length and leaves zero
    /// torn records (ADRs 0060, 0105, 0122; spec #582, #1037).
    ///
    /// Covers: `story:6-302`, `setting:warc.enabled`, `setting:warc.compression`, `setting:warc.max_file_size`
    #[test]
    fn crash_vfs_resume_cuts_warc_to_committed_length_with_no_torn_records(
        seed in any::<u64>(),
        gzip in any::<bool>(),
        max_file_size in prop_oneof![Just(512_u64), Just(1400_u64), Just(65536_u64)],
        steps in proptest::collection::vec(step_strategy(), 3..=16),
    ) {
        let env = TestEnv::new();
        let warc_dir = env.folder().join("warc");
        let run_id = RunId::parse("warc-crash-run").expect("valid run id");
        let folder = env
            .folder()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .replace(' ', "-");
        let vfs = CrashVfs::register(&format!("warc-crash-{folder}"), seed)
            .expect("register CrashVfs");
        let db_path = "/warc-crash/run.sqlite";

        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let runtime = goodfetch_test_support::runtime();
        let mut conn = open_crash_db(&vfs, db_path, true);
        let mut trace = configure_trace(&owner, &env, &warc_dir, &run_id, gzip, max_file_size, Vec::new());
        let mut next_seq = 1_u64;
        // Track whether an uncommitted write/tear happened since the last crash
        // (matching production's rollback/resume invariant).
        let mut dirty_warc = false;

        for step in steps {
            match step {
                Step::Commit { synced } => {
                    if dirty_warc {
                        // Before committing after an uncommitted/torn tail, a real
                        // Run would have rolled back or crashed+resumed; skip here
                        // so only crashes leave uncommitted tails on disk.
                        continue;
                    }
                    let exchange = make_exchange(next_seq);
                    next_seq += 1;
                    let touched = runtime
                        .block_on(trace.warc_append(vec![exchange]))
                        .expect("warc_append succeeds");
                    // In WAL mode, synchronous = NORMAL leaves commits unsynced for
                    // power-cut rollback without damaging the database (matching
                    // RunState's BatchSync::Never); synchronous = OFF can corrupt
                    // main-DB pages on a power cut and is only valid with RunState's
                    // unclean-file discard mark.
                    let sync_mode = if synced { "FULL" } else { "NORMAL" };
                    conn.execute_batch(&format!("PRAGMA synchronous = {sync_mode};"))
                        .expect("set synchronous mode");
                    let tx = conn.transaction().expect("begin tx");
                    record_committed(&tx, &touched).expect("record committed WARC length");
                    tx.commit().expect("commit warc_files");
                }
                Step::UncommittedAppend => {
                    if dirty_warc {
                        continue;
                    }
                    let exchange = make_exchange(next_seq);
                    next_seq += 1;
                    let _ = runtime
                        .block_on(trace.warc_append(vec![exchange]))
                        .expect("uncommitted warc_append succeeds");
                    dirty_warc = true;
                }
                Step::TearTail {
                    next_sequence,
                    torn_bytes,
                } => {
                    let committed = read_committed(&conn).expect("read committed");
                    std::fs::create_dir_all(&warc_dir).unwrap();
                    let target_seq = match committed.last() {
                        Some(last) if next_sequence => last.sequence + 1,
                        Some(last) => last.sequence,
                        None => 1,
                    };
                    let filename = warc_filename(&run_id, target_seq, gzip);
                    let path = warc_dir.join(filename);
                    let mut file = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                        .expect("open WARC file for torn tail");
                    let garbage: Vec<u8> = (0..torn_bytes)
                        .map(|i| u8::try_from((i.wrapping_mul(37) ^ 0x5A) & 0xFF).unwrap())
                        .collect();
                    file.write_all(&garbage).expect("write torn tail");
                    file.flush().expect("flush torn tail");
                    dirty_warc = true;
                }
                Step::CrashAndResume(kind) => {
                    // Crash the VFS before dropping the open connection so SQLite
                    // cannot run a clean-close WAL checkpoint before the crash.
                    let _ = vfs.crash(kind);
                    drop(trace);
                    drop(conn);
                    conn = after_crash(&vfs, db_path)
                        .expect("SQLite on CrashVfs must pass integrity_check after crash");
                    // Ensure table exists if an unsynced power cut rolled back before table creation synced.
                    for stmt in TABLES.statements {
                        conn.execute_batch(stmt).expect("ensure warc_files table");
                    }
                    let committed = read_committed(&conn).expect("read committed after crash");
                    trace = configure_trace(
                        &owner,
                        &env,
                        &warc_dir,
                        &run_id,
                        gzip,
                        max_file_size,
                        committed.clone(),
                    );
                    verify_warc_matches_committed(&warc_dir, &committed);
                    dirty_warc = false;
                }
            }
        }

        // Final crash-and-resume check at the end of every generated sequence.
        let _ = vfs.crash(CrashKind::Process);
        drop(trace);
        drop(conn);
        conn = after_crash(&vfs, db_path).expect("final integrity_check after crash");
        for stmt in TABLES.statements {
            conn.execute_batch(stmt).expect("ensure warc_files table");
        }
        let committed = read_committed(&conn).expect("final read committed");
        let trace = configure_trace(
            &owner,
            &env,
            &warc_dir,
            &run_id,
            gzip,
            max_file_size,
            committed.clone(),
        );
        verify_warc_matches_committed(&warc_dir, &committed);

        // One more commit after final resume must succeed and remain valid.
        let final_exchange = make_exchange(next_seq);
        let touched = runtime
            .block_on(trace.warc_append(vec![final_exchange]))
            .expect("append after resume succeeds");
        conn.execute_batch("PRAGMA synchronous = FULL;")
            .expect("set FULL sync");
        let tx = conn.transaction().expect("begin final tx");
        record_committed(&tx, &touched).expect("record final committed WARC");
        tx.commit().expect("commit final tx");
        let final_committed = read_committed(&conn).expect("read final committed");
        verify_warc_matches_committed(&warc_dir, &final_committed);
    }
}
