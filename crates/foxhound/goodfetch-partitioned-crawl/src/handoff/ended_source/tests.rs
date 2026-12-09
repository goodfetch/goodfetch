#![expect(
    clippy::disallowed_methods,
    reason = "unit tests construct fixture SQLite files directly"
)]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_engine::{AdoptHookOutcome, AdoptPeerClient, CallError, RunAdoptHook};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{Lifecycle, RunId};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use super::{EndedSourceError, read_ended_domain_snapshots, remove_ended_domain_state};
use crate::handoff::{
    HandoffDomainRequest, HandoffDomainResponse, PEER_ACTIVATE_DOMAIN, PEER_HANDOFF_DOMAIN,
    PEER_REMOVE_MEMBER_MAP, PartitionAdoptHook, RUN_FILE, RemoveMemberMapResponse,
    attach_domain_state, read_domain_state,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{RUN_STATE_TABLES, write_partition_membership};

fn temp_run_file(label: &str) -> (goodfetch_test_support::TestEnv, PathBuf) {
    let env = goodfetch_test_support::TestEnv::new();
    let dir = env.home().join(label);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(RUN_FILE);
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
            run_id TEXT NOT NULL PRIMARY KEY,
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
        "INSERT INTO run (run_id, lifecycle, epoch) VALUES ('crawl-p1', ?1, ?2)",
        (lifecycle, epoch),
    )
    .unwrap();
    conn
}

fn assert_rejects_unfinished_work_item(status: &str) {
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

#[test]
fn reads_wal_without_shm_with_visited_handoff_visits_domain_state_and_epoch() {
    let (_dir, run_file) = temp_run_file("ended-wal-no-shm");
    {
        let conn = create_fixture_db(&run_file, "finished", 7, true);
        conn.execute(
            "INSERT INTO work_items (id, domain_key, status) VALUES
             ('w1', 'alpha.test', 'succeeded'),
             ('w2', 'alpha.test', 'failed'),
             ('w3', 'beta.test', 'succeeded')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO visited (identity, crawl_request) VALUES
             ('https://alpha.test/1', 'w1'),
             ('https://alpha.test/2', 'w2'),
             ('https://alpha.test/transferred', 'handoff:alpha.test'),
             ('key:opaque-alpha', 'handoff:alpha.test'),
             ('https://beta.test/1', 'w3'),
             ('https://beta.test/transferred', 'handoff:beta.test')",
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
            "key:opaque-alpha".to_owned(),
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
fn rejects_pending_work_items() {
    assert_rejects_unfinished_work_item("pending");
}

#[test]
fn rejects_leased_work_items() {
    assert_rejects_unfinished_work_item("leased");
}

#[test]
fn rejects_missing_run_file() {
    let (_env, missing) = temp_run_file("ended-missing");
    assert!(matches!(
        read_ended_domain_snapshots(&missing, &["alpha.test".to_owned()]),
        Err(EndedSourceError::Sqlite(_))
    ));
}

#[test]
fn rejects_corrupt_run_file() {
    let (_env, corrupt) = temp_run_file("ended-corrupt");
    std::fs::write(&corrupt, b"not a sqlite database").unwrap();
    assert!(matches!(
        read_ended_domain_snapshots(&corrupt, &["alpha.test".to_owned()]),
        Err(EndedSourceError::Sqlite(_))
    ));
}

#[test]
fn rejects_missing_domain_state_table() {
    let (_env, no_table) = temp_run_file("ended-no-table");
    {
        let conn = create_fixture_db(&no_table, "finished", 1, false);
        conn.execute_batch("DROP TABLE partition_domain_state")
            .unwrap();
    }
    assert!(matches!(
        read_ended_domain_snapshots(&no_table, &["alpha.test".to_owned()]),
        Err(EndedSourceError::Sqlite(_))
    ));
}

#[test]
fn rejects_malformed_domain_state_json() {
    let (_env, bad_json) = temp_run_file("ended-bad-json");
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
}

#[test]
fn remove_ended_domain_state_deletes_only_transferred_areas_and_keeps_visited() {
    let (_dir, run_file) = temp_run_file("ended-cleanup");
    {
        let conn = create_fixture_db(&run_file, "finished", 4, true);
        conn.execute(
            "INSERT INTO work_items (id, domain_key, status) VALUES ('w1', 'alpha.test', 'succeeded')",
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
        remove_ended_domain_state(&run_file, 4, "alpha.test", &[]).unwrap(),
        0
    );
    let removed =
        remove_ended_domain_state(&run_file, 4, "alpha.test", &["wall".to_owned()]).unwrap();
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
        remove_ended_domain_state(&absent, 4, "alpha.test", &["wall".to_owned()]),
        Err(EndedSourceError::Sqlite(_))
    ));
    assert!(
        !absent.exists(),
        "cleanup must not create a missing run file"
    );
}

#[test]
fn remove_ended_domain_state_rejects_running_lifecycle() {
    let (_dir, run_file) = temp_run_file("ended-cleanup-running");
    {
        let conn = create_fixture_db(&run_file, "running", 4, false);
        attach_domain_state(&conn, "alpha.test", "wall", &json!({ "ok": true })).unwrap();
    }
    let err =
        remove_ended_domain_state(&run_file, 4, "alpha.test", &["wall".to_owned()]).unwrap_err();
    assert!(
        matches!(
            err,
            EndedSourceError::NotEnded {
                lifecycle: Lifecycle::Running
            }
        ),
        "unexpected error: {err:?}"
    );
    let conn = Connection::open_with_flags(
        &run_file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    assert_eq!(
        read_domain_state(&conn, "alpha.test", "wall").unwrap(),
        Some(json!({ "ok": true })),
        "state must remain intact when Partition is running"
    );
}

#[test]
fn remove_ended_domain_state_rejects_epoch_mismatch() {
    let (_dir, run_file) = temp_run_file("ended-cleanup-epoch");
    {
        let conn = create_fixture_db(&run_file, "finished", 5, false);
        attach_domain_state(&conn, "alpha.test", "wall", &json!({ "ok": true })).unwrap();
    }
    let err =
        remove_ended_domain_state(&run_file, 4, "alpha.test", &["wall".to_owned()]).unwrap_err();
    assert!(
        matches!(
            err,
            EndedSourceError::EpochMismatch {
                expected: 4,
                found: 5
            }
        ),
        "unexpected error: {err:?}"
    );
    let conn = Connection::open_with_flags(
        &run_file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    assert_eq!(
        read_domain_state(&conn, "alpha.test", "wall").unwrap(),
        Some(json!({ "ok": true })),
        "state must remain intact when run epoch changed"
    );
}

enum FakeHandoffOutcome {
    Acked,
    Unacked,
    Error(&'static str),
}

struct FakeAdoptPeer {
    new_map: PartitionMap,
    outcomes: BTreeMap<String, FakeHandoffOutcome>,
}

impl AdoptPeerClient for FakeAdoptPeer {
    fn member_name(&self) -> &'static str {
        "lead"
    }

    fn call_lead_extension(
        &self,
        extension_method: String,
        _payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        let map = self.new_map.clone();
        Box::pin(async move {
            assert_eq!(extension_method, PEER_REMOVE_MEMBER_MAP);
            Ok(serde_json::to_value(RemoveMemberMapResponse { map }).unwrap())
        })
    }

    fn call_member_extension(
        &self,
        _member: String,
        _peer_address: String,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        if extension_method == PEER_ACTIVATE_DOMAIN {
            return Box::pin(async { Ok(json!({ "ok": true })) });
        }
        assert_eq!(extension_method, PEER_HANDOFF_DOMAIN);
        let req: HandoffDomainRequest = serde_json::from_value(payload).unwrap();
        let outcome = self.outcomes.get(&req.snapshot.domain_key);
        let response = match outcome {
            Some(FakeHandoffOutcome::Acked) => Ok(serde_json::to_value(HandoffDomainResponse {
                acked: true,
                map_epoch: req.map_epoch,
                installed: req.snapshot.pending.len(),
            })
            .unwrap()),
            Some(FakeHandoffOutcome::Unacked) => Ok(serde_json::to_value(HandoffDomainResponse {
                acked: false,
                map_epoch: req.map_epoch,
                installed: 0,
            })
            .unwrap()),
            Some(FakeHandoffOutcome::Error(message)) => Err(CallError::protocol(
                ProtocolFailure::InternalError,
                (*message).to_owned(),
            )),
            None => panic!("unexpected domain key `{}`", req.snapshot.domain_key),
        };
        Box::pin(async move { response })
    }
}

fn create_kept_partition_folder(
    label: &str,
    first_domain: &str,
    second_domain: &str,
) -> (goodfetch_test_support::TestEnv, PathBuf, PartitionMap) {
    let env = goodfetch_test_support::TestEnv::new();
    let folder = env.home().join(label);
    std::fs::create_dir_all(&folder).unwrap();
    let crawl_id = RunId::parse("adopt-crawl").unwrap();
    let lead_slot = PartitionSlot {
        partition: 0,
        member: "lead".to_owned(),
        run_id: RunId::parse("adopt-crawl-p0").unwrap(),
        peer_address: "lead:9671".to_owned(),
    };
    let departing_slot = PartitionSlot {
        partition: 1,
        member: "member-a".to_owned(),
        run_id: RunId::parse("adopt-crawl-p1").unwrap(),
        peer_address: "member-a:9671".to_owned(),
    };
    let saved_map = PartitionMap::new(1, vec![lead_slot.clone(), departing_slot]);
    let new_map = PartitionMap::new(2, vec![lead_slot]);

    let conn = Connection::open(folder.join(RUN_FILE)).unwrap();
    conn.execute_batch(
        "CREATE TABLE work_items (
            id TEXT NOT NULL PRIMARY KEY,
            url TEXT NOT NULL,
            method TEXT NOT NULL,
            body BLOB,
            label TEXT NOT NULL,
            depth INTEGER NOT NULL,
            priority INTEGER NOT NULL,
            forefront INTEGER,
            position INTEGER NOT NULL,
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
    write_partition_membership(&conn, &crawl_id, 1, &saved_map).unwrap();
    conn.execute(
        "INSERT INTO work_items
         (id, url, method, body, label, depth, priority, forefront, position, domain_key, status)
         VALUES
         ('w1', ?1, 'GET', NULL, 'page', 0, 0, NULL, 1, ?2, 'pending'),
         ('w2', ?3, 'GET', NULL, 'page', 0, 0, NULL, 2, ?2, 'leased'),
         ('w3', ?4, 'GET', NULL, 'page', 0, 0, NULL, 3, ?2, 'succeeded'),
         ('w4', ?5, 'GET', NULL, 'page', 0, 0, NULL, 4, ?6, 'pending')",
        (
            format!("https://{first_domain}/1"),
            first_domain,
            format!("https://{first_domain}/2"),
            format!("https://{first_domain}/3"),
            format!("https://{second_domain}/1"),
            second_domain,
        ),
    )
    .unwrap();
    attach_domain_state(&conn, first_domain, "wall", &json!({ "ok": true })).unwrap();
    attach_domain_state(&conn, second_domain, "wall", &json!({ "ok": true })).unwrap();
    drop(conn);
    (env, folder, new_map)
}

#[tokio::test]
async fn partition_adopt_hook_partial_unacked_preserves_unacked_domain_and_populates_skipped() {
    let (_env, folder, new_map) =
        create_kept_partition_folder("kept-partial", "acked.test", "unacked.test");
    let peer: Arc<dyn AdoptPeerClient> = Arc::new(FakeAdoptPeer {
        new_map,
        outcomes: BTreeMap::from([
            ("acked.test".to_owned(), FakeHandoffOutcome::Acked),
            ("unacked.test".to_owned(), FakeHandoffOutcome::Unacked),
        ]),
    });

    let outcome = PartitionAdoptHook
        .try_adopt_folder(folder.clone(), Some("member-a".to_owned()), peer)
        .await
        .expect("partial un-acked adoption returns Handled");
    let AdoptHookOutcome::Handled { adopted, skipped } = outcome else {
        panic!("expected Handled outcome, got {outcome:?}");
    };
    assert_eq!(adopted.len(), 1);
    assert_eq!(skipped, vec!["adopt-crawl-p1".to_owned()]);

    let conn = Connection::open_with_flags(
        folder.join(RUN_FILE),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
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

#[tokio::test]
async fn partition_adopt_hook_flushes_acked_domains_before_returning_mid_loop_error() {
    let (_env, folder, new_map) =
        create_kept_partition_folder("kept-mid-err", "alpha.test", "beta.test");
    let peer: Arc<dyn AdoptPeerClient> = Arc::new(FakeAdoptPeer {
        new_map,
        outcomes: BTreeMap::from([
            ("alpha.test".to_owned(), FakeHandoffOutcome::Acked),
            (
                "beta.test".to_owned(),
                FakeHandoffOutcome::Error("injected peer failure"),
            ),
        ]),
    });

    let err = PartitionAdoptHook
        .try_adopt_folder(folder.clone(), Some("member-a".to_owned()), peer)
        .await
        .unwrap_err();
    assert_eq!(err.code(), ProtocolFailure::InternalError.name());

    let conn = Connection::open_with_flags(
        folder.join(RUN_FILE),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    let remaining_items: Vec<String> = conn
        .prepare("SELECT id FROM work_items ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        remaining_items,
        vec!["w3".to_owned(), "w4".to_owned()],
        "already-acked alpha.test must be flushed before returning beta.test's error"
    );
    assert_eq!(
        read_domain_state(&conn, "alpha.test", "wall").unwrap(),
        None
    );
    assert_eq!(
        read_domain_state(&conn, "beta.test", "wall").unwrap(),
        Some(json!({ "ok": true }))
    );
}

fn create_wal_visited_only_kept_partition(
    label: &str,
) -> (goodfetch_test_support::TestEnv, PathBuf, PartitionMap) {
    let env = goodfetch_test_support::TestEnv::new();
    let folder = env.home().join(label);
    std::fs::create_dir_all(&folder).unwrap();
    let run_file = folder.join(RUN_FILE);
    let crawl_id = RunId::parse("adopt-visited-crawl").unwrap();
    let lead_slot = PartitionSlot {
        partition: 0,
        member: "lead".to_owned(),
        run_id: RunId::parse("adopt-visited-crawl-p0").unwrap(),
        peer_address: "lead:9671".to_owned(),
    };
    let departing_slot = PartitionSlot {
        partition: 1,
        member: "member-a".to_owned(),
        run_id: RunId::parse("adopt-visited-crawl-p1").unwrap(),
        peer_address: "member-a:9671".to_owned(),
    };
    let saved_map = PartitionMap::new(1, vec![lead_slot.clone(), departing_slot]);
    let new_map = PartitionMap::new(2, vec![lead_slot]);
    {
        let conn = Connection::open(&run_file).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .unwrap();
        conn.execute_batch(
            "CREATE TABLE work_items (
                id TEXT NOT NULL PRIMARY KEY,
                url TEXT NOT NULL,
                method TEXT NOT NULL,
                body BLOB,
                label TEXT NOT NULL,
                depth INTEGER NOT NULL,
                priority INTEGER NOT NULL,
                forefront INTEGER,
                position INTEGER NOT NULL,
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
        write_partition_membership(&conn, &crawl_id, 1, &saved_map).unwrap();
        conn.execute(
            "INSERT INTO work_items
             (id, url, method, body, label, depth, priority, forefront, position, domain_key, status)
             VALUES ('w1', 'https://visited-only.test/done', 'GET', NULL, 'page', 0, 0, NULL, 1, 'visited-only.test', 'succeeded')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO visited (identity, crawl_request) VALUES
             ('https://visited-only.test/done', 'w1'),
             ('key:opaque-hop-1', 'handoff:custom-group')",
            [],
        )
        .unwrap();
    }
    let shm_file = PathBuf::from(format!("{}-shm", run_file.display()));
    if shm_file.exists() {
        std::fs::remove_file(&shm_file).unwrap();
    }
    (env, folder, new_map)
}

/// Regression for #4500: `read_kept_partition_for_adopt` and
/// `try_distinct_domains_in_run_file` recover WAL without `-shm`, include
/// visited-only completed and `handoff:<domain_key>` domains, preserve opaque
/// `key:` fingerprints, propagate SQLite/JSON errors, and stay idempotent on
/// repeated `runs adopt` via the `__goodfetch_adopted` sentinel area.
#[tokio::test]
async fn adopt_recovers_wal_includes_visited_only_and_is_idempotent() {
    let (_env, folder, new_map) = create_wal_visited_only_kept_partition("kept-visited-only-wal");
    let run_file = folder.join(RUN_FILE);

    let listed = crate::handoff::try_distinct_domains_in_run_file(&run_file)
        .expect("try_distinct_domains_in_run_file must recover WAL without -shm");
    assert_eq!(
        listed,
        vec!["custom-group".to_owned(), "visited-only.test".to_owned()]
    );

    let export = crate::handoff::read_kept_partition_for_adopt(&folder)
        .expect("read_kept_partition_for_adopt must recover WAL without -shm")
        .expect("kept Partition export present");
    let by_domain: BTreeMap<String, Vec<String>> = export
        .snapshots
        .iter()
        .map(|s| (s.domain_key.clone(), s.seen_fingerprints.clone()))
        .collect();
    assert_eq!(
        by_domain.get("visited-only.test"),
        Some(&vec!["https://visited-only.test/done".to_owned()])
    );
    assert_eq!(
        by_domain.get("custom-group"),
        Some(&vec!["key:opaque-hop-1".to_owned()])
    );

    let peer: Arc<dyn AdoptPeerClient> = Arc::new(FakeAdoptPeer {
        new_map,
        outcomes: BTreeMap::from([
            ("visited-only.test".to_owned(), FakeHandoffOutcome::Acked),
            ("custom-group".to_owned(), FakeHandoffOutcome::Acked),
        ]),
    });
    let first = PartitionAdoptHook
        .try_adopt_folder(
            folder.clone(),
            Some("member-a".to_owned()),
            Arc::clone(&peer),
        )
        .await
        .expect("first adopt succeeds");
    assert!(
        matches!(first, AdoptHookOutcome::Handled { ref adopted, ref skipped } if adopted.len() == 1 && skipped.is_empty()),
        "unexpected first adopt outcome: {first:?}"
    );
    let second = PartitionAdoptHook
        .try_adopt_folder(folder, Some("member-a".to_owned()), peer)
        .await
        .expect("repeat adopt succeeds idempotently");
    assert!(
        matches!(second, AdoptHookOutcome::Handled { ref adopted, ref skipped } if adopted.is_empty() && skipped == &vec!["adopt-visited-crawl-p1".to_owned()]),
        "repeat adopt must be idempotent for visited-only domains: {second:?}"
    );
}

#[test]
fn read_kept_partition_for_adopt_propagates_sqlite_and_json_errors() {
    let (_env, folder, _new_map) =
        create_kept_partition_folder("kept-bad-json", "alpha.test", "beta.test");
    {
        let conn = Connection::open(folder.join(RUN_FILE)).unwrap();
        conn.execute(
            "UPDATE partition_domain_state SET state_json = '{not-json' WHERE domain_key = 'alpha.test'",
            [],
        )
        .unwrap();
    }
    let err = crate::handoff::read_kept_partition_for_adopt(&folder)
        .err()
        .expect("malformed partition_domain_state JSON must propagate an error");
    assert_eq!(err.code(), ProtocolFailure::InternalError.name());

    let (_env2, folder2, _new_map2) =
        create_kept_partition_folder("kept-missing-table", "alpha.test", "beta.test");
    {
        let conn = Connection::open(folder2.join(RUN_FILE)).unwrap();
        conn.execute_batch("DROP TABLE work_items").unwrap();
    }
    let err2 = crate::handoff::read_kept_partition_for_adopt(&folder2)
        .err()
        .expect("missing work_items table must propagate an error");
    assert_eq!(err2.code(), ProtocolFailure::InternalError.name());
}
