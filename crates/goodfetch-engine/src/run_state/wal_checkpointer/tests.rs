use std::path::{Path, PathBuf};
use std::time::Duration;

use goodfetch_test_support::{TestEnv, wal_of};
use rusqlite::Connection;

use super::{open_wal_checkpointer, passive_checkpoint};
use crate::run_state::connection_durability;
use crate::sqlite_store::{self, Access, File, Synchronous};
use crate::sqlite_wal;

/// Blob size written into the test WAL so copying frames into the main
/// file grows it unmistakably past its empty header page.
const BLOB_BYTES: u64 = 64 * 1024;

/// Reads an integer pragma from `connection`.
fn pragma_i64(connection: &Connection, name: &str) -> i64 {
    connection
        .pragma_query_value(None, name, |row| row.get(0))
        .unwrap()
}

/// Size of `path` on disk, or 0 if missing.
#[expect(
    clippy::disallowed_methods,
    reason = "a test's own file-size check, on no Shared path (ADR 0140)"
)]
fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |metadata| metadata.len())
}

/// Creates a WAL-mode database with uncheckpointed blob frames and closes
/// its writer without checkpointing so `-wal` holds the blob.
fn prepare_wal_file(env: &TestEnv) -> PathBuf {
    let path = env.folder().join("run.sqlite");
    let writer = File::new(&path, None).connect(Access::Create).unwrap();
    sqlite_wal::enter(&writer, Duration::from_secs(1)).unwrap();
    sqlite_store::no_checkpoint_on_close(&writer).unwrap();
    writer
        .execute_batch(
            "CREATE TABLE blobs (data BLOB) STRICT;
             INSERT INTO blobs (data) VALUES (randomblob(65536));",
        )
        .unwrap();
    drop(writer);
    assert!(wal_of(&path).exists());
    assert!(file_len(&path) < BLOB_BYTES);
    path
}

/// A freshly opened checkpointer connection leaves SQLite's default
/// durability pragmas untouched until the first checkpoint, while still
/// preserving `-wal` on close (`no_checkpoint_on_close`, #4438).
#[test]
fn open_wal_checkpointer_leaves_durability_pragmas_default_and_keeps_wal_on_close() {
    let env = TestEnv::new();
    let path = prepare_wal_file(&env);
    let before = file_len(&path);

    let connection = open_wal_checkpointer(&path, None).unwrap();
    assert_eq!(pragma_i64(&connection, "synchronous"), 2);
    if cfg!(target_os = "macos") {
        assert_eq!(pragma_i64(&connection, "fullfsync"), 0);
        assert_eq!(pragma_i64(&connection, "checkpoint_fullfsync"), 0);
    }
    drop(connection);

    assert!(wal_of(&path).exists());
    assert_eq!(file_len(&path), before);
}

/// The first `passive_checkpoint` applies deferred `Synchronous::Normal`
/// durability pragmas, clears the pending state, and copies WAL frames.
#[test]
fn first_passive_checkpoint_applies_deferred_durability_and_clears_pending() {
    let env = TestEnv::new();
    let path = prepare_wal_file(&env);
    let connection = open_wal_checkpointer(&path, None).unwrap();
    let mut pending = Some(connection_durability(
        Synchronous::Normal,
        Synchronous::Normal,
    ));

    let was_blocked = passive_checkpoint(&connection, &mut pending).unwrap();

    assert!(!was_blocked);
    assert!(pending.is_none());
    assert_eq!(pragma_i64(&connection, "synchronous"), 1);
    if cfg!(target_os = "macos") {
        assert_eq!(pragma_i64(&connection, "fullfsync"), 1);
        assert_eq!(pragma_i64(&connection, "checkpoint_fullfsync"), 1);
    }
    assert!(file_len(&path) >= BLOB_BYTES);
    drop(connection);
    assert!(wal_of(&path).exists());
}

/// When applying deferred durability fails (for example inside an open
/// transaction where SQLite refuses `PRAGMA synchronous`), `passive_checkpoint`
/// returns `Err`, keeps `pending_durability` intact, skips `PASSIVE`, and
/// succeeds once the transaction rolls back.
#[test]
fn passive_checkpoint_retries_deferred_durability_after_apply_error() {
    let env = TestEnv::new();
    let path = prepare_wal_file(&env);
    let before = file_len(&path);
    let connection = open_wal_checkpointer(&path, None).unwrap();
    let durability = connection_durability(Synchronous::Normal, Synchronous::Normal);
    let mut pending = Some(durability);

    sqlite_store::run_cached(&connection, "BEGIN").unwrap();
    let error = passive_checkpoint(&connection, &mut pending).unwrap_err();
    assert!(
        matches!(error, rusqlite::Error::SqliteFailure(..)),
        "expected SQLite error when changing synchronous inside a transaction, got {error:?}"
    );
    assert_eq!(pending, Some(durability));
    assert_eq!(pragma_i64(&connection, "synchronous"), 2);
    assert_eq!(file_len(&path), before);

    sqlite_store::run_cached(&connection, "ROLLBACK").unwrap();
    let was_blocked = passive_checkpoint(&connection, &mut pending).unwrap();
    assert!(!was_blocked);
    assert!(pending.is_none());
    assert_eq!(pragma_i64(&connection, "synchronous"), 1);
    if cfg!(target_os = "macos") {
        assert_eq!(pragma_i64(&connection, "fullfsync"), 1);
        assert_eq!(pragma_i64(&connection, "checkpoint_fullfsync"), 1);
    }
    assert!(file_len(&path) >= BLOB_BYTES);
}

/// Once deferred durability has been applied, later `passive_checkpoint`
/// calls do not re-apply pragmas.
#[test]
fn subsequent_passive_checkpoint_does_not_reapply_durability_pragmas() {
    let env = TestEnv::new();
    let path = prepare_wal_file(&env);
    let connection = open_wal_checkpointer(&path, None).unwrap();
    let mut pending = Some(connection_durability(
        Synchronous::Normal,
        Synchronous::Normal,
    ));

    assert!(!passive_checkpoint(&connection, &mut pending).unwrap());
    assert!(pending.is_none());
    assert_eq!(pragma_i64(&connection, "synchronous"), 1);

    connection
        .pragma_update(None, "synchronous", "FULL")
        .unwrap();
    assert_eq!(pragma_i64(&connection, "synchronous"), 2);

    assert!(!passive_checkpoint(&connection, &mut pending).unwrap());
    assert!(pending.is_none());
    assert_eq!(pragma_i64(&connection, "synchronous"), 2);
}
