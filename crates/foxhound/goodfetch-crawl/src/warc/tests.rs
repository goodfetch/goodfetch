//! Crash VFS model tests for WARC 1.1 committed-length cut-back on resume
//! (ADR 0060, ADR 0122; spec #582, #1037).
//!
//! Runs randomized sequences of crawl attempts that append WARC exchanges via
//! `RunTrace` and commit `warc_files` inside the same SQLite transaction on a
//! `CrashVfs`-backed run file, injects process crashes and power cuts at random
//! points (including mid-attempt before SQLite commit, after commit with torn
//! tails appended past `committed_length`, and with uncommitted rollover
//! files), verifies `PRAGMA integrity_check` via `after_crash`, resumes the
//! Run, and asserts every WARC file holds only whole committed records and
//! replays cleanly as a Response recording.
#![expect(
    clippy::disallowed_methods,
    reason = "crash VFS model test verifying SQLite + WARC file recovery outside Shared paths (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::mask::{Masks, Redaction};
use goodfetch_engine::response_cache::{CacheRequest, ResponseHead};
use goodfetch_engine::response_recording::{Answer, Replay, SanitizedExchange};
use goodfetch_engine::run_state::{Durability, RunState, RunStateOptions, RunStateTables};
use goodfetch_engine::run_trace::{CommittedWarcFile, RunTrace, WarcOutputConfig, warc_filename};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::warc::{self, RecordType};
use goodfetch_frontier::Url;
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::{CrashKind, CrashVfs, TestEnv, after_crash, proptest_config, runtime};
use proptest::prelude::*;
use tokio_util::bytes::Bytes;

use super::{TABLES as WARC_TABLES, read_committed, record_committed};

const ATTEMPTS_TABLE: RunStateTables = RunStateTables {
    name: "warc-crash-test-attempts",
    statements: &["CREATE TABLE IF NOT EXISTS committed_pages ( \
            page_index INTEGER NOT NULL PRIMARY KEY, \
            url TEXT NOT NULL, \
            body TEXT NOT NULL \
        ) STRICT"],
};

#[derive(Clone, Copy, Debug)]
enum KillStyle {
    /// Killed after `warc_append` wrote bytes to disk, before SQLite committed.
    BeforeSqliteCommit,
    /// Killed after SQLite committed (may or may not survive a `PowerCut`), with
    /// random torn bytes appended to the active WARC file.
    AfterCommitWithTornTail,
    /// Killed after SQLite committed, with an extra uncommitted rollover file
    /// left behind in `warc.folder`.
    AfterCommitWithOrphanRollover,
}

#[derive(Clone, Debug)]
struct CrashScenario {
    gzip: bool,
    crash_kind: CrashKind,
    durability_full: bool,
    kill_at: usize,
    kill_style: KillStyle,
    torn_bytes: Vec<u8>,
    page_count: usize,
    /// Small rollover threshold to force multi-file WARC sequences.
    max_file_size: u64,
}

fn scenario_strategy() -> impl Strategy<Value = CrashScenario> {
    (
        any::<bool>(),
        prop_oneof![Just(CrashKind::Process), Just(CrashKind::PowerCut)],
        any::<bool>(),
        3_usize..=7,
        prop_oneof![
            Just(KillStyle::BeforeSqliteCommit),
            Just(KillStyle::AfterCommitWithTornTail),
            Just(KillStyle::AfterCommitWithOrphanRollover),
        ],
        prop::collection::vec(any::<u8>(), 1..=64),
        prop_oneof![Just(350_u64), Just(900_u64), Just(65_536_u64)],
    )
        .prop_flat_map(
            |(
                gzip,
                crash_kind,
                durability_full,
                page_count,
                kill_style,
                torn_bytes,
                max_file_size,
            )| {
                (0_usize..page_count).prop_map(move |kill_at| CrashScenario {
                    gzip,
                    crash_kind,
                    durability_full,
                    kill_at,
                    kill_style,
                    torn_bytes: torn_bytes.clone(),
                    page_count,
                    max_file_size,
                })
            },
        )
}

fn page_exchange(index: usize) -> SanitizedExchange {
    let url = Url::parse(&format!("https://crash-warc.test/page-{index}")).expect("valid url");
    let body = format!("<h1>Page {index}</h1><p>payload-{index:04}</p>");
    let request = CacheRequest::new(
        "GET",
        &url,
        &[("accept".to_owned(), "text/html".to_owned())],
        Bytes::new(),
    );
    let head = ResponseHead {
        status: 200,
        headers: vec![(
            "content-type".to_owned(),
            "text/html; charset=utf-8".to_owned(),
        )],
    };
    SanitizedExchange::from_raw(
        &Masks::new(),
        request,
        head,
        Bytes::from(body.into_bytes()),
        false,
        SystemTime::UNIX_EPOCH,
    )
}

fn warc_config(
    folder: &Path,
    run_id: &RunId,
    gzip: bool,
    max_file_size: u64,
    committed: Vec<CommittedWarcFile>,
) -> WarcOutputConfig {
    WarcOutputConfig {
        folder: folder.to_owned(),
        run_id: run_id.clone(),
        software: "Foxhound crash-test".to_owned(),
        gzip,
        max_file_size,
        now: SystemTime::UNIX_EPOCH,
        id_seed: 1037,
        committed,
    }
}

async fn open_state(
    path: &Path,
    vfs: &CrashVfs,
    owner: &TaskOwner,
    durability_full: bool,
) -> RunState {
    let options = RunStateOptions {
        vfs: Some(vfs.name().to_owned()),
        durability: if durability_full {
            Durability::FULL
        } else {
            Durability::FAST
        },
        ..RunStateOptions::default()
    };
    RunState::open(
        path.to_owned(),
        &options,
        vec![WARC_TABLES, ATTEMPTS_TABLE],
        1,
        owner,
    )
    .await
    .expect("run state opens on crash VFS")
}

fn read_committed_pages(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<BTreeMap<usize, (String, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT page_index, url, body FROM committed_pages ORDER BY page_index ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        let idx: i64 = row.get(0)?;
        let url: String = row.get(1)?;
        let body: String = row.get(2)?;
        Ok((usize::try_from(idx).unwrap_or(0), (url, body)))
    })?;
    rows.collect()
}

async fn run_pre_crash_phase(
    scenario: &CrashScenario,
    db_path: &Path,
    trace_dir: &Path,
    warc_folder: &Path,
    run_id: &RunId,
    vfs: &CrashVfs,
) {
    let owner1 = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let state1 = open_state(db_path, vfs, &owner1, scenario.durability_full).await;
    let trace1 = RunTrace::new(
        Arc::clone(&owner1),
        trace_dir,
        Masks::new().for_run(Redaction::On),
        CountedWork::default(),
        false,
    );
    trace1
        .warc_configure(warc_config(
            warc_folder,
            run_id,
            scenario.gzip,
            scenario.max_file_size,
            Vec::new(),
        ))
        .await
        .expect("initial WARC configure succeeds");

    let mut last_touched: Vec<CommittedWarcFile> = Vec::new();
    for idx in 0..scenario.page_count {
        let exchange = page_exchange(idx);
        let url = exchange.url.clone();
        let body = String::from_utf8(exchange.response_body.clone()).expect("utf-8 body");
        let touched = trace1
            .warc_append(vec![exchange])
            .await
            .expect("warc_append before crash succeeds");
        if !touched.is_empty() {
            last_touched.clone_from(&touched);
        }
        if idx == scenario.kill_at && matches!(scenario.kill_style, KillStyle::BeforeSqliteCommit) {
            vfs.crash(scenario.crash_kind);
            break;
        }
        let commit_files = touched.clone();
        let written = state1
            .write(move |conn| {
                conn.execute(
                    "INSERT INTO committed_pages (page_index, url, body) VALUES (?1, ?2, ?3)",
                    (i64::try_from(idx).unwrap_or(0), &url, &body),
                )?;
                record_committed(conn, &commit_files)?;
                Ok(())
            })
            .await;
        assert!(
            written.is_ok(),
            "pre-crash commit must succeed: {written:?}"
        );
        if idx == scenario.kill_at {
            inject_post_commit_tail(scenario, warc_folder, run_id, &last_touched);
            vfs.crash(scenario.crash_kind);
            break;
        }
    }
    drop(state1);
    owner1.stop().await;
}

fn inject_post_commit_tail(
    scenario: &CrashScenario,
    warc_folder: &Path,
    run_id: &RunId,
    last_touched: &[CommittedWarcFile],
) {
    match scenario.kill_style {
        KillStyle::BeforeSqliteCommit => unreachable!(),
        KillStyle::AfterCommitWithTornTail => {
            if let Some(last) = last_touched.last() {
                let path = warc_folder.join(&last.filename);
                let mut f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .expect("open active WARC file for torn tail");
                f.write_all(&scenario.torn_bytes)
                    .expect("write torn tail bytes");
            }
        }
        KillStyle::AfterCommitWithOrphanRollover => {
            let orphan_seq = last_touched
                .last()
                .map_or(1, |f| f.sequence.saturating_add(1));
            let orphan_path = warc_folder.join(warc_filename(run_id, orphan_seq, scenario.gzip));
            std::fs::write(&orphan_path, &scenario.torn_bytes)
                .expect("write uncommitted orphan WARC file");
        }
    }
}

async fn run_resume_phase(
    scenario: &CrashScenario,
    db_path: &Path,
    trace_dir: &Path,
    warc_folder: &Path,
    run_id: &RunId,
    vfs: &CrashVfs,
) -> Vec<CommittedWarcFile> {
    let owner2 = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let state2 = open_state(db_path, vfs, &owner2, true).await;
    let surviving_committed = state2.read(read_committed).await.expect("read warc_files");
    let surviving_pages = state2
        .read(read_committed_pages)
        .await
        .expect("read committed_pages");
    let trace2 = RunTrace::new(
        Arc::clone(&owner2),
        trace_dir,
        Masks::new().for_run(Redaction::On),
        CountedWork::default(),
        false,
    );
    trace2
        .warc_configure(warc_config(
            warc_folder,
            run_id,
            scenario.gzip,
            scenario.max_file_size,
            surviving_committed.clone(),
        ))
        .await
        .expect("resume WARC configure cuts back cleanly");

    // Immediately after cut-back on resume, every surviving WARC file must match its
    // committed length and parse cleanly with zero torn records.
    for file in &surviving_committed {
        let path = warc_folder.join(&file.filename);
        let meta = std::fs::metadata(&path).expect("committed WARC file exists");
        assert_eq!(
            meta.len(),
            file.committed_length,
            "resume must cut {} back to committed length",
            file.filename
        );
        let bytes = std::fs::read(&path).expect("read cut-back WARC");
        warc::read(&Bytes::from(bytes), 100)
            .expect("cut-back WARC file must parse cleanly with no torn record");
    }

    for idx in 0..scenario.page_count {
        if surviving_pages.contains_key(&idx) {
            continue;
        }
        let exchange = page_exchange(idx);
        let url = exchange.url.clone();
        let body = String::from_utf8(exchange.response_body.clone()).expect("utf-8 body");
        let touched = trace2
            .warc_append(vec![exchange])
            .await
            .expect("resumed warc_append succeeds");
        let commit_files = touched.clone();
        state2
            .write(move |conn| {
                conn.execute(
                    "INSERT INTO committed_pages (page_index, url, body) VALUES (?1, ?2, ?3)",
                    (i64::try_from(idx).unwrap_or(0), &url, &body),
                )?;
                record_committed(conn, &commit_files)?;
                Ok(())
            })
            .await
            .expect("resumed SQLite commit succeeds");
    }

    let final_committed = state2
        .read(read_committed)
        .await
        .expect("read final warc_files");
    drop(state2);
    owner2.stop().await;
    final_committed
}

fn assert_final_warc_replayable(
    scenario: &CrashScenario,
    warc_folder: &Path,
    final_committed: &[CommittedWarcFile],
) {
    let mut disk_files: Vec<String> = std::fs::read_dir(warc_folder)
        .expect("read warc folder")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    disk_files.sort();
    let mut expected_files: Vec<String> =
        final_committed.iter().map(|f| f.filename.clone()).collect();
    expected_files.sort();
    assert_eq!(
        disk_files, expected_files,
        "no orphan or uncommitted WARC file may survive resume"
    );

    let mut combined = Vec::new();
    for file in final_committed {
        let path = warc_folder.join(&file.filename);
        let bytes = std::fs::read(&path).expect("read final WARC file");
        assert_eq!(
            u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            file.committed_length,
            "final WARC file length must match committed_length"
        );
        let records = warc::read(&Bytes::from(bytes.clone()), 100)
            .expect("final WARC file must parse cleanly as WARC 1.1");
        assert!(
            records
                .iter()
                .any(|r| r.record_type() == RecordType::Response),
            "each committed WARC file holds response records"
        );
        combined.extend_from_slice(&bytes);
    }

    let replay = Replay::open(&Bytes::from(combined), Masks::new(), 100)
        .expect("resumed WARC sequence opens as a Response recording");
    for idx in 0..scenario.page_count {
        let expected = page_exchange(idx);
        let url = Url::parse(&expected.url).expect("valid url");
        let req = CacheRequest::new("GET", &url, &[], Bytes::new());
        match replay.answer(&req) {
            Answer::Answered { served, .. } => {
                assert_eq!(served.head.status, 200);
                assert_eq!(served.body.as_ref(), expected.response_body.as_slice());
            }
            other => panic!(
                "expected replay Answered for {}, got {other:?}",
                expected.url
            ),
        }
    }
}

fn run_crash_scenario(scenario: &CrashScenario, case_id: u64) {
    let env = TestEnv::new();
    let db_path = env.folder().join("run.sqlite");
    let db_path_str = db_path.to_string_lossy().into_owned();
    let trace_dir = env.folder().join("trace");
    let warc_folder = env.folder().join("warc");
    let run_id = RunId::parse("warc-crash-vfs").expect("valid run id");
    let vfs = CrashVfs::register(
        &format!("warc-crash-{}-{case_id}", env.seed()),
        env.seed().wrapping_add(case_id),
    )
    .expect("crash VFS registers");

    runtime().block_on(async {
        run_pre_crash_phase(scenario, &db_path, &trace_dir, &warc_folder, &run_id, &vfs).await;
        let surviving_conn = after_crash(&vfs, &db_path_str).expect("SQLite must survive crash");
        drop(surviving_conn);
        let final_committed =
            run_resume_phase(scenario, &db_path, &trace_dir, &warc_folder, &run_id, &vfs).await;
        assert_final_warc_replayable(scenario, &warc_folder, &final_committed);
    });
}

/// Randomized crash-VFS proof (ADR 0060, ADR 0122; #339, #1037): killing a
/// WARC-enabled Run at a random point (process crash or power cut, with torn
/// tails or uncommitted rollover files) and resuming cuts every WARC file back
/// to its committed length with no torn record and replays every page cleanly.
///
/// Covers: story:6-302, setting:warc.enabled
#[test]
fn resumed_warc_files_cut_back_to_committed_length_with_no_torn_record_after_random_crash() {
    let mut runner = proptest::test_runner::TestRunner::new(proptest_config());
    let case_id = std::cell::Cell::new(0u64);
    runner
        .run(&scenario_strategy(), |scenario| {
            let next = case_id.get();
            case_id.set(next.wrapping_add(1));
            run_crash_scenario(&scenario, next);
            Ok(())
        })
        .expect("all WARC crash-VFS scenarios pass");
}
