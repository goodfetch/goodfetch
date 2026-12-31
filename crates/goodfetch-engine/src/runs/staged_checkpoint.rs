//! Temporary staged Checkpoint file guard with async blocking cleanup and a
//! best-effort `Drop` fallback on panics or cancelled futures (ADRs 0002, 0102
//! and 0116; issue 3472).

use std::path::{Path, PathBuf};

use crate::tasks::BlockingThreads;

/// Removes a temporary staged Checkpoint file on async blocking threads when
/// explicitly cleaned up, with a best-effort fallback on drop for panics or
/// cancelled futures.
pub(crate) struct StagedCheckpointFile(Option<PathBuf>);

impl StagedCheckpointFile {
    pub(super) fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    /// Atomically writes `bytes` to `path` on `blocking` and returns a guard
    /// owning the staged file.
    ///
    /// Constructing the guard inside the blocking closure before writing
    /// guarantees cleanup on both post-`persist` errors (such as a failing
    /// `sync_folder`) and future cancellation/drop (Tokio drops an unreceived
    /// blocking return value on the blocking thread).
    pub(crate) async fn write(
        blocking: &BlockingThreads,
        path: PathBuf,
        bytes: hyper::body::Bytes,
    ) -> std::io::Result<Self> {
        blocking
            .run(move || {
                let guard = Self::new(path);
                crate::durable::create_and_replace(guard.path(), &bytes)?;
                Ok(guard)
            })
            .await
    }

    pub(crate) fn path(&self) -> &Path {
        self.0
            .as_deref()
            .expect("invariant: staged checkpoint path is present until removed")
    }

    pub(crate) async fn remove(mut self, blocking: &BlockingThreads) {
        if let Some(path) = self.0.take() {
            #[expect(
                clippy::disallowed_methods,
                reason = "removes temporary staged Checkpoint file on the owner's blocking threads"
            )]
            let _ = blocking.run(move || std::fs::remove_file(&path)).await;
        }
    }
}

impl Drop for StagedCheckpointFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            #[expect(
                clippy::disallowed_methods,
                reason = "best-effort fallback cleanup of a temporary Checkpoint staging file on drop"
            )]
            let _ = std::fs::remove_file(path);
        }
    }
}
