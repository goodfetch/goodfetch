//! A reader of one Run's committed state (ADRs 0031 and 0102): it reads the
//! run file read-only, so it never takes the writer lock and never holds
//! the writer back, whichever engine wrote the file and whether or not one
//! still does. While this engine's writer works the Run, it reads on the
//! connections that writer's readers keep (ADR 0138); otherwise on a
//! connection of its own, opened for each read and closed after it, which
//! never outlives the writer of another engine that may still close the
//! file, so that writer stays the last connection and folds its WAL into
//! the file. While this engine's writer works the Run, the reader waits
//! for its next commit or the Run's end; while another engine's writer
//! holds the Run's writer lock, as an Attached engine crawling a Run a
//! reader on the Daemon follows, the reader looks at the run file again
//! every [`ELSEWHERE_POLL`]; a Run with no live writer anywhere has nothing
//! more to come (ADRs 0102 and 0103).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::run::{RunId, RunKind};
use rusqlite::Connection;
use tokio::sync::watch;

use super::folder::open_reader;
use super::{Ended, RUN_FILE, RunError, Writer, test_writer};
use crate::checkpoint;
use crate::clock::Clock;
use crate::run_state::RunStateReaders;
use crate::tasks::TaskOwner;

/// What [`RunReader::read_checkpoint`] found in a Checkpoint.
#[derive(Debug)]
pub enum CheckpointRead<T> {
    /// The Checkpoint held this Run of the expected kind, and the read ran on it.
    Matched(T),
    /// The Checkpoint held this Run, but of another [`RunKind`].
    WrongKind,
}

/// A reader of a Run's committed state.
#[derive(Debug)]
pub struct RunReader {
    run_id: RunId,
    folder: PathBuf,
    vfs: Option<String>,
    tasks: Arc<TaskOwner>,
    following: Option<Following>,
    /// Whether this engine's writer worked the Run when the reader opened,
    /// so its writer lock, while held, is this engine's own.
    ours: bool,
    /// Whether another engine's writer held the Run's writer lock at the
    /// last [`RunReader::is_live`].
    elsewhere: bool,
    clock: Clock,
    elsewhere_poll: Duration,
}

/// What opens a Run's state read-only, as a reader that takes no lock.
#[derive(Clone, Debug)]
pub struct RunFileOpener {
    file: PathBuf,
    vfs: Option<String>,
}

impl RunFileOpener {
    /// A read-only connection of the run file's committed state; `None`
    /// when the Run has no run file.
    ///
    /// # Errors
    ///
    /// SQLite's, when the file cannot be opened.
    pub fn open(&self) -> rusqlite::Result<Option<Connection>> {
        open_reader(&self.file, self.vfs.as_deref())
    }
}

/// What a reader follows of a Run this engine works: its writer's commits
/// and its end.
#[derive(Debug)]
pub(super) struct Following {
    /// The writer's commits, or `None` once the Run is ending.
    pub(super) commits: Option<watch::Receiver<u64>>,
    /// The Run's report, once it ended.
    pub(super) report: watch::Receiver<Option<Ended>>,
    /// The writer's readers, which read the run file beside it.
    pub(super) readers: Option<Arc<RunStateReaders>>,
}

impl RunReader {
    pub(super) fn new(
        run_id: RunId,
        folder: PathBuf,
        vfs: Option<String>,
        tasks: Arc<TaskOwner>,
        following: Option<Following>,
        clock: Clock,
        elsewhere_poll: Duration,
    ) -> Self {
        Self {
            run_id,
            folder,
            vfs,
            tasks,
            ours: following.is_some(),
            following,
            elsewhere: false,
            clock,
            elsewhere_poll,
        }
    }

    /// The Run's folder.
    pub(super) fn folder(&self) -> &std::path::Path {
        &self.folder
    }

    /// What opens the run file read-only as each of this reader's reads
    /// does, for a reader that reads off the engine's tasks, such as the
    /// SQL tab's table functions, which DuckDB calls on its own threads
    /// (ADR 0057).
    pub fn opener(&self) -> RunFileOpener {
        RunFileOpener {
            file: self.folder.join(RUN_FILE),
            vfs: self.vfs.clone(),
        }
    }

    /// Runs `work` under the engine's blocking policy, opening nothing:
    /// work that reads the run file through [`RunReader::opener`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting: the work runs to its end.
    pub async fn blocking<T, F>(&self, work: F) -> T
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.tasks.blocking(work).await
    }

    /// Whether more may be committed: this engine's writer still works the
    /// Run, or, for a Run this engine did not work when the reader opened,
    /// another engine's writer holds its writer lock, which the reader
    /// tests without taking it. Read it before a read, so that read sees
    /// every commit made before the answer turned `false`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub async fn is_live(&mut self) -> bool {
        if let Some(following) = &self.following
            && following.report.borrow().is_some()
        {
            self.following = None;
        }
        if self.following.is_some() {
            return true;
        }
        if self.ours {
            return false;
        }
        let folder = self.folder.clone();
        self.elsewhere = self
            .tasks
            .blocking(move || test_writer(&folder))
            .await
            .is_ok_and(|writer| writer == Writer::Live);
        self.elsewhere
    }

    /// Like [`RunReader::is_live`], but surfaces a failed writer-lock probe
    /// (`test_writer`) as [`RunError::Unavailable`] rather than silently
    /// reporting `false` (ADR 0103, spec #4753).
    ///
    /// # Errors
    ///
    /// [`RunError::Unavailable`] when probing the Run folder's writer lock
    /// fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub async fn probe_live(&mut self) -> Result<bool, RunError> {
        if let Some(following) = &self.following
            && following.report.borrow().is_some()
        {
            self.following = None;
        }
        if self.following.is_some() {
            return Ok(true);
        }
        if self.ours {
            return Ok(false);
        }
        let folder = self.folder.clone();
        let writer = self
            .tasks
            .blocking(move || test_writer(&folder))
            .await
            .map_err(|error| RunError::Unavailable {
                run_id: self.run_id.clone(),
                folder: self.folder.clone(),
                error: error.to_string(),
            })?;
        self.elsewhere = writer == Writer::Live;
        Ok(self.elsewhere)
    }

    /// Runs `work` on a read-only connection of the run file's committed
    /// state, on the writer's readers while it follows the Run, otherwise
    /// on one opened for it, under the engine's blocking policy. A
    /// commit made after it started makes the next [`RunReader::changed`]
    /// return.
    ///
    /// # Errors
    ///
    /// `NotFound` when the Run has no run file, `Unavailable` when it
    /// cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting: the read runs to its end.
    pub async fn read<T, F>(&mut self, work: F) -> Result<T, RunError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let readers = self.following.as_mut().and_then(|following| {
            if let Some(commits) = &mut following.commits {
                commits.borrow_and_update();
            }
            following.readers.clone()
        });
        let read = match readers {
            Some(readers) => readers.read(work).await.map(Some),
            None => self.read_opened(work).await,
        };
        match read {
            Ok(Some(answer)) => Ok(answer),
            Ok(None) => Err(RunError::NotFound(self.run_id.clone())),
            Err(error) => Err(RunError::Unavailable {
                run_id: self.run_id.clone(),
                folder: self.folder.clone(),
                error: error.to_string(),
            }),
        }
    }

    /// Runs `work` on a read-only connection of the Checkpoint at `path` under
    /// the engine's blocking policy, once the Checkpoint's format version is
    /// readable and it holds this reader's Run. Returns `Ok(None)` when `path`
    /// cannot be opened or read or holds another Run (leaving `Runs::resume`
    /// to report the Checkpoint's canonical error), `Ok(Some(CheckpointRead::WrongKind))`
    /// when it holds a Run of another [`RunKind`], and `Ok(Some(CheckpointRead::Matched(..)))`
    /// when `work` succeeded.
    ///
    /// # Errors
    ///
    /// `Unavailable` when `work` itself fails on a readable Checkpoint of the
    /// expected kind.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting: the read runs to its end.
    pub async fn read_checkpoint<T, F>(
        &self,
        path: PathBuf,
        expected_kind: RunKind,
        work: F,
    ) -> Result<Option<CheckpointRead<T>>, RunError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let run_id = self.run_id.clone();
        let folder = self.folder.clone();
        self.tasks
            .blocking(move || {
                let Ok(connection) = checkpoint::open_checkpoint(&path) else {
                    return Ok(None);
                };
                let Ok(held) = checkpoint::read(&connection, &path) else {
                    return Ok(None);
                };
                if held.run_id != run_id.as_str() {
                    return Ok(None);
                }
                if held.kind != expected_kind {
                    return Ok(Some(CheckpointRead::WrongKind));
                }
                work(&connection)
                    .map(|answer| Some(CheckpointRead::Matched(answer)))
                    .map_err(|error| RunError::Unavailable {
                        run_id,
                        folder,
                        error: error.to_string(),
                    })
            })
            .await
    }

    /// Runs `work` as [`RunReader::read`] does, on a connection opened for
    /// it alone: `None` when the Run has no run file.
    async fn read_opened<T, F>(&self, work: F) -> rusqlite::Result<Option<T>>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let file = self.folder.join(RUN_FILE);
        let vfs = self.vfs.clone();
        self.tasks
            .blocking(move || -> rusqlite::Result<Option<T>> {
                match open_reader(&file, vfs.as_deref())? {
                    Some(connection) => work(&connection).map(Some),
                    None => Ok(None),
                }
            })
            .await
    }

    /// Waits for a commit after the last read began, or for the Run's end;
    /// while another engine's writer works the Run, for [`ELSEWHERE_POLL`];
    /// returns at once when nothing more comes.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub async fn changed(&mut self) {
        let Some(Following {
            commits, report, ..
        }) = &mut self.following
        else {
            if self.elsewhere {
                self.clock.sleep(self.elsewhere_poll).await;
            }
            return;
        };
        let ended = report.wait_for(Option::is_some);
        let (mut registry_gone, mut writer_gone) = (false, false);
        match commits.as_mut() {
            Some(writer) => {
                tokio::select! {
                    ended = ended => registry_gone = ended.is_err(),
                    changed = writer.changed() => writer_gone = changed.is_err(),
                }
            }
            None => registry_gone = ended.await.is_err(),
        }
        if writer_gone {
            *commits = None;
        }
        if registry_gone {
            self.following = None;
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests create temporary Run folders outside async production workers"
)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::{TestEnv, runtime};

    use super::RunReader;
    use crate::clock::Clock;
    use crate::runs::RunError;
    use crate::runs::writer::take_lock;
    use crate::tasks::{BlockingPolicy, TaskOwner};

    #[test]
    fn probe_live_reports_unavailable_when_writer_lock_probe_fails() {
        let env = TestEnv::new();
        let folder = env.folder().join("run-unreadable-lock");
        std::fs::write(&folder, b"not-a-directory").unwrap();

        let tasks = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let mut reader = RunReader::new(
            RunId::parse("run-probe-fail").unwrap(),
            folder,
            None,
            tasks,
            None,
            Clock::system(),
            Duration::from_millis(5),
        );

        let err = runtime()
            .block_on(reader.probe_live())
            .expect_err("non-directory run folder must surface RunError::Unavailable");
        assert!(matches!(err, RunError::Unavailable { .. }), "got {err:?}");
    }

    #[test]
    fn probe_live_distinguishes_free_and_held_writer_locks() {
        let env = TestEnv::new();
        let folder = env.folder().join("run-live-check");
        std::fs::create_dir_all(&folder).unwrap();

        let tasks = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let mut reader = RunReader::new(
            RunId::parse("run-probe-live").unwrap(),
            folder.clone(),
            None,
            tasks,
            None,
            Clock::system(),
            Duration::from_millis(5),
        );

        let rt = runtime();
        assert!(!rt.block_on(reader.probe_live()).unwrap());
        let _guard = take_lock(&folder).ok().expect("lock should be free");
        assert!(rt.block_on(reader.probe_live()).unwrap());
    }
}
