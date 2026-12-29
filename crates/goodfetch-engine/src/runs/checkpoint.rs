//! Stateless off-loop Checkpoint staging and taking (ADRs 0002, 0102, 0116,
//! 0122 and 0142; issue 3472): downloads remote object-storage Checkpoints
//! into a drop-guarded staging file and writes local or object-storage
//! Checkpoints of live or interrupted Runs outside the Runs registry loop.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use goodfetch_protocol::checkpoint::{RUN_CHECKPOINTING, RunCheckpointing};
use goodfetch_protocol::run::{Checkpoint, RunId};

use super::RunError;
use super::writer::{LockError, take_lock};
use crate::checkpoint::{self, WriteError};
use crate::checkpoint_storage::{Driver, Location, ObjectLocation, StoreError};
use crate::clock::Clock;
use crate::engine_context::EngineContext;
use crate::events::Events;
use crate::governor::Governor;
use crate::run_state::{RUN_FILE, RunState, RunStateError};
use crate::secrets::RunSecrets;
use crate::settings::{Resolved, RunSettings};
use crate::tasks::{BlockingThreads, TaskOwner};

/// Removes a temporary staged Checkpoint file on async blocking threads when
/// explicitly cleaned up, with a best-effort fallback on drop for panics or
/// cancelled futures.
pub(crate) struct StagedCheckpointFile(Option<PathBuf>);

impl StagedCheckpointFile {
    fn new(path: PathBuf) -> Self {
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

/// Downloads a remote object-storage Checkpoint into a temporary staging file
/// inside `folder`.
pub(super) async fn stage_remote_checkpoint_with_secrets(
    engine: &EngineContext,
    run_id: &RunId,
    folder: PathBuf,
    object: &ObjectLocation,
    settings: Option<&RunSettings>,
    secrets: &RunSecrets,
) -> Result<StagedCheckpointFile, RunError> {
    let machine_snapshot;
    let resolved = if let Some(s) = settings {
        s.resolved()
    } else {
        machine_snapshot = engine.settings().snapshot().await;
        machine_snapshot
            .resolved()
            .map_err(|error| RunError::Unavailable {
                run_id: run_id.clone(),
                folder: folder.clone(),
                error: error.to_string(),
            })?
    };
    let driver = Driver::from_settings(
        object.scheme,
        resolved,
        secrets,
        Some(run_id),
        engine.clock(),
        engine.blocking_threads(),
    )
    .await
    .map_err(|error| RunError::Unavailable {
        run_id: run_id.clone(),
        folder: folder.clone(),
        error: error.to_string(),
    })?;
    let bytes = driver
        .download_bytes(object)
        .await
        .map_err(|error| RunError::Unavailable {
            run_id: run_id.clone(),
            folder: folder.clone(),
            error: error.to_string(),
        })?;
    let nonce = engine.draw_u64();
    let staged = folder.join(format!(".resume-checkpoint-{nonce}.sqlite"));
    StagedCheckpointFile::write(&engine.blocking_threads(), staged, bytes)
        .await
        .map_err(|error| RunError::Unavailable {
            run_id: run_id.clone(),
            folder,
            error: StoreError::LocalIo(error.to_string()).to_string(),
        })
}

/// Where a stopping Run's Checkpoint goes, and what writes it.
pub(super) struct CheckpointTo {
    pub(super) destination: PathBuf,
    pub(super) vfs: Option<String>,
    pub(super) nonce: u64,
    pub(super) events: Events,
    pub(super) governor: Governor,
    pub(super) object_storage: Option<(Arc<Resolved>, RunSecrets)>,
}

/// A Checkpoint being written of a Run, live or interrupted.
pub(super) struct Taking {
    pub(super) run_id: RunId,
    pub(super) folder: PathBuf,
    pub(super) destination: PathBuf,
    pub(super) vfs: Option<String>,
    pub(super) nonce: u64,
    pub(super) clock: Clock,
    pub(super) events: Events,
    pub(super) tasks: Arc<TaskOwner>,
    /// What tells whether its destination's filesystem is at `critical`.
    pub(super) governor: Governor,
    /// A live Run's writer, whose open batch it seals before it copies the
    /// run file, so the copy holds every write answered before it (ADR
    /// 0142); none once the Run's end was written.
    pub(super) sealing: Option<RunState>,
    /// Settings and Secret resolver for object-storage Checkpoints (`s3://`,
    /// `gs://`, `az://`, issue 3472).
    pub(super) object_storage: Option<(Arc<Resolved>, RunSecrets)>,
}

/// An object upload keeps its staging guard through the last read. The
/// governor, writer and driver all use the path owned by that guard.
enum CheckpointDestination {
    Local(PathBuf),
    ObjectStore {
        target: ObjectLocation,
        driver: Box<Driver>,
        staged: StagedCheckpointFile,
    },
}

impl CheckpointDestination {
    fn path(&self) -> &Path {
        match self {
            Self::Local(path) => path,
            Self::ObjectStore { staged, .. } => staged.path(),
        }
    }

    async fn remove_staging(self, blocking: &BlockingThreads) {
        match self {
            Self::Local(_) => {}
            Self::ObjectStore { staged, .. } => staged.remove(blocking).await,
        }
    }
}

impl Taking {
    fn store_error(&self, error: &StoreError) -> RunError {
        RunError::WriteFailed {
            run_id: self.run_id.clone(),
            message: error.to_string(),
            folder: self.folder.clone(),
            reason: error.write_reason(),
            os_code: None,
        }
    }

    /// Resolve credentials before announcing a Checkpoint or writing any bytes.
    async fn prepare_destination(&self) -> Result<CheckpointDestination, RunError> {
        let location = match self.destination.to_str() {
            Some(raw) => Location::parse(raw).map_err(|error| self.store_error(&error.into()))?,
            None => Location::Local(self.destination.clone()),
        };
        let target = match location {
            Location::Local(path) => return Ok(CheckpointDestination::Local(path)),
            Location::Object(target) => target,
        };
        let Some((settings, secrets)) = &self.object_storage else {
            return Err(RunError::WriteFailed {
                run_id: self.run_id.clone(),
                message: "object-storage Checkpoints require a live Run's settings and Secrets"
                    .to_owned(),
                folder: self.folder.clone(),
                reason: "invalid_input",
                os_code: None,
            });
        };
        let driver = Driver::from_settings(
            target.scheme,
            settings,
            secrets,
            Some(&self.run_id),
            self.clock,
            self.tasks.blocking_threads(),
        )
        .await
        .map_err(|error| self.store_error(&error))?;
        let path = self
            .folder
            .join(format!(".upload-checkpoint-{}.sqlite", self.nonce));
        Ok(CheckpointDestination::ObjectStore {
            target,
            driver: Box::new(driver),
            staged: StagedCheckpointFile::new(path),
        })
    }

    /// Refuse a critical filesystem first (ADR 0122), then announce a live
    /// Checkpoint and seal any open Run-state batch before copying it (ADR 0142).
    async fn begin_copy(&self, live_epoch: Option<u64>, path: &Path) -> Result<(), RunError> {
        let (governor, check_path) = (self.governor.clone(), path.to_owned());
        let critical = self
            .tasks
            .blocking(move || governor.storage_at(&check_path))
            .await
            .is_some_and(|filesystem| filesystem.is_critical());
        if critical {
            return Err(RunError::WriteFailed {
                run_id: self.run_id.clone(),
                message: format!(
                    "the filesystem of `{}` is at the critical storage level",
                    path.display()
                ),
                folder: crate::durable::parent_folder(path).to_path_buf(),
                reason: "storage_full",
                os_code: None,
            });
        }
        if let Some(run_epoch) = live_epoch {
            let checkpointing = RunCheckpointing {
                run_id: self.run_id.clone(),
                run_epoch,
            };
            self.events
                .publish(
                    &RUN_CHECKPOINTING,
                    Some(self.run_id.as_str()),
                    &checkpointing,
                )
                .await;
        }
        if let Some(state) = &self.sealing {
            state.seal().await.map_err(|error| {
                RunError::of_write(&self.run_id, &self.folder, WriteError::Source(error))
            })?;
        }
        Ok(())
    }

    pub(super) async fn take(self, live_epoch: Option<u64>) -> Result<Checkpoint, RunError> {
        let destination = self.prepare_destination().await?;
        let blocking = self.tasks.blocking_threads();
        if let Err(error) = self.begin_copy(live_epoch, destination.path()).await {
            destination.remove_staging(&blocking).await;
            return Err(error);
        }

        // A blocking copy can outlive its waiter. Its guard travels with the
        // write and comes back only with a complete file.
        let (folder, vfs, nonce) = (self.folder.clone(), self.vfs.clone(), self.nonce);
        let written = self
            .tasks
            .blocking(move || {
                let _lock = match live_epoch {
                    Some(_) => None,
                    None => match take_lock(&folder) {
                        Ok(lock) => Some(lock),
                        Err(LockError::Held) => return Ok(None),
                        Err(LockError::Io(error)) => {
                            return Err(WriteError::Source(RunStateError::Sqlite {
                                path: folder,
                                message: error,
                            }));
                        }
                    },
                };
                let run_file = folder.join(RUN_FILE);
                let written = if live_epoch.is_some() {
                    checkpoint::write_live(&run_file, vfs.as_deref(), destination.path(), nonce)
                } else {
                    checkpoint::write(&run_file, vfs.as_deref(), destination.path(), nonce)
                };
                written.map(|written| Some((written, destination)))
            })
            .await
            .map_err(|error| RunError::of_write(&self.run_id, &self.folder, error))?;
        let Some((written, destination)) = written else {
            return Err(RunError::Busy {
                run_id: self.run_id,
                folder: self.folder,
            });
        };
        let result = self.finish(written, &destination).await;
        destination.remove_staging(&blocking).await;
        result
    }

    async fn finish(
        self,
        written: checkpoint::Written,
        destination: &CheckpointDestination,
    ) -> Result<Checkpoint, RunError> {
        let reported_location = match destination {
            CheckpointDestination::Local(path) => path.display().to_string(),
            CheckpointDestination::ObjectStore {
                target,
                driver,
                staged,
            } => {
                driver
                    .upload(staged.path(), target)
                    .await
                    .map_err(|error| self.store_error(&error))?;
                target.raw.clone()
            }
        };
        Ok(Checkpoint {
            run_id: self.run_id,
            location: reported_location,
            size: written.size,
            digest: written.digest,
            run_epoch: written.run_epoch,
            journal_position: written.journal_position,
            time: self.clock.point_in_time(),
        })
    }
}
