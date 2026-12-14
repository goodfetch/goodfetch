//! A store's file as one engine opens it once (#1886): its writes on a
//! writer, an actor of `tasks` that keeps its connection, and its reads on
//! the writer's owner's blocking threads, on one connection they keep
//! beside the writer's, so a read never waits behind a write. A call that
//! fails lets its connection go, and the next opens the file again.

use std::path::Path;
use std::sync::Arc;

use rusqlite::Connection;

use crate::sync::Mutex;

use crate::tasks::{ActorStopped, StateActor, TaskOwner};

/// A store's file, as [`KeptStore`] opens it.
pub(crate) trait StoreFile: std::fmt::Debug + Send + Sync + 'static {
    /// What its calls fail with.
    type Error: Send + 'static;

    /// Where it lies.
    fn path(&self) -> &Path;

    /// Whether the file is there, which a `missing` answer waits for: on
    /// the disk, unless the file opens through a VFS of its own.
    fn exists(&self) -> bool {
        self.path().exists()
    }

    /// A connection for its writes: the file and its tables made when they
    /// are not there.
    ///
    /// # Errors
    ///
    /// When it cannot be opened, or is of a version this engine refuses.
    fn open(&self) -> Result<Connection, Self::Error>;

    /// A connection for its reads, which take no write lock.
    ///
    /// # Errors
    ///
    /// As [`Self::open`].
    fn open_read(&self) -> Result<Connection, Self::Error>;

    /// The error of a write asked once the writer stopped with its owner.
    fn stopped(&self, stopped: &ActorStopped) -> Self::Error;
}

/// The connection the writer or the reads keep, opened by their first call;
/// a call that fails lets it go.
type Kept = Option<Connection>;

/// A store's file as one engine opens it: its writer and the connection
/// its reads keep.
#[derive(Debug)]
pub(crate) struct KeptStore<F> {
    file: Arc<F>,
    writer: StateActor<Kept>,
    /// Taken by one read at a time, on a blocking thread, never across an
    /// `.await`.
    reader: Arc<Mutex<Kept>>,
}

impl<F: StoreFile> KeptStore<F> {
    /// `file`, its writer the actor `writer` of `owner` and its reads on
    /// `owner`'s blocking threads; neither opens it before its first call.
    pub(crate) fn of(file: F, writer: &'static str, owner: Arc<TaskOwner>) -> Self {
        let reader = Arc::new(Mutex::owned(None, owner.state_owner()));
        Self {
            file: Arc::new(file),
            writer: StateActor::of(writer, owner),
            reader,
        }
    }

    /// Exclusive access to the store's file descriptor before the store is
    /// shared or opened.
    pub(crate) fn file_mut(&mut self) -> Option<&mut F> {
        Arc::get_mut(&mut self.file)
    }

    /// Starts the writer actor now if it is not running, so later writes on a
    /// Shared path pay no actor start (ADR 0140).
    pub(crate) fn start(&self) {
        self.writer.start();
    }

    /// Queues `work` on the writer's connection without waiting for an answer
    /// or starting a task, passing its outcome to `done`: whether the writer's
    /// mailbox took it. While the file is not on disk and no connection is
    /// kept, `work` is skipped without creating the file.
    pub(crate) fn try_write<W, D>(&self, work: W, done: D) -> bool
    where
        W: FnOnce(&F, &Connection) -> Result<(), F::Error> + Send + 'static,
        D: FnOnce(Result<(), F::Error>) + Send + 'static,
    {
        let file = Arc::clone(&self.file);
        self.writer.try_run(move |kept| {
            if kept.is_none() && !file.exists() {
                return;
            }
            done(on(&*file, kept, F::open, work));
        })
    }

    /// Runs `work` on the reads' connection, on a blocking thread of the
    /// writer's owner, the connection opened now if none is kept, and
    /// answers what it returned; with a `missing` answer, that one while
    /// the file is not there, which is then not created.
    ///
    /// # Errors
    ///
    /// `work`'s, or the file's when it cannot be opened.
    pub(crate) async fn read<T, W>(&self, missing: Option<T>, work: W) -> Result<T, F::Error>
    where
        T: Send + 'static,
        W: FnOnce(&F, &Connection) -> Result<T, F::Error> + Send + 'static,
    {
        let (file, reader) = (Arc::clone(&self.file), Arc::clone(&self.reader));
        self.writer
            .blocking(move || read_kept(&*file, &reader, missing, work))
            .await
    }

    /// Reads on the caller's thread when a synchronous guard needs the
    /// answer before dispatch. Shares the ordinary reader and format check.
    pub(crate) fn read_for_guard<T>(
        &self,
        missing: T,
        work: impl FnOnce(&F, &Connection) -> Result<T, F::Error>,
    ) -> Result<T, F::Error> {
        read_kept(&*self.file, &self.reader, Some(missing), work)
    }

    /// Runs `work` on the writer's connection, the file opened, and
    /// created, now if it keeps none, and answers what it returned; with a
    /// `missing` answer, that one while the file is not there, which is
    /// then not created.
    ///
    /// # Errors
    ///
    /// `work`'s, the file's when it cannot be opened, and
    /// [`StoreFile::stopped`]'s once the writer stopped.
    pub(crate) async fn write<T, W>(&self, missing: Option<T>, work: W) -> Result<T, F::Error>
    where
        T: Send + 'static,
        W: FnOnce(&F, &Connection) -> Result<T, F::Error> + Send + 'static,
    {
        let file = Arc::clone(&self.file);
        let answer = self
            .writer
            .run(move |kept| match missing {
                Some(missing) if kept.is_none() && !file.exists() => Ok(missing),
                _ => on(&*file, kept, F::open, work),
            })
            .await;
        answer.map_err(|stopped| self.file.stopped(&stopped))?
    }
}

fn read_kept<F: StoreFile, T>(
    file: &F,
    reader: &Mutex<Kept>,
    missing: Option<T>,
    work: impl FnOnce(&F, &Connection) -> Result<T, F::Error>,
) -> Result<T, F::Error> {
    let mut kept = reader.lock();
    match missing {
        Some(missing) if kept.is_none() && !file.exists() => Ok(missing),
        _ => on(file, &mut kept, F::open_read, work),
    }
}

/// Runs `work` on the connection `kept` holds, opened with `open` now if it
/// holds none; a call that fails lets the connection go.
fn on<F: StoreFile, T>(
    file: &F,
    kept: &mut Kept,
    open: fn(&F) -> Result<Connection, F::Error>,
    work: impl FnOnce(&F, &Connection) -> Result<T, F::Error>,
) -> Result<T, F::Error> {
    let connection = match kept {
        Some(connection) => connection,
        None => kept.insert(open(file)?),
    };
    let answer = work(file, connection);
    if answer.is_err() {
        *kept = None;
    }
    answer
}
