#![expect(
    clippy::disallowed_methods,
    reason = "unit tests construct fixture SQLite files directly"
)]

use std::path::{Path, PathBuf};

use goodfetch_protocol::run::Lifecycle;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use serde_json::json;

use super::{EndedSourceError, read_ended_domain_snapshots, remove_ended_domain_state};
use crate::handoff::{
    RUN_FILE, attach_domain_state, mark_kept_partition_adopted, read_domain_state,
};
use crate::store::RUN_STATE_TABLES;

fn temp_run_file(label: &str) -> (goodfetch_test_support::TestEnv, PathBuf) {
    let env = goodfetch_test_support::TestEnv::new();
    let dir = env.home().join(label);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("run.sqlite");
    (env, path)
}

fn create_fixture_db(path: &Path, lifecycle: &str, epoch: i64, wal_no_ckpt: bool) -> Connection {
    let conn = Connection::open(path).unwrap();
    if wal_no_ckpt {
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .unwrap();
    }
    conn.execute_batch(
        "CREATE TABLE run (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            lifecycle TEXT NOT NULL,
            epoch INTEGER NOT NULL
        ) STRICT;
        CREATE TABLE work_items (
            id TEXT NOT NULL PRIMARY KEY,
            domain_key TEXT,
            status TEXT NOT NULL
        ) STRICT;
        CREATE TABLE visited (
            identity TEXT NOT NULL PRIMARY KEY,
            crawl_request TEXT NOT NULL,
            last_seen_at INTEGER
        ) STRICT, WITHOUT ROWID;",
    )
    .unwrap();
    for stmt in RUN_STATE_TABLES.statements {
        conn.execute_batch(stmt).unwrap();
    }
    conn.execute(
        "INSERT INTO run (id, lifecycle, epoch) VALUES (1, ?1, ?2)",
        (lifecycle, epoch),
    )
    .unwrap();
    conn
}

#[test]
fn reads_wal_without_shm_with_visited_handoff_visits_domain_state_and_epoch() {
    let (_dir, run_file) = temp_run_file("ended-wal-no-shm");
    {
        let conn = create_fixture_db(&run_file, "finished", 7, true);
        conn.execute(
            "INSERT INTO work_items (id, domain_key, status) VALUES
             ('w1', 'alpha.test', 'done'),
             ('w2', 'alpha.test', 'failed'),
             ('w3', 'beta.test', 'done')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO visited (identity, crawl_request) VALUES
             ('https://alpha.test/1', 'w1'),
             ('https://alpha.test/2', 'w2'),
             ('https://alpha.test/transferred', 'handoff'),
             ('https://beta.test/1', 'w3'),
             ('https://beta.test/transferred', 'handoff')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO partition_domain_state (domain_key, area, state_json) VALUES
             ('alpha.test', 'wall', '{\"stopped\":true}'),
             ('alpha.test', 'politeness', '{\"delay_ms\":250}'),
             ('beta.test', 'wall', '{\"stopped\":false}')",
            [],
        )
        .unwrap();
    }
    let wal_file = PathBuf::from(format!("{}-wal", run_file.display()));
    let shm_file = PathBuf::from(format!("{}-shm", run_file.display()));
    assert!(
        wal_file.metadata().unwrap().len() > 0,
        "fixture must keep non-empty uncheckpointed -wal"
    );
    if shm_file.exists() {
        std::fs::remove_file(&shm_file).unwrap();
    }
    assert!(
        !shm_file.exists(),
        "fixture must remove -shm to force WAL recovery"
    );

    let export = read_ended_domain_snapshots(
        &run_file,
        &["alpha.test".to_owned(), "empty.test".to_owned()],
    )
    .expect("must recover WAL without -shm and export snapshots");
    assert_eq!(export.run_epoch, 7);
    assert_eq!(export.snapshots.len(), 2);

    let alpha = &export.snapshots[0];
    assert_eq!(alpha.domain_key, "alpha.test");
    assert_eq!(alpha.pending, [] as [_; 0]);
    assert_eq!(
        alpha.seen_fingerprints,
        vec![
            "https://alpha.test/1".to_owned(),
            "https://alpha.test/2".to_owned(),
            "https://alpha.test/transferred".to_owned(),
        ]
    );
    assert_eq!(
        alpha.domain_state.get("wall"),
        Some(&json!({ "stopped": true }))
    );
    assert_eq!(
        alpha.domain_state.get("politeness"),
        Some(&json!({ "delay_ms": 250 }))
    );

    let empty = &export.snapshots[1];
    assert_eq!(empty.domain_key, "empty.test");
    assert_eq!(empty.pending, [] as [_; 0]);
    assert_eq!(empty.seen_fingerprints, [] as [String; 0]);
    assert!(empty.domain_state.is_empty());
}

#[test]
fn rejects_running_lifecycle() {
    let (_dir, run_file) = temp_run_file("ended-running");
    let _conn = create_fixture_db(&run_file, "running", 2, false);
    let err = read_ended_domain_snapshots(&run_file, &["alpha.test".to_owned()]).unwrap_err();
    assert!(
        matches!(
            err,
            EndedSourceError::NotEnded {
                lifecycle: Lifecycle::Running
            }
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn rejects_pending_and_leased_work_items() {
    for status in ["pending", "leased"] {
        let (_dir, run_file) = temp_run_file(&format!("ended-{status}"));
        let conn = create_fixture_db(&run_file, "stopped", 3, false);
        conn.execute(
            "INSERT INTO work_items (id, domain_key, status) VALUES ('w1', 'alpha.test', ?1)",
            [status],
        )
        .unwrap();
        drop(conn);
        let err = read_ended_domain_snapshots(&run_file, &["alpha.test".to_owned()]).unwrap_err();
        assert!(
            matches!(
                err,
                EndedSourceError::UnfinishedWorkItems { ref domain_key, count: 1 }
                if domain_key == "alpha.test"
            ),
            "status={status} gave unexpected error: {err:?}"
        );
    }
}

#[test]
fn rejects_missing_corrupt_missing_table_and_bad_state_json() {
    let (env, missing) = temp_run_file("ended-errors");
    let dir = missing.parent().unwrap();
    assert!(matches!(
        read_ended_domain_snapshots(&missing, &["alpha.test".to_owned()]),
        Err(EndedSourceError::Sqlite(_))
    ));

    let corrupt = dir.join("corrupt.sqlite");
    std::fs::write(&corrupt, b"not a sqlite database").unwrap();
    assert!(matches!(
        read_ended_domain_snapshots(&corrupt, &["alpha.test".to_owned()]),
        Err(EndedSourceError::Sqlite(_))
    ));

    let no_table = dir.join("no-table.sqlite");
    {
        let conn = create_fixture_db(&no_table, "finished", 1, false);
        conn.execute_batch("DROP TABLE partition_domain_state")
            .unwrap();
    }
    assert!(matches!(
        read_ended_domain_snapshots(&no_table, &["alpha.test".to_owned()]),
        Err(EndedSourceError::Sqlite(_))
    ));

    let bad_json = dir.join("bad-json.sqlite");
    {
        let conn = create_fixture_db(&bad_json, "finished", 1, false);
        conn.execute(
            "INSERT INTO partition_domain_state (domain_key, area, state_json)
             VALUES ('alpha.test', 'wall', '{not-json')",
            [],
        )
        .unwrap();
    }
    let err = read_ended_domain_snapshots(&bad_json, &["alpha.test".to_owned()]).unwrap_err();
    assert!(
        matches!(
            err,
            EndedSourceError::InvalidDomainStateJson { ref domain_key, ref area, .. }
            if domain_key == "alpha.test" && area == "wall"
        ),
        "unexpected error: {err:?}"
    );
    drop(env);
}

#[test]
fn remove_ended_domain_state_deletes_only_transferred_areas_and_keeps_visited() {
    let (_dir, run_file) = temp_run_file("ended-cleanup");
    {
        let conn = create_fixture_db(&run_file, "finished", 4, true);
        conn.execute(
            "INSERT INTO work_items (id, domain_key, status) VALUES ('w1', 'alpha.test', 'done')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO visited (identity, crawl_request) VALUES ('https://alpha.test/1', 'w1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO partition_domain_state (domain_key, area, state_json) VALUES
             ('alpha.test', 'wall', '{\"a\":1}'),
             ('alpha.test', 'keep_me', '{\"b\":2}'),
             ('beta.test', 'wall', '{\"c\":3}')",
            [],
        )
        .unwrap();
    }

    assert_eq!(
        remove_ended_domain_state(&run_file, "alpha.test", &[]).unwrap(),
        0
    );
    let removed = remove_ended_domain_state(&run_file, "alpha.test", &["wall".to_owned()]).unwrap();
    assert_eq!(removed, 1);

    let conn = Connection::open_with_flags(
        &run_file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    let visited_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM visited", [], |r| r.get(0))
        .unwrap();
    assert_eq!(visited_count, 1, "visited rows must remain intact");
    let remaining: Vec<(String, String)> = conn
        .prepare("SELECT domain_key, area FROM partition_domain_state ORDER BY domain_key, area")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        remaining,
        vec![
            ("alpha.test".to_owned(), "keep_me".to_owned()),
            ("beta.test".to_owned(), "wall".to_owned()),
        ]
    );

    let absent = run_file.with_file_name("missing.sqlite");
    assert!(matches!(
        remove_ended_domain_state(&absent, "alpha.test", &["wall".to_owned()]),
        Err(EndedSourceError::Sqlite(_))
    ));
    assert!(
        !absent.exists(),
        "cleanup must not create a missing run file"
    );
}

#[test]
fn mark_kept_partition_adopted_preserves_unacked_domains() {
    let env = goodfetch_test_support::TestEnv::new();
    let folder = env.home().join("kept-part");
    std::fs::create_dir_all(&folder).unwrap();
    let conn = Connection::open(folder.join(RUN_FILE)).unwrap();
    conn.execute_batch(
        "CREATE TABLE work_items (
            id TEXT NOT NULL PRIMARY KEY,
            domain_key TEXT,
            status TEXT NOT NULL
        ) STRICT;",
    )
    .unwrap();
    for stmt in RUN_STATE_TABLES.statements {
        conn.execute_batch(stmt).unwrap();
    }
    conn.execute(
        "INSERT INTO work_items (id, domain_key, status) VALUES
         ('w1', 'acked.test', 'pending'),
         ('w2', 'acked.test', 'leased'),
         ('w3', 'acked.test', 'done'),
         ('w4', 'unacked.test', 'pending')",
        [],
    )
    .unwrap();
    attach_domain_state(&conn, "acked.test", "wall", &json!({ "ok": true })).unwrap();
    attach_domain_state(&conn, "unacked.test", "wall", &json!({ "ok": true })).unwrap();
    drop(conn);

    mark_kept_partition_adopted(&folder, &[]);
    mark_kept_partition_adopted(&folder, &["acked.test".to_owned()]);

    let conn = Connection::open(folder.join(RUN_FILE)).unwrap();
    let remaining_items: Vec<String> = conn
        .prepare("SELECT id FROM work_items ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(remaining_items, vec!["w3".to_owned(), "w4".to_owned()]);
    assert_eq!(
        read_domain_state(&conn, "acked.test", "wall").unwrap(),
        None
    );
    assert_eq!(
        read_domain_state(&conn, "unacked.test", "wall").unwrap(),
        Some(json!({ "ok": true }))
    );
}
