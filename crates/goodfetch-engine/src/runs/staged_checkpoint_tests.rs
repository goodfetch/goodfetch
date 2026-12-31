#![expect(
    clippy::disallowed_methods,
    reason = "unit tests inspect temporary staging files on disk outside async engine workers"
)]

use std::future::Future as _;
#[cfg(unix)]
use std::path::PathBuf;
use std::task::{Context, Waker};

use hyper::body::Bytes;

use super::StagedCheckpointFile;
use crate::tasks::{BlockingPolicy, TaskOwner};

#[test]
fn staged_checkpoint_write_cleans_up_when_future_is_dropped_mid_write() {
    let dir = tempfile::TempDir::new().unwrap();
    let staged = dir.path().join(".resume-checkpoint-cancel.sqlite");
    let payload = Bytes::from(vec![0xAB_u8; 64 * 1024]);

    let runtime = goodfetch_test_support::real_time_runtime();
    runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let blocking = owner.blocking_threads();

        // Happy path writes the staged file and explicit `remove` deletes it.
        let ok_path = dir.path().join(".resume-checkpoint-ok.sqlite");
        let guard = StagedCheckpointFile::write(&blocking, ok_path.clone(), payload.clone())
            .await
            .unwrap();
        assert_eq!(std::fs::read(guard.path()).unwrap(), payload.as_ref());
        guard.remove(&blocking).await;
        assert!(!ok_path.exists());

        // Poll once to schedule the blocking write, then drop the future
        // before awaiting completion: the blocking closure still owns the
        // guard and must remove the file when its unreceived result drops.
        let mut fut = Box::pin(StagedCheckpointFile::write(
            &blocking,
            staged.clone(),
            payload,
        ));
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let _ = fut.as_mut().poll(&mut cx);
        drop(fut);

        owner.wait().await;
    });
    drop(runtime);

    assert!(
        !staged.exists(),
        "cancelled staged write must not leak {staged:?}"
    );
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        leftovers.is_empty(),
        "expected no leftover staging files: {leftovers:?}"
    );
}

#[cfg(unix)]
#[test]
fn staged_checkpoint_write_cleans_up_on_post_persist_sync_folder_error() {
    use std::os::unix::fs::PermissionsExt as _;

    struct RestoreMode(PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    let dir = tempfile::TempDir::new().unwrap();
    let run_dir = dir.path().join("run");
    std::fs::create_dir(&run_dir).unwrap();
    // `0o300` (write + execute, no read) allows `NamedTempFile` creation,
    // `file.persist`, and `remove_file`, while `sync_folder` (`File::open`)
    // fails with `EACCES` after `file.persist` has already created `staged`.
    std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    let restore = RestoreMode(run_dir.clone());
    if std::fs::File::open(&run_dir).is_ok() {
        // Running with root/CAP_DAC_OVERRIDE bypasses `0o300` read denial.
        return;
    }

    let staged = run_dir.join(".resume-checkpoint-sync-err.sqlite");
    let runtime = goodfetch_test_support::real_time_runtime();
    let error = runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let blocking = owner.blocking_threads();
        let result = StagedCheckpointFile::write(
            &blocking,
            staged.clone(),
            Bytes::from_static(b"sqlite-bytes"),
        )
        .await;
        owner.wait().await;
        result.err().expect("sync_folder must fail on 0o300 folder")
    });
    drop(runtime);
    drop(restore);

    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(
        !staged.exists(),
        "post-persist sync_folder error must not leak {staged:?}"
    );
}

#[test]
fn unknown_stop_reason_maps_to_stop_event_without_panicking() {
    let unknown: super::StopReason =
        serde_json::from_str(r#"{"kind":"future_reason"}"#).expect("valid unknown stop reason");
    assert!(matches!(unknown, super::StopReason::Unknown(_)));
    let event = super::End::Stopped(unknown).event();
    assert_eq!(
        super::lifecycle::apply(super::Lifecycle::Running, event),
        Ok(super::Next::To(super::Lifecycle::Stopped))
    );
}
