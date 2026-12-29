#![expect(
    clippy::disallowed_methods,
    reason = "unit tests construct fixture SQLite files directly"
)]
#![expect(
    clippy::disallowed_types,
    reason = "unit test fake peer records archived partitions and reroute map without holding locks across await"
)]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::run_state::install::{INSTALL_FILE, InstallDatabase};
use goodfetch_engine::{AdoptHookOutcome, AdoptPeerClient, CallError, RunAdoptHook};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{Lifecycle, RunId};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use super::{
    EndedSourceError, install_ended_domain_snapshot, lookup_run_folder_in_index,
    read_ended_domain_snapshots, read_partition_dataset_records_page_offline,
    read_partition_records_offline, remove_ended_domain_state,
};
use crate::handoff::{
    ArchivePartitionRequest, HandoffDomainRequest, HandoffDomainResponse, PEER_ACTIVATE_DOMAIN,
    PEER_ARCHIVE_PARTITION, PEER_HANDOFF_DOMAIN, PEER_REMOVE_MEMBER_MAP,
    PEER_REROUTE_ADOPTED_DOMAIN, PartitionAdoptHook, RUN_FILE, RemoveMemberMapResponse,
    RerouteAdoptedDomainRequest, RerouteAdoptedDomainResponse, attach_domain_state,
    read_domain_state,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{ArchivedPartition, write_partition_membership};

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
    crate::handoff::tests::create_handoff_tables(&conn);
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

    let err = read_ended_domain_snapshots(&run_file, None, &["alpha.test".to_owned()]).unwrap_err();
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
        None,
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
    let err = read_ended_domain_snapshots(&run_file, None, &["alpha.test".to_owned()]).unwrap_err();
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
        read_ended_domain_snapshots(&missing, None, &["alpha.test".to_owned()]),
        Err(EndedSourceError::Sqlite(_))
    ));
}

#[test]
fn rejects_corrupt_run_file() {
    let (_env, corrupt) = temp_run_file("ended-corrupt");
    std::fs::write(&corrupt, b"not a sqlite database").unwrap();
    assert!(matches!(
        read_ended_domain_snapshots(&corrupt, None, &["alpha.test".to_owned()]),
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
        read_ended_domain_snapshots(&no_table, None, &["alpha.test".to_owned()]),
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
    let err = read_ended_domain_snapshots(&bad_json, None, &["alpha.test".to_owned()]).unwrap_err();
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
        remove_ended_domain_state(&run_file, None, 4, "alpha.test", &[]).unwrap(),
        0
    );
    let removed =
        remove_ended_domain_state(&run_file, None, 4, "alpha.test", &["wall".to_owned()]).unwrap();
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
        remove_ended_domain_state(&absent, None, 4, "alpha.test", &["wall".to_owned()]),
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
    let err = remove_ended_domain_state(&run_file, None, 4, "alpha.test", &["wall".to_owned()])
        .unwrap_err();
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
    let err = remove_ended_domain_state(&run_file, None, 4, "alpha.test", &["wall".to_owned()])
        .unwrap_err();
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
    ActivationRefused,
    Unacked,
    Error(&'static str),
}

struct FakeAdoptPeer {
    new_map: PartitionMap,
    outcomes: BTreeMap<String, FakeHandoffOutcome>,
    /// Optional per-member outcomes (`(member, domain) -> outcome`) for reroute tests.
    member_outcomes: BTreeMap<(String, String), FakeHandoffOutcome>,
    /// Members currently live for `PEER_REROUTE_ADOPTED_DOMAIN` simulation.
    live_members: Vec<String>,
    archived: Mutex<Vec<ArchivedPartition>>,
    current_map: Mutex<PartitionMap>,
    reroutes: Mutex<Vec<Value>>,
}

impl FakeAdoptPeer {
    fn new(new_map: PartitionMap, outcomes: BTreeMap<String, FakeHandoffOutcome>) -> Self {
        Self {
            current_map: Mutex::new(new_map.clone()),
            reroutes: Mutex::new(Vec::new()),
            new_map,
            outcomes,
            member_outcomes: BTreeMap::new(),
            live_members: Vec::new(),
            archived: Mutex::new(Vec::new()),
        }
    }

    fn with_reroute(
        new_map: PartitionMap,
        member_outcomes: BTreeMap<(String, String), FakeHandoffOutcome>,
        live_members: Vec<String>,
    ) -> Self {
        Self {
            current_map: Mutex::new(new_map.clone()),
            reroutes: Mutex::new(Vec::new()),
            new_map,
            outcomes: BTreeMap::new(),
            member_outcomes,
            live_members,
            archived: Mutex::new(Vec::new()),
        }
    }

    fn archived_partitions(&self) -> Vec<ArchivedPartition> {
        self.archived.lock().unwrap().clone()
    }
}

impl AdoptPeerClient for FakeAdoptPeer {
    fn member_name(&self) -> &'static str {
        "lead"
    }

    fn call_lead_extension(
        &self,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        if extension_method == PEER_ARCHIVE_PARTITION {
            let req: ArchivePartitionRequest = serde_json::from_value(payload).unwrap();
            self.archived.lock().unwrap().push(req.archived);
            return Box::pin(async { Ok(json!({ "ok": true })) });
        }
        if extension_method == PEER_REROUTE_ADOPTED_DOMAIN {
            self.reroutes.lock().unwrap().push(payload.clone());
            let req: RerouteAdoptedDomainRequest = serde_json::from_value(payload).unwrap();
            let mut guard = self.current_map.lock().unwrap();
            let chosen = guard
                .ranked_owners_of(&req.domain_key)
                .into_iter()
                .find(|slot| {
                    !req.excluded_partitions.contains(&slot.partition)
                        && self.live_members.contains(&slot.member)
                })
                .cloned();
            let resp = if let Some(target) = chosen {
                let next = guard
                    .with_domain_override(req.domain_key, target.partition)
                    .unwrap();
                *guard = next.clone();
                RerouteAdoptedDomainResponse {
                    map: Some(next),
                    target: Some(target),
                }
            } else {
                RerouteAdoptedDomainResponse {
                    map: None,
                    target: None,
                }
            };
            return Box::pin(async move { Ok(serde_json::to_value(resp).unwrap()) });
        }
        let map = self.new_map.clone();
        Box::pin(async move {
            assert_eq!(extension_method, PEER_REMOVE_MEMBER_MAP);
            Ok(serde_json::to_value(RemoveMemberMapResponse {
                map,
                already_fenced_domains: Vec::new(),
            })
            .unwrap())
        })
    }

    fn call_member_extension(
        &self,
        member: String,
        _peer_address: String,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        if extension_method == PEER_ACTIVATE_DOMAIN {
            let domain = payload["domain_key"].as_str().unwrap();
            let activated = !matches!(
                self.outcomes.get(domain),
                Some(FakeHandoffOutcome::ActivationRefused)
            );
            return Box::pin(async move { Ok(json!({ "ok": true, "activated": activated })) });
        }
        assert_eq!(extension_method, PEER_HANDOFF_DOMAIN);
        let req: HandoffDomainRequest = serde_json::from_value(payload).unwrap();
        let outcome = self
            .member_outcomes
            .get(&(member, req.snapshot.domain_key.clone()))
            .or_else(|| self.outcomes.get(&req.snapshot.domain_key));
        let response = match outcome {
            Some(FakeHandoffOutcome::Acked | FakeHandoffOutcome::ActivationRefused) => {
                Ok(serde_json::to_value(HandoffDomainResponse {
                    acked: true,
                    map_epoch: req.map_epoch,
                    installed: req.snapshot.pending.len(),
                    already_activated: false,
                    already_acked: false,
                })
                .unwrap())
            }
            Some(FakeHandoffOutcome::Unacked) => Ok(serde_json::to_value(HandoffDomainResponse {
                acked: false,
                map_epoch: req.map_epoch,
                installed: 0,
                already_activated: false,
                already_acked: false,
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
            headers TEXT,
            secret_headers TEXT,
            body BLOB,
            label TEXT NOT NULL,
            depth INTEGER NOT NULL,
            priority INTEGER NOT NULL,
            forefront INTEGER,
            attempts INTEGER NOT NULL DEFAULT 0,
            retried_from INTEGER NOT NULL DEFAULT 0,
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
    crate::handoff::tests::create_handoff_tables(&conn);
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
    let peer = Arc::new(FakeAdoptPeer::new(
        new_map,
        BTreeMap::from([
            ("acked.test".to_owned(), FakeHandoffOutcome::Acked),
            ("unacked.test".to_owned(), FakeHandoffOutcome::Unacked),
        ]),
    ));
    let peer_client: Arc<dyn AdoptPeerClient> = Arc::clone(&peer) as Arc<dyn AdoptPeerClient>;

    let outcome = PartitionAdoptHook
        .try_adopt_folder(folder.clone(), Some("member-a".to_owned()), peer_client)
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

#[rstest::rstest]
#[case::rpc_failure(FakeHandoffOutcome::Error("injected peer failure"))]
#[case::activation_refused(FakeHandoffOutcome::ActivationRefused)]
#[tokio::test]
async fn partition_adopt_hook_flushes_acked_domains_before_returning_mid_loop_error(
    #[case] failure: FakeHandoffOutcome,
) {
    let (_env, folder, new_map) =
        create_kept_partition_folder("kept-mid-err", "alpha.test", "beta.test");
    let peer = Arc::new(FakeAdoptPeer::new(
        new_map,
        BTreeMap::from([
            ("alpha.test".to_owned(), FakeHandoffOutcome::Acked),
            ("beta.test".to_owned(), failure),
        ]),
    ));

    let err = PartitionAdoptHook
        .try_adopt_folder(
            folder.clone(),
            Some("member-a".to_owned()),
            Arc::clone(&peer) as Arc<dyn AdoptPeerClient>,
        )
        .await
        .unwrap_err();
    assert!(peer.reroutes.lock().unwrap().is_empty());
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
                headers TEXT,
                secret_headers TEXT,
                body BLOB,
                label TEXT NOT NULL,
                depth INTEGER NOT NULL,
                priority INTEGER NOT NULL,
                forefront INTEGER,
                attempts INTEGER NOT NULL DEFAULT 0,
                retried_from INTEGER NOT NULL DEFAULT 0,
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
        crate::handoff::tests::create_handoff_tables(&conn);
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

    let listed = crate::handoff::try_distinct_domains_in_run_file(&run_file, None)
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

    let peer: Arc<dyn AdoptPeerClient> = Arc::new(FakeAdoptPeer::new(
        new_map,
        BTreeMap::from([
            ("visited-only.test".to_owned(), FakeHandoffOutcome::Acked),
            ("custom-group".to_owned(), FakeHandoffOutcome::Acked),
        ]),
    ));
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
fn adoption_preserves_declared_keys_for_redirected_pending_and_leased_requests() {
    let (_env, folder, _) =
        create_kept_partition_folder("kept-redirects", "alpha.test", "beta.test");
    Connection::open(folder.join(RUN_FILE))
        .unwrap()
        .execute_batch(
            "INSERT INTO visited (identity, crawl_request) VALUES
             ('key:first', 'w1'), ('GET https://alpha.test/a', 'w1'),
             ('GET https://alpha.test/b', 'w2'), ('key:second', 'w2'),
             ('GET https://beta.test/c', 'w4');",
        )
        .unwrap();

    let export = crate::handoff::read_kept_partition_for_adopt(&folder)
        .unwrap()
        .unwrap();

    let keys: BTreeMap<_, _> = export
        .snapshots
        .iter()
        .flat_map(|snapshot| &snapshot.pending)
        .map(|item| (item.url.as_str(), item.key.as_deref()))
        .collect();
    assert_eq!(
        keys,
        BTreeMap::from([
            ("https://alpha.test/1", Some("first")),
            ("https://alpha.test/2", Some("second")),
            ("https://beta.test/1", None),
        ])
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

fn read_index_refetch_stops(index_path: &Path) -> Vec<(String, String)> {
    let idx = Connection::open_with_flags(index_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    idx.prepare("SELECT domain, run_id FROM refetch_stops ORDER BY domain, run_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn populate_archive_run_db(folder: &Path, crawl_id: &RunId, saved_map: &PartitionMap) {
    let conn = Connection::open(folder.join(RUN_FILE)).unwrap();
    conn.execute_batch(
        "CREATE TABLE run (
            run_id TEXT NOT NULL PRIMARY KEY,
            lifecycle TEXT NOT NULL,
            epoch INTEGER NOT NULL,
            ended_at TEXT,
            uncapped INTEGER NOT NULL DEFAULT 0,
            report TEXT
        ) STRICT;
        CREATE TABLE usage_totals (
            usage_kind TEXT NOT NULL,
            currency TEXT NOT NULL,
            amount INTEGER NOT NULL,
            PRIMARY KEY (usage_kind, currency)
        ) STRICT;
        CREATE TABLE usage_parts (
            usage_kind TEXT NOT NULL,
            part TEXT NOT NULL,
            amount INTEGER NOT NULL,
            PRIMARY KEY (usage_kind, part)
        ) STRICT;
        CREATE TABLE work_items (
            id TEXT NOT NULL PRIMARY KEY,
            url TEXT NOT NULL,
            method TEXT NOT NULL,
            headers TEXT,
            secret_headers TEXT,
            body BLOB,
            label TEXT NOT NULL,
            depth INTEGER NOT NULL,
            priority INTEGER NOT NULL,
            forefront INTEGER,
            attempts INTEGER NOT NULL DEFAULT 0,
            retried_from INTEGER NOT NULL DEFAULT 0,
            position INTEGER NOT NULL,
            domain_key TEXT,
            status TEXT NOT NULL
        ) STRICT;
        CREATE TABLE visited (
            identity TEXT NOT NULL PRIMARY KEY,
            crawl_request TEXT NOT NULL,
            last_seen_at INTEGER
        ) STRICT, WITHOUT ROWID;
        CREATE TABLE request_counts (
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (kind, name)
        ) STRICT;
        CREATE TABLE record_counts (
            dataset TEXT NOT NULL PRIMARY KEY,
            committed INTEGER NOT NULL,
            dropped INTEGER NOT NULL,
            rejected INTEGER NOT NULL
        ) STRICT;
        CREATE TABLE record_drop_counts (
            dataset TEXT NOT NULL,
            reason TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (dataset, reason)
        ) STRICT;",
    )
    .unwrap();
    for stmt in goodfetch_dataset::TABLES.statements {
        conn.execute_batch(stmt).unwrap();
    }
    crate::handoff::tests::create_handoff_tables(&conn);
    write_partition_membership(&conn, crawl_id, 1, saved_map).unwrap();
    conn.execute_batch(
        "INSERT INTO run (run_id, lifecycle, epoch, ended_at, uncapped, report)
         VALUES ('adopt-arch-crawl-p1', 'stopped', 1, NULL, 0, NULL);
         INSERT INTO usage_totals (usage_kind, currency, amount) VALUES ('requests', '', 7);
         INSERT INTO datasets (name, position, schema, schema_hash, key)
         VALUES ('pages', 0, NULL, NULL, '[]');
         INSERT INTO record_counts (dataset, committed, dropped, rejected)
         VALUES ('pages', 1, 0, 0);
         INSERT INTO records (dataset, number, work_item, url, committed_at, data, schema_hash, provenance)
         VALUES ('pages', 1, 'w0', 'https://acked.test/done', '2026-12-09T00:00:00Z', '{\"title\":\"kept\"}', NULL, '{\"request_id\":\"w0\"}');
         INSERT INTO work_items
         (id, url, method, body, label, depth, priority, forefront, position, domain_key, status)
         VALUES
         ('w1', 'https://acked.test/next', 'GET', NULL, 'page', 0, 0, NULL, 1, 'acked.test', 'pending'),
         ('w2', 'https://unacked.test/next', 'GET', NULL, 'page', 0, 0, NULL, 2, 'unacked.test', 'pending');",
    )
    .unwrap();
}

fn create_archive_and_index_fixture() -> (
    goodfetch_test_support::TestEnv,
    PathBuf,
    PathBuf,
    PartitionMap,
) {
    let env = goodfetch_test_support::TestEnv::new();
    let per_major = env.home().join("0.1");
    let folder = per_major.join("runs").join("adopt-arch-crawl-p1");
    std::fs::create_dir_all(&folder).unwrap();

    let crawl_id = RunId::parse("adopt-arch-crawl").unwrap();
    let lead_slot = PartitionSlot {
        partition: 0,
        member: "lead".to_owned(),
        run_id: RunId::parse("adopt-arch-crawl-p0").unwrap(),
        peer_address: "lead:9671".to_owned(),
    };
    let departing_slot = PartitionSlot {
        partition: 1,
        member: "member-a".to_owned(),
        run_id: RunId::parse("adopt-arch-crawl-p1").unwrap(),
        peer_address: "member-a:9671".to_owned(),
    };
    let saved_map = PartitionMap::new(1, vec![lead_slot.clone(), departing_slot]);
    let new_map = PartitionMap::new(2, vec![lead_slot]);

    let index_path = per_major.join("run-index.sqlite");
    {
        let idx = Connection::open(&index_path).unwrap();
        idx.execute_batch(
            "CREATE TABLE refetch_stops (
                domain TEXT NOT NULL,
                run_id TEXT NOT NULL,
                cause TEXT NOT NULL,
                project_file TEXT,
                stopped_at TEXT NOT NULL,
                PRIMARY KEY (domain, run_id)
            ) STRICT;
            INSERT INTO refetch_stops (domain, run_id, cause, project_file, stopped_at) VALUES
             ('acked.test', 'adopt-arch-crawl-p1', 'challenge', NULL, '2026-12-09T00:00:00Z'),
             ('unacked.test', 'adopt-arch-crawl-p1', 'challenge', NULL, '2026-12-09T00:00:00Z'),
             ('acked.test', 'other-run', 'challenge', NULL, '2026-12-09T00:00:00Z');",
        )
        .unwrap();
    }
    populate_archive_run_db(&folder, &crawl_id, &saved_map);
    (env, folder, index_path, new_map)
}

#[tokio::test]
async fn adopt_archives_departed_outputs_cleans_kept_run_index_and_is_idempotent() {
    let (_env, folder, index_path, new_map) = create_archive_and_index_fixture();

    // Pass 1: partial ack -> acked.test stop deleted, unacked.test + other-run kept, NOT archived yet.
    let partial_peer = Arc::new(FakeAdoptPeer::new(
        new_map.clone(),
        BTreeMap::from([
            ("acked.test".to_owned(), FakeHandoffOutcome::Acked),
            ("unacked.test".to_owned(), FakeHandoffOutcome::Unacked),
        ]),
    ));
    let _ = PartitionAdoptHook
        .try_adopt_folder(
            folder.clone(),
            Some("member-a".to_owned()),
            Arc::clone(&partial_peer) as Arc<dyn AdoptPeerClient>,
        )
        .await
        .expect("partial adopt returns Handled");
    assert_eq!(
        partial_peer.archived_partitions(),
        [] as [ArchivedPartition; 0]
    );
    assert_eq!(
        read_index_refetch_stops(&index_path),
        vec![
            ("acked.test".to_owned(), "other-run".to_owned()),
            ("unacked.test".to_owned(), "adopt-arch-crawl-p1".to_owned()),
        ]
    );

    // Pass 2: remaining domain acks -> deletes remaining stop and archives departed Partition on Lead.
    let full_peer = Arc::new(FakeAdoptPeer::new(
        new_map,
        BTreeMap::from([("unacked.test".to_owned(), FakeHandoffOutcome::Acked)]),
    ));
    let second = PartitionAdoptHook
        .try_adopt_folder(
            folder.clone(),
            Some("member-a".to_owned()),
            Arc::clone(&full_peer) as Arc<dyn AdoptPeerClient>,
        )
        .await
        .expect("completing adopt succeeds");
    assert!(matches!(
        second,
        AdoptHookOutcome::Handled { ref skipped, .. } if skipped.is_empty()
    ));
    let archived = full_peer.archived_partitions();
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].run_id.as_str(), "adopt-arch-crawl-p1");
    assert_eq!(archived[0].usage.requests, 7);
    assert_eq!(archived[0].datasets.len(), 1);
    assert_eq!(archived[0].datasets[0].name, "pages");
    assert_eq!(archived[0].datasets[0].committed, 1);
    assert_eq!(archived[0].records.get("pages").map(Vec::len), Some(1));
    assert_eq!(
        read_index_refetch_stops(&index_path),
        vec![("acked.test".to_owned(), "other-run".to_owned())]
    );

    // Pass 3: repeat runs adopt is idempotent and does NOT re-archive.
    let third = PartitionAdoptHook
        .try_adopt_folder(
            folder,
            Some("member-a".to_owned()),
            Arc::clone(&full_peer) as Arc<dyn AdoptPeerClient>,
        )
        .await
        .expect("repeat adopt succeeds idempotently");
    assert!(matches!(
        third,
        AdoptHookOutcome::Handled { ref adopted, ref skipped }
            if adopted.is_empty() && skipped == &vec!["adopt-arch-crawl-p1".to_owned()]
    ));
    assert_eq!(full_peer.archived_partitions().len(), 1);
}

#[test]
fn an_ended_receiver_without_work_items_or_domain_state_keeps_transferred_visits() {
    let (_env, run_file) = temp_run_file("offline-minimal-receiver");
    {
        let conn = create_fixture_db(&run_file, "finished", 2, false);
        conn.execute_batch("DROP TABLE work_items; DROP TABLE partition_domain_state;")
            .unwrap();
    }
    let snapshot = goodfetch_crawl::partition::DomainHandoffSnapshot {
        domain_key: "alpha.test".to_owned(),
        pending: Vec::new(),
        seen_fingerprints: vec!["key:opaque".to_owned()],
        domain_state: BTreeMap::from([("wall".to_owned(), json!({ "stopped": true }))]),
        useful_identities: Vec::new(),
        scope_seeds: Vec::new(),
    };

    install_ended_domain_snapshot(&run_file, None, &snapshot).unwrap();

    let conn = Connection::open_with_flags(&run_file, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let domains = goodfetch_crawl::partition::distinct_handoff_visited_domains(&conn).unwrap();
    assert_eq!(domains, ["alpha.test"]);
}

#[test]
fn install_ended_domain_snapshot_writes_visited_and_state_and_enforces_guards() {
    let (_env, run_file) = temp_run_file("offline-install-ended");
    {
        let _conn = create_fixture_db(&run_file, "finished", 2, true);
    }
    let snapshot = goodfetch_crawl::partition::DomainHandoffSnapshot {
        domain_key: "alpha.test".to_owned(),
        pending: Vec::new(),
        seen_fingerprints: vec!["https://alpha.test/1".to_owned(), "key:opaque-1".to_owned()],
        domain_state: BTreeMap::from([("wall".to_owned(), json!({ "stopped": true }))]),
        useful_identities: Vec::new(),
        scope_seeds: Vec::new(),
    };
    install_ended_domain_snapshot(&run_file, None, &snapshot)
        .expect("offline install into finished Partition succeeds");

    let conn = Connection::open_with_flags(&run_file, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let visits: Vec<(String, String)> = conn
        .prepare("SELECT identity, crawl_request FROM visited ORDER BY identity")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        visits,
        vec![
            (
                "https://alpha.test/1".to_owned(),
                "handoff:alpha.test".to_owned()
            ),
            ("key:opaque-1".to_owned(), "handoff:alpha.test".to_owned()),
        ]
    );
    assert_eq!(
        read_domain_state(&conn, "alpha.test", "wall").unwrap(),
        Some(json!({ "stopped": true }))
    );

    // Rejects Running lifecycle.
    let (_env2, running_file) = temp_run_file("offline-install-running");
    {
        let _conn = create_fixture_db(&running_file, "running", 1, false);
    }
    assert!(matches!(
        install_ended_domain_snapshot(&running_file, None, &snapshot),
        Err(EndedSourceError::NotEnded {
            lifecycle: Lifecycle::Running
        })
    ));

    // Rejects non-empty pending items.
    let mut with_pending = snapshot;
    with_pending
        .pending
        .push(goodfetch_crawl::partition::TransferredCrawlRequest {
            url: "https://alpha.test/pending".to_owned(),
            label: "page".to_owned(),
            payload: None,
            method: goodfetch_protocol::foxhound::frontier::HttpMethod::get(),
            headers: BTreeMap::new(),
            secret_headers: BTreeMap::new(),
            body: None,
            key: None,
            priority: 0,
            forefront: false,
            depth: 0,
            is_seed: false,
            attempts: 0,
            retried_from: 0,
        });
    assert!(matches!(
        install_ended_domain_snapshot(&run_file, None, &with_pending),
        Err(EndedSourceError::UnfinishedWorkItems { count: 1, .. })
    ));
}

fn seed_offline_purge_fixture(run_file: &Path) {
    let conn = create_fixture_db(run_file, "finished", 2, true);
    conn.execute_batch(
        "ALTER TABLE work_items ADD COLUMN url TEXT NOT NULL DEFAULT '';
         ALTER TABLE work_items ADD COLUMN method TEXT NOT NULL DEFAULT 'GET';
         ALTER TABLE work_items ADD COLUMN body BLOB;
         ALTER TABLE work_items ADD COLUMN label TEXT NOT NULL DEFAULT 'page';
         CREATE TABLE payloads (
             request TEXT NOT NULL PRIMARY KEY,
             payload TEXT NOT NULL
         ) STRICT;
         CREATE TABLE url_fragments (
             scope TEXT NOT NULL PRIMARY KEY,
             keeps INTEGER NOT NULL
         ) STRICT;
         INSERT INTO url_fragments (scope, keeps) VALUES ('run', 0), ('label:frag', 1);
         INSERT INTO work_items (id, domain_key, status, url, method, body, label) VALUES
          ('w-seen-url', 'alpha.test', 'pending', 'https://alpha.test/seen', 'GET', NULL, 'page'),
          ('w-seen-key', 'alpha.test', 'pending', 'https://alpha.test/custom', 'GET', NULL, 'page'),
          ('w-seen-frag-fallback', 'alpha.test', 'pending', 'https://alpha.test/doc#sec1', 'GET', NULL, 'frag'),
          ('w-unseen', 'alpha.test', 'pending', 'https://alpha.test/unseen', 'GET', NULL, 'page'),
          ('w-other-domain', 'beta.test', 'pending', 'https://beta.test/seen', 'GET', NULL, 'page'),
          ('w-settled', 'alpha.test', 'succeeded', 'https://alpha.test/done', 'GET', NULL, 'page');
         INSERT INTO visited (identity, crawl_request) VALUES
          ('https://alpha.test/seen', 'w-seen-url'),
          ('key:opaque-1', 'w-seen-key'),
          ('https://alpha.test/unseen', 'w-unseen'),
          ('https://beta.test/seen', 'w-other-domain'),
          ('https://alpha.test/done', 'w-settled');
         INSERT INTO payloads (request, payload) VALUES
          ('w-seen-url', '{\"tag\":1}'),
          ('w-seen-key', '{\"tag\":2}'),
          ('w-unseen', '{\"tag\":3}');",
    )
    .unwrap();
}

#[test]
fn install_ended_domain_snapshot_purges_preexisting_pending_work_items_in_seen_fingerprints() {
    let (_env, run_file) = temp_run_file("offline-install-purge-seen-pending");
    seed_offline_purge_fixture(&run_file);

    let seen_frag_ident = goodfetch_frontier::canonical_identity(
        &goodfetch_frontier::Url::parse("https://alpha.test/doc#sec1").unwrap(),
        goodfetch_frontier::Declared {
            method: &goodfetch_protocol::foxhound::frontier::HttpMethod::get(),
            body: None,
            key: None,
            keeps_fragment: true,
        },
    );
    let snapshot = goodfetch_crawl::partition::DomainHandoffSnapshot {
        domain_key: "alpha.test".to_owned(),
        pending: Vec::new(),
        seen_fingerprints: vec![
            "https://alpha.test/seen".to_owned(),
            "key:opaque-1".to_owned(),
            seen_frag_ident.clone(),
        ],
        domain_state: BTreeMap::new(),
        useful_identities: Vec::new(),
        scope_seeds: Vec::new(),
    };
    install_ended_domain_snapshot(&run_file, None, &snapshot).expect(
        "offline install must purge matching pending work items before inserting handoff visits",
    );

    let conn = Connection::open_with_flags(&run_file, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let collect_strings = |sql: &str| -> Vec<String> {
        conn.prepare(sql)
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        collect_strings("SELECT id FROM work_items ORDER BY id"),
        vec!["w-other-domain", "w-settled", "w-unseen"]
    );
    assert_eq!(
        collect_strings("SELECT request FROM payloads ORDER BY request"),
        vec!["w-unseen"]
    );
    let visits: Vec<(String, String)> = conn
        .prepare("SELECT identity, crawl_request FROM visited ORDER BY identity")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut expected_visits = vec![
        (seen_frag_ident, "handoff:alpha.test".to_owned()),
        ("https://alpha.test/done".to_owned(), "w-settled".to_owned()),
        (
            "https://alpha.test/seen".to_owned(),
            "handoff:alpha.test".to_owned(),
        ),
        (
            "https://alpha.test/unseen".to_owned(),
            "w-unseen".to_owned(),
        ),
        (
            "https://beta.test/seen".to_owned(),
            "w-other-domain".to_owned(),
        ),
        ("key:opaque-1".to_owned(), "handoff:alpha.test".to_owned()),
    ];
    expected_visits.sort();
    assert_eq!(visits, expected_visits);
}

#[tokio::test]
async fn adopt_reroutes_pending_domain_from_closed_primary_owner_to_live_partition() {
    let (_env, folder, _) = create_kept_partition_folder("kept-reroute", "alpha.test", "beta.test");
    let lead_slot = PartitionSlot {
        partition: 0,
        member: "lead".to_owned(),
        run_id: RunId::parse("adopt-crawl-p0").unwrap(),
        peer_address: "lead:9671".to_owned(),
    };
    let worker_b_slot = PartitionSlot {
        partition: 2,
        member: "worker-b".to_owned(),
        run_id: RunId::parse("adopt-crawl-p2").unwrap(),
        peer_address: "worker-b:9671".to_owned(),
    };
    let two_surviving = PartitionMap::new(2, vec![lead_slot, worker_b_slot]);
    let closed = two_surviving.owner_of("alpha.test");
    let closed_partition = closed.partition;
    let primary_alpha = closed.member.clone();
    let backup_alpha = if primary_alpha == "lead" {
        "worker-b".to_owned()
    } else {
        "lead".to_owned()
    };
    let primary_beta = two_surviving.owner_of("beta.test").member.clone();
    let backup_beta = if primary_beta == "lead" {
        "worker-b".to_owned()
    } else {
        "lead".to_owned()
    };

    // Primary owner of alpha.test is closed (Unacked), backup is live (Acked).
    // Both beta.test owners are handled (primary or backup live).
    let peer = Arc::new(FakeAdoptPeer::with_reroute(
        two_surviving,
        BTreeMap::from([
            (
                (primary_alpha.clone(), "alpha.test".to_owned()),
                FakeHandoffOutcome::Unacked,
            ),
            (
                (backup_alpha.clone(), "alpha.test".to_owned()),
                FakeHandoffOutcome::Acked,
            ),
            (
                (primary_beta, "beta.test".to_owned()),
                FakeHandoffOutcome::Acked,
            ),
            (
                (backup_beta, "beta.test".to_owned()),
                FakeHandoffOutcome::Acked,
            ),
        ]),
        vec![backup_alpha.clone()],
    ));

    let outcome = PartitionAdoptHook
        .try_adopt_folder(
            folder,
            Some("member-a".to_owned()),
            Arc::clone(&peer) as Arc<dyn AdoptPeerClient>,
        )
        .await
        .expect("rerouted adopt succeeds");
    assert_eq!(
        *peer.reroutes.lock().unwrap(),
        [json!({
            "crawl_id": "adopt-crawl",
            "domain_key": "alpha.test",
            "excluded_partitions": [closed_partition],
            "from_member": "member-a",
        })]
    );
    let AdoptHookOutcome::Handled { adopted, skipped } = outcome else {
        panic!("expected Handled outcome, got {outcome:?}");
    };
    assert!(
        skipped.is_empty(),
        "rerouted adopt must leave nothing skipped: {skipped:?}"
    );
    assert!(
        adopted
            .iter()
            .any(|run| run.owner == backup_alpha && run.run_epoch >= 3),
        "alpha.test must be adopted onto live backup `{backup_alpha}` at bumped epoch: {adopted:?}"
    );
    assert_eq!(
        peer.archived_partitions().len(),
        1,
        "completed rerouted adopt must archive departed Partition"
    );
}

#[tokio::test]
async fn adopt_archives_empty_kept_partition_once_when_not_yet_archived() {
    let env = goodfetch_test_support::TestEnv::new();
    let folder = env.home().join("kept-empty-archive");
    std::fs::create_dir_all(&folder).unwrap();
    let crawl_id = RunId::parse("adopt-empty-crawl").unwrap();
    let lead_slot = PartitionSlot {
        partition: 0,
        member: "lead".to_owned(),
        run_id: RunId::parse("adopt-empty-crawl-p0").unwrap(),
        peer_address: "lead:9671".to_owned(),
    };
    let departing_slot = PartitionSlot {
        partition: 1,
        member: "member-a".to_owned(),
        run_id: RunId::parse("adopt-empty-crawl-p1").unwrap(),
        peer_address: "member-a:9671".to_owned(),
    };
    let saved_map = PartitionMap::new(1, vec![lead_slot.clone(), departing_slot]);
    let new_map = PartitionMap::new(2, vec![lead_slot]);
    {
        let conn = Connection::open(folder.join(RUN_FILE)).unwrap();
        conn.execute_batch(
            "CREATE TABLE run (
                run_id TEXT NOT NULL PRIMARY KEY,
                lifecycle TEXT NOT NULL,
                epoch INTEGER NOT NULL,
                ended_at TEXT,
                uncapped INTEGER NOT NULL DEFAULT 0,
                report TEXT
            ) STRICT;
            CREATE TABLE usage_totals (
                usage_kind TEXT NOT NULL,
                currency TEXT NOT NULL,
                amount INTEGER NOT NULL,
                PRIMARY KEY (usage_kind, currency)
            ) STRICT;
            CREATE TABLE work_items (
                id TEXT NOT NULL PRIMARY KEY,
                url TEXT NOT NULL,
                method TEXT NOT NULL,
                headers TEXT,
                secret_headers TEXT,
                body BLOB,
                label TEXT NOT NULL,
                depth INTEGER NOT NULL,
                priority INTEGER NOT NULL,
                forefront INTEGER,
                attempts INTEGER NOT NULL DEFAULT 0,
                retried_from INTEGER NOT NULL DEFAULT 0,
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
        crate::handoff::tests::create_handoff_tables(&conn);
        write_partition_membership(&conn, &crawl_id, 1, &saved_map).unwrap();
        conn.execute(
            "INSERT INTO run (run_id, lifecycle, epoch, ended_at, uncapped, report)
             VALUES ('adopt-empty-crawl-p1', 'finished', 1, NULL, 0, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO usage_totals (usage_kind, currency, amount) VALUES ('requests', '', 4)",
            [],
        )
        .unwrap();
    }

    let peer = Arc::new(FakeAdoptPeer::new(new_map, BTreeMap::new()));
    let first = PartitionAdoptHook
        .try_adopt_folder(
            folder.clone(),
            Some("member-a".to_owned()),
            Arc::clone(&peer) as Arc<dyn AdoptPeerClient>,
        )
        .await
        .expect("empty unarchived kept partition archives cleanly");
    assert!(
        matches!(first, AdoptHookOutcome::Handled { ref adopted, ref skipped } if adopted.is_empty() && skipped.is_empty()),
        "expected empty skipped after archival, got {first:?}"
    );
    assert_eq!(peer.archived_partitions().len(), 1);
    assert_eq!(peer.archived_partitions()[0].usage.requests, 4);

    let second = PartitionAdoptHook
        .try_adopt_folder(
            folder,
            Some("member-a".to_owned()),
            Arc::clone(&peer) as Arc<dyn AdoptPeerClient>,
        )
        .await
        .expect("repeat adopt skips already-archived empty partition");
    assert!(
        matches!(second, AdoptHookOutcome::Handled { ref adopted, ref skipped } if adopted.is_empty() && skipped == &vec!["adopt-empty-crawl-p1".to_owned()]),
        "repeat adopt must skip already-archived empty partition: {second:?}"
    );
    assert_eq!(peer.archived_partitions().len(), 1);
}

fn populate_partition_tables_on_conn(
    conn: &Connection,
    run_id: &str,
    crawl_id: &RunId,
    saved_map: &PartitionMap,
) {
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    conn.execute_batch(
        "CREATE TABLE run (
            run_id TEXT NOT NULL PRIMARY KEY,
            lifecycle TEXT NOT NULL,
            epoch INTEGER NOT NULL,
            ended_at TEXT,
            uncapped INTEGER NOT NULL DEFAULT 0,
            report TEXT
        ) STRICT;
        CREATE TABLE usage_totals (
            usage_kind TEXT NOT NULL,
            currency TEXT NOT NULL,
            amount INTEGER NOT NULL,
            PRIMARY KEY (usage_kind, currency)
        ) STRICT;
        CREATE TABLE usage_parts (
            usage_kind TEXT NOT NULL,
            part TEXT NOT NULL,
            amount INTEGER NOT NULL,
            PRIMARY KEY (usage_kind, part)
        ) STRICT;
        CREATE TABLE work_items (
            id TEXT NOT NULL PRIMARY KEY,
            url TEXT NOT NULL,
            method TEXT NOT NULL,
            headers TEXT,
            secret_headers TEXT,
            body BLOB,
            label TEXT NOT NULL,
            depth INTEGER NOT NULL,
            priority INTEGER NOT NULL,
            forefront INTEGER,
            attempts INTEGER NOT NULL DEFAULT 0,
            retried_from INTEGER NOT NULL DEFAULT 0,
            position INTEGER NOT NULL,
            domain_key TEXT,
            status TEXT NOT NULL
        ) STRICT;
        CREATE TABLE visited (
            identity TEXT NOT NULL PRIMARY KEY,
            crawl_request TEXT NOT NULL,
            last_seen_at INTEGER
        ) STRICT, WITHOUT ROWID;
        CREATE TABLE request_counts (
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (kind, name)
        ) STRICT;
        CREATE TABLE record_counts (
            dataset TEXT NOT NULL PRIMARY KEY,
            committed INTEGER NOT NULL,
            dropped INTEGER NOT NULL,
            rejected INTEGER NOT NULL
        ) STRICT;
        CREATE TABLE record_drop_counts (
            dataset TEXT NOT NULL,
            reason TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (dataset, reason)
        ) STRICT;",
    )
    .unwrap();
    for stmt in goodfetch_dataset::TABLES.statements {
        conn.execute_batch(stmt).unwrap();
    }
    crate::handoff::tests::create_handoff_tables(conn);
    write_partition_membership(conn, crawl_id, 1, saved_map).unwrap();
    conn.execute(
        "INSERT INTO run (run_id, lifecycle, epoch, ended_at, uncapped, report)
         VALUES (?1, 'finished', 4, NULL, 0, NULL)",
        [run_id],
    )
    .unwrap();
}

fn open_per_install_fixture(
    env: &goodfetch_test_support::TestEnv,
) -> (PathBuf, PathBuf, InstallDatabase) {
    let per_major = env.home().join("0.1");
    let custom_runs = env.folder().join("custom-install-runs");
    std::fs::create_dir_all(&per_major).unwrap();
    std::fs::create_dir_all(&custom_runs).unwrap();

    let install_path = per_major.join(INSTALL_FILE);
    let install =
        InstallDatabase::open(&install_path, &custom_runs, &RunStateOptions::default()).unwrap();
    let run_file = custom_runs.join("per-install-p1").join(RUN_FILE);
    let crawl_id = RunId::parse("per-install").unwrap();
    let saved_map = PartitionMap::new(
        1,
        vec![
            PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: RunId::parse("per-install-p0").unwrap(),
                peer_address: "lead:9671".to_owned(),
            },
            PartitionSlot {
                partition: 1,
                member: "member-a".to_owned(),
                run_id: RunId::parse("per-install-p1").unwrap(),
                peer_address: "member-a:9671".to_owned(),
            },
        ],
    );
    let conn = Connection::open_with_flags_and_vfs(
        &run_file,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        install.vfs(),
    )
    .unwrap();
    populate_partition_tables_on_conn(&conn, "per-install-p1", &crawl_id, &saved_map);
    conn.execute_batch(
        "INSERT INTO work_items
         (id, url, method, body, label, depth, priority, forefront, position, domain_key, status)
         VALUES ('w1', 'https://alpha.test/1', 'GET', NULL, 'page', 0, 0, NULL, 1, 'alpha.test', 'succeeded');
         INSERT INTO visited (identity, crawl_request)
         VALUES ('https://alpha.test/1', 'w1');
         INSERT INTO partition_domain_state (domain_key, area, state_json)
         VALUES ('alpha.test', 'wall', '{\"stopped\":true}');
         INSERT INTO datasets (name, position, schema, schema_hash, key)
         VALUES ('pages', 0, NULL, NULL, '[]');
         INSERT INTO record_counts (dataset, committed, dropped, rejected)
         VALUES ('pages', 1, 0, 0);
         INSERT INTO records (dataset, number, work_item, url, committed_at, data, schema_hash, provenance)
         VALUES ('pages', 1, 'w1', 'https://alpha.test/1', '2026-12-09T00:00:00Z', '{\"ok\":true}', NULL, '{\"request_id\":\"w1\"}');",
    )
    .unwrap();
    drop(conn);
    (per_major, run_file, install)
}

#[test]
fn per_install_live_vfs_supports_offline_reads_writes_and_dataset_records() {
    let env = goodfetch_test_support::TestEnv::new();
    let (per_major, run_file, install) = open_per_install_fixture(&env);
    assert!(
        !run_file.exists(),
        "per_install layout must not write a per-run run.sqlite file on disk"
    );

    let domains = crate::handoff::try_distinct_domains_in_run_file(&run_file, Some(&per_major))
        .expect("live per_install VFS must list domains");
    assert_eq!(domains, vec!["alpha.test".to_owned()]);

    let export =
        read_ended_domain_snapshots(&run_file, Some(&per_major), &["alpha.test".to_owned()])
            .expect("live per_install VFS must export ended snapshots");
    assert_eq!(export.run_epoch, 4);
    assert_eq!(export.snapshots.len(), 1);
    assert_eq!(
        export.snapshots[0].seen_fingerprints,
        vec!["https://alpha.test/1".to_owned()]
    );
    assert_eq!(
        export.snapshots[0].domain_state.get("wall"),
        Some(&json!({ "stopped": true }))
    );

    let by_name =
        read_partition_records_offline(&run_file, Some(&per_major), &["pages".to_owned()]);
    assert_eq!(by_name.get("pages").map(Vec::len), Some(1));

    let (recs, has_more) = read_partition_dataset_records_page_offline(
        &run_file,
        Some(&per_major),
        "pages",
        0,
        None,
        None,
        None,
    )
    .expect("live per_install VFS must read dataset records");
    assert!(!has_more);
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].url, "https://alpha.test/1");

    let removed = remove_ended_domain_state(
        &run_file,
        Some(&per_major),
        4,
        "alpha.test",
        &["wall".to_owned()],
    )
    .expect("live per_install VFS must remove transferred domain state");
    assert_eq!(removed, 1);

    let incoming = goodfetch_crawl::partition::DomainHandoffSnapshot {
        domain_key: "beta.test".to_owned(),
        pending: Vec::new(),
        seen_fingerprints: vec!["https://beta.test/9".to_owned()],
        domain_state: BTreeMap::from([("politeness".to_owned(), json!({ "delay_ms": 100 }))]),
        useful_identities: Vec::new(),
        scope_seeds: Vec::new(),
    };
    install_ended_domain_snapshot(&run_file, Some(&per_major), &incoming)
        .expect("live per_install VFS must install adopted snapshot");

    let after = read_ended_domain_snapshots(
        &run_file,
        Some(&per_major),
        &["alpha.test".to_owned(), "beta.test".to_owned()],
    )
    .unwrap();
    assert!(after.snapshots[0].domain_state.is_empty());
    assert_eq!(
        after.snapshots[1].seen_fingerprints,
        vec!["https://beta.test/9".to_owned()]
    );
    assert_eq!(
        after.snapshots[1].domain_state.get("politeness"),
        Some(&json!({ "delay_ms": 100 }))
    );

    drop(install);

    // After the live Daemon drops `InstallDatabase`, scoped `InstallDatabase::open`
    // must still serve reads and writes using `per_major` even for a custom `runs_dir`.
    let cold_export =
        read_ended_domain_snapshots(&run_file, Some(&per_major), &["beta.test".to_owned()])
            .expect("scoped InstallDatabase::open must read custom-location per_install run");
    assert_eq!(
        cold_export.snapshots[0].seen_fingerprints,
        vec!["https://beta.test/9".to_owned()]
    );
}

#[tokio::test]
async fn per_install_scoped_vfs_supports_offline_runs_adopt_and_idempotency() {
    let env = goodfetch_test_support::TestEnv::new();
    let per_major = env.home().join("0.1");
    let runs_dir = per_major.join("runs");
    let folder = runs_dir.join("adopt-install-p1");
    std::fs::create_dir_all(&folder).unwrap();

    let crawl_id = RunId::parse("adopt-install").unwrap();
    let lead_slot = PartitionSlot {
        partition: 0,
        member: "lead".to_owned(),
        run_id: RunId::parse("adopt-install-p0").unwrap(),
        peer_address: "lead:9671".to_owned(),
    };
    let departing_slot = PartitionSlot {
        partition: 1,
        member: "member-a".to_owned(),
        run_id: RunId::parse("adopt-install-p1").unwrap(),
        peer_address: "member-a:9671".to_owned(),
    };
    let saved_map = PartitionMap::new(1, vec![lead_slot.clone(), departing_slot]);
    let new_map = PartitionMap::new(2, vec![lead_slot]);

    {
        let install = InstallDatabase::open(
            &per_major.join(INSTALL_FILE),
            &runs_dir,
            &RunStateOptions::default(),
        )
        .unwrap();
        let conn = Connection::open_with_flags_and_vfs(
            folder.join(RUN_FILE),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            install.vfs(),
        )
        .unwrap();
        populate_partition_tables_on_conn(&conn, "adopt-install-p1", &crawl_id, &saved_map);
        conn.execute_batch(
            "INSERT INTO usage_totals (usage_kind, currency, amount) VALUES ('requests', '', 5);
             INSERT INTO datasets (name, position, schema, schema_hash, key)
             VALUES ('pages', 0, NULL, NULL, '[]');
             INSERT INTO record_counts (dataset, committed, dropped, rejected)
             VALUES ('pages', 1, 0, 0);
             INSERT INTO records (dataset, number, work_item, url, committed_at, data, schema_hash, provenance)
             VALUES ('pages', 1, 'w0', 'https://alpha.test/done', '2026-12-09T00:00:00Z', '{\"from\":\"per_install\"}', NULL, '{\"request_id\":\"w0\"}');
             INSERT INTO work_items
             (id, url, method, body, label, depth, priority, forefront, position, domain_key, status)
             VALUES
             ('w1', 'https://alpha.test/pending', 'GET', NULL, 'page', 0, 0, NULL, 1, 'alpha.test', 'pending');",
        )
        .unwrap();
    }
    assert!(
        !folder.join(RUN_FILE).exists(),
        "kept per_install Partition has no on-disk run.sqlite"
    );

    let peer = Arc::new(FakeAdoptPeer::new(
        new_map,
        BTreeMap::from([("alpha.test".to_owned(), FakeHandoffOutcome::Acked)]),
    ));
    let first = PartitionAdoptHook
        .try_adopt_folder(
            folder.clone(),
            Some("member-a".to_owned()),
            Arc::clone(&peer) as Arc<dyn AdoptPeerClient>,
        )
        .await
        .expect("per_install runs adopt succeeds via scoped InstallDatabase");
    assert!(matches!(
        first,
        AdoptHookOutcome::Handled { ref adopted, ref skipped }
            if adopted.len() == 1 && skipped.is_empty()
    ));
    let archived = peer.archived_partitions();
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].usage.requests, 5);
    assert_eq!(archived[0].records.get("pages").map(Vec::len), Some(1));

    let second = PartitionAdoptHook
        .try_adopt_folder(
            folder,
            Some("member-a".to_owned()),
            Arc::clone(&peer) as Arc<dyn AdoptPeerClient>,
        )
        .await
        .expect("repeat per_install runs adopt stays idempotent");
    assert!(matches!(
        second,
        AdoptHookOutcome::Handled { ref adopted, ref skipped }
            if adopted.is_empty() && skipped == &vec!["adopt-install-p1".to_owned()]
    ));
    assert_eq!(peer.archived_partitions().len(), 1);

    let missing_folder = runs_dir.join("absent-run-p9");
    let not_mine = PartitionAdoptHook
        .try_adopt_folder(
            missing_folder,
            Some("member-a".to_owned()),
            Arc::clone(&peer) as Arc<dyn AdoptPeerClient>,
        )
        .await
        .expect("missing per_install folder returns NotMine");
    assert_eq!(not_mine, AdoptHookOutcome::NotMine);
}

#[test]
fn lookup_run_folder_in_index_resolves_relative_and_absolute_custom_locations() {
    let env = goodfetch_test_support::TestEnv::new();
    let per_major = env.home().join("0.1");
    let custom_dir = env.folder().join("elsewhere-runs");
    std::fs::create_dir_all(&per_major).unwrap();
    let index_path = per_major.join("run-index.sqlite");
    {
        let conn = Connection::open(&index_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .unwrap();
        conn.execute_batch(
            "CREATE TABLE runs (
                run_id TEXT NOT NULL PRIMARY KEY,
                location TEXT NOT NULL
            ) STRICT;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO runs (run_id, location) VALUES (?1, ?2), (?3, ?4)",
            (
                "rel-p0",
                "runs/rel-p0",
                "abs-p1",
                custom_dir.join("abs-p1").to_string_lossy().as_ref(),
            ),
        )
        .unwrap();
    }
    let shm_file = PathBuf::from(format!("{}-shm", index_path.display()));
    if shm_file.exists() {
        std::fs::remove_file(&shm_file).unwrap();
    }

    assert_eq!(
        lookup_run_folder_in_index(&per_major, &RunId::parse("rel-p0").unwrap()),
        Some(per_major.join("runs/rel-p0"))
    );
    assert_eq!(
        lookup_run_folder_in_index(&per_major, &RunId::parse("abs-p1").unwrap()),
        Some(custom_dir.join("abs-p1"))
    );
    assert_eq!(
        lookup_run_folder_in_index(&per_major, &RunId::parse("missing-p2").unwrap()),
        None
    );
}

/// Regression for #4502 (Disprove #4b): `read_kept_partition_for_adopt` reads
/// kept `run-index.sqlite` through WAL-recovery `with_offline_read` (recovering
/// uncheckpointed WAL-without-`-shm`) and propagates SQLite errors instead of
/// silently swallowing them into `Vec::new()`.
#[test]
fn read_kept_partition_recovers_wal_run_index_and_propagates_corrupt_index() {
    let (_env, folder, index_path, _new_map) = create_archive_and_index_fixture();

    // Rewrite `run-index.sqlite` in WAL mode with an uncheckpointed stop and
    // delete `-shm` so a plain `SQLITE_OPEN_READ_ONLY` fails with
    // `SQLITE_READONLY_RECOVERY`.
    {
        let idx = Connection::open(&index_path).unwrap();
        idx.pragma_update(None, "journal_mode", "WAL").unwrap();
        idx.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .unwrap();
        idx.execute(
            "INSERT OR REPLACE INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
             VALUES ('wal-only.test', 'adopt-arch-crawl-p1', 'challenge', NULL, '2026-12-09T01:00:00Z')",
            [],
        )
        .unwrap();
    }
    let shm_file = PathBuf::from(format!("{}-shm", index_path.display()));
    if shm_file.exists() {
        std::fs::remove_file(&shm_file).unwrap();
    }

    let export = crate::handoff::read_kept_partition_for_adopt(&folder)
        .expect("WAL-without-shm run-index.sqlite must recover cleanly")
        .expect("Partition export present");
    assert!(
        export.refetch_stops.contains_key("wal-only.test"),
        "uncheckpointed WAL refetch stop must be read from kept run-index.sqlite: {:?}",
        export.refetch_stops
    );

    // Corrupt `run-index.sqlite`: must propagate an error instead of returning empty stops.
    std::fs::write(&index_path, b"not a valid sqlite database").unwrap();
    let wal_file = PathBuf::from(format!("{}-wal", index_path.display()));
    let _ = std::fs::remove_file(&wal_file);
    let _ = std::fs::remove_file(&shm_file);
    let err = crate::handoff::read_kept_partition_for_adopt(&folder)
        .err()
        .expect("corrupt kept run-index.sqlite must fail closed instead of swallowing errors");
    assert!(
        err.to_string().contains("run-index")
            || err.to_string().contains("SQLite")
            || err.to_string().contains("database"),
        "error should report SQLite failure: {err}"
    );
}

/// Regression for #4502 (Disprove #4a): `insert_transferred_refetch_stops_atomic`
/// inserts stops in a single `BEGIN IMMEDIATE` transaction checking exact
/// `changes() > 0` per row, so rollback via `delete_refetch_stops_atomic`
/// deletes ONLY newly inserted rows and NEVER deletes pre-existing stops; a
/// trigger failure mid-batch rolls back the entire transaction cleanly.
#[test]
fn atomic_refetch_stops_insert_and_rollback_preserves_preexisting_stops() {
    use crate::handoff::TransferredRefetchStop;
    let (_env, _folder, index_path, _new_map) = create_archive_and_index_fixture();
    let target_run = RunId::parse("adopt-arch-crawl-p1").unwrap();

    // `acked.test` already exists on `target_run`; `fresh.test` is new.
    let stops = vec![
        TransferredRefetchStop {
            domain: "acked.test".to_owned(),
            first_stopped_ms: 1_765_238_400_000,
            last_run: target_run.clone(),
            cause: "challenge".to_owned(),
            project_file: None,
        },
        TransferredRefetchStop {
            domain: "fresh.test".to_owned(),
            first_stopped_ms: 1_765_238_400_000,
            last_run: target_run.clone(),
            cause: "challenge".to_owned(),
            project_file: None,
        },
    ];
    let inserted = super::insert_transferred_refetch_stops_atomic(&index_path, &target_run, &stops)
        .expect("atomic insert succeeds");
    assert_eq!(
        inserted,
        vec!["fresh.test".to_owned()],
        "pre-existing stop must have changes()==0 and not be marked for rollback"
    );

    // Rollback must delete `fresh.test` while keeping pre-existing `acked.test` & `unacked.test`.
    super::delete_refetch_stops_atomic(&index_path, &target_run, &inserted)
        .expect("atomic rollback succeeds");
    assert_eq!(
        read_index_refetch_stops(&index_path),
        vec![
            ("acked.test".to_owned(), "adopt-arch-crawl-p1".to_owned()),
            ("acked.test".to_owned(), "other-run".to_owned()),
            ("unacked.test".to_owned(), "adopt-arch-crawl-p1".to_owned()),
        ]
    );

    // Mid-batch trigger failure rolls back the entire BEGIN IMMEDIATE transaction.
    {
        let idx = Connection::open(&index_path).unwrap();
        idx.execute_batch(
            "CREATE TRIGGER fail_second_stop
             BEFORE INSERT ON refetch_stops
             WHEN NEW.domain = 'boom.test'
             BEGIN
                 SELECT RAISE(ABORT, 'injected stop insert failure');
             END;",
        )
        .unwrap();
    }
    let failing_batch = vec![
        TransferredRefetchStop {
            domain: "would-commit.test".to_owned(),
            first_stopped_ms: 1_765_238_400_000,
            last_run: target_run.clone(),
            cause: "challenge".to_owned(),
            project_file: None,
        },
        TransferredRefetchStop {
            domain: "boom.test".to_owned(),
            first_stopped_ms: 1_765_238_400_000,
            last_run: target_run.clone(),
            cause: "challenge".to_owned(),
            project_file: None,
        },
    ];
    assert!(
        super::insert_transferred_refetch_stops_atomic(&index_path, &target_run, &failing_batch)
            .is_err(),
        "mid-batch trigger failure must return Err"
    );
    assert_eq!(
        read_index_refetch_stops(&index_path),
        vec![
            ("acked.test".to_owned(), "adopt-arch-crawl-p1".to_owned()),
            ("acked.test".to_owned(), "other-run".to_owned()),
            ("unacked.test".to_owned(), "adopt-arch-crawl-p1".to_owned()),
        ],
        "failed BEGIN IMMEDIATE transaction must leave zero partial rows"
    );
}

/// Regression for #4501 (Disprove #5): `install_ended_domain_snapshot` must
/// reject writes with `EndedSourceError::NotEnded { lifecycle: Running }` when
/// a concurrent `run.resume` already holds the folder's `run.lock` writer lock
/// even before it updates `run.lifecycle = 'running'` in `run.sqlite`.
#[test]
fn install_ended_domain_snapshot_rejects_live_writer_lock() {
    let env = goodfetch_test_support::TestEnv::new();
    let folder = env.folder().join("ended-target-p0");
    std::fs::create_dir_all(&folder).unwrap();
    let run_file = folder.join("run.sqlite");
    {
        let conn = Connection::open(&run_file).unwrap();
        conn.execute_batch(
            "CREATE TABLE run (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                lifecycle TEXT NOT NULL,
                run_epoch INTEGER NOT NULL DEFAULT 1
             ) STRICT;
             INSERT INTO run (id, lifecycle, run_epoch) VALUES (1, 'finished', 1);
             CREATE TABLE visited (
                identity TEXT PRIMARY KEY,
                crawl_request TEXT NOT NULL
             ) STRICT;
             CREATE TABLE partition_domain_state (
                domain_key TEXT NOT NULL,
                area TEXT NOT NULL,
                state_json TEXT NOT NULL,
                PRIMARY KEY (domain_key, area)
             ) STRICT;",
        )
        .unwrap();
    }
    // Hold an exclusive OS lock on `run.lock` (exactly as `run.resume` does
    // before updating `run.lifecycle` to `'running'`).
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(folder.join("run.lock"))
        .unwrap();
    lock_file.try_lock().expect("acquire exclusive run.lock");

    let snapshot = goodfetch_crawl::partition::DomainHandoffSnapshot {
        domain_key: "raced.test".to_owned(),
        pending: Vec::new(),
        seen_fingerprints: vec!["GET https://raced.test/1".to_owned()],
        domain_state: BTreeMap::from([("wall_allowance".to_owned(), json!({ "stopped": true }))]),
        useful_identities: Vec::new(),
        scope_seeds: Vec::new(),
    };
    let err = install_ended_domain_snapshot(&run_file, None, &snapshot)
        .expect_err("live run.lock must reject offline snapshot install");
    assert!(
        matches!(
            err,
            EndedSourceError::NotEnded {
                lifecycle: Lifecycle::Running
            }
        ),
        "expected NotEnded(Running), got {err:?}"
    );
    drop(lock_file);

    // Verify nothing was written while locked, and install succeeds once released.
    let conn = Connection::open(&run_file).unwrap();
    let visited_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM visited", [], |row| row.get(0))
        .unwrap();
    assert_eq!(visited_count, 0);
    drop(conn);

    install_ended_domain_snapshot(&run_file, None, &snapshot)
        .expect("offline install succeeds once writer lock is released");
}

/// Regression for #4504 (Disprove #6a):
/// 1. Probing a missing `run_id` while a live `InstallDatabase` owns `runs_dir`
///    must fail cleanly without calling `InstallDatabase::open` or disturbing
///    the live `InstallDatabase` registration.
/// 2. Concurrent multi-threaded offline reads and writes on an offline
///    `per_install` `run-state.sqlite` must serialize cleanly across the live
///    VFS probe and scoped `InstallDatabase::open` fallback without split-brain
///    `SQLITE_CANTOPEN` errors.
#[test]
fn per_install_concurrent_scoped_access_and_missing_run_do_not_clobber_vfs() {
    let env = goodfetch_test_support::TestEnv::new();
    let (per_major, run_file, install) = open_per_install_fixture(&env);

    // 1. Probing a missing run while a live `InstallDatabase` is active must
    //    NOT open a competing `InstallDatabase` or disturb live VFS access.
    let missing_run_file = run_file
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("does-not-exist-p9")
        .join(RUN_FILE);
    let err = read_ended_domain_snapshots(
        &missing_run_file,
        Some(&per_major),
        &["alpha.test".to_owned()],
    )
    .expect_err("missing per_install run must fail cleanly");
    assert!(
        matches!(err, EndedSourceError::Sqlite(_)),
        "expected sqlite open error for missing run, got {err:?}"
    );
    // Live VFS must still read the real run cleanly afterward.
    let live_export =
        read_ended_domain_snapshots(&run_file, Some(&per_major), &["alpha.test".to_owned()])
            .expect("live InstallDatabase must remain intact after missing-run probe");
    assert_eq!(live_export.snapshots.len(), 1);
    assert_eq!(
        live_export.snapshots[0].seen_fingerprints,
        vec!["https://alpha.test/1".to_owned()]
    );

    // 2. Drop the live `InstallDatabase`, then race 8 concurrent threads mixing
    //    offline reads and writes via the scoped `InstallDatabase::open` path.
    drop(install);

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for idx in 0..8usize {
        let barrier = std::sync::Arc::clone(&barrier);
        let run_file = run_file.clone();
        let per_major = per_major.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for iter in 0..3usize {
                if idx % 2 == 0 {
                    let domain = format!("t{idx}-i{iter}.test");
                    let snapshot = goodfetch_crawl::partition::DomainHandoffSnapshot {
                        domain_key: domain.clone(),
                        pending: Vec::new(),
                        seen_fingerprints: vec![format!("https://{domain}/1")],
                        domain_state: BTreeMap::from([(
                            "politeness".to_owned(),
                            json!({ "worker": idx, "iter": iter }),
                        )]),
                        useful_identities: Vec::new(),
                        scope_seeds: Vec::new(),
                    };
                    install_ended_domain_snapshot(&run_file, Some(&per_major), &snapshot)
                        .expect("concurrent scoped per_install write must succeed");
                } else {
                    let export = read_ended_domain_snapshots(
                        &run_file,
                        Some(&per_major),
                        &["alpha.test".to_owned()],
                    )
                    .expect("concurrent scoped per_install read must succeed");
                    assert_eq!(export.snapshots.len(), 1);
                    assert_eq!(
                        export.snapshots[0].seen_fingerprints,
                        vec!["https://alpha.test/1".to_owned()]
                    );
                }
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread must not panic");
    }

    // All 4 writers * 3 iterations = 12 domains + alpha.test must be durably present.
    let domains = crate::handoff::try_distinct_domains_in_run_file(&run_file, Some(&per_major))
        .expect("all concurrent scoped writes must persist cleanly");
    assert!(domains.contains(&"alpha.test".to_owned()));
    for idx in (0..8usize).step_by(2) {
        for iter in 0..3usize {
            let domain = format!("t{idx}-i{iter}.test");
            let export = read_ended_domain_snapshots(
                &run_file,
                Some(&per_major),
                std::slice::from_ref(&domain),
            )
            .expect("written domain must be readable after concurrent run");
            assert_eq!(
                export.snapshots[0].seen_fingerprints,
                vec![format!("https://{domain}/1")]
            );
        }
    }
}
