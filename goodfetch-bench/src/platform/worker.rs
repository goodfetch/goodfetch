//! Dedicated workers for synchronous host operations. The controller must
//! close input channels and wake any blocked OS calls before joining.

use std::io;
use std::sync::mpsc;

use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};

/// One OS operation with an owned lifetime, including partial setup failures.
/// The current-thread runtime drives the owner's bookkeeping at join only.
#[must_use]
pub(crate) struct BlockingWorker<T> {
    owner: TaskOwner,
    runtime: Option<tokio::runtime::Runtime>,
    result: mpsc::Receiver<T>,
}

impl<T: Send + 'static> BlockingWorker<T> {
    pub(crate) fn spawn(name: &str, work: impl FnOnce() -> T + Send + 'static) -> io::Result<Self> {
        let runtime = goodfetch_runtime::current_thread().build()?;
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let (sender, result) = mpsc::sync_channel(1);
        let (post, mailbox) = tokio::sync::mpsc::channel(1);
        post.try_send(work)
            .map_err(|_| io::Error::other("host operation could not be queued"))?;
        drop(post);
        {
            let _context = runtime.enter();
            owner.actor(name, mailbox, move |batch| {
                for operation in batch {
                    let _ = sender.send(operation());
                }
            })?;
        }
        Ok(Self {
            owner,
            runtime: Some(runtime),
            result,
        })
    }

    /// The actor reports a panic on its own thread, before the owner joins.
    pub(crate) fn has_panicked(&self) -> bool {
        self.owner.has_panicked()
    }

    pub(crate) fn join(mut self) -> io::Result<T> {
        self.wait();
        if self.has_panicked() {
            return Err(io::Error::other("host worker panicked"));
        }
        self.result
            .try_recv()
            .map_err(|_| io::Error::other("host worker returned no result"))
    }
}

impl<T> BlockingWorker<T> {
    fn wait(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.block_on(self.owner.wait());
        }
    }
}

impl<T> Drop for BlockingWorker<T> {
    fn drop(&mut self) {
        self.wait();
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::mpsc;

    use super::BlockingWorker;

    #[test]
    fn joins_a_worker_and_delivers_its_result() {
        let (ready, active) = mpsc::sync_channel(0);
        let worker = BlockingWorker::spawn("host-operation", move || {
            ready.send(()).unwrap();
            std::thread::current().name().map(str::to_owned)
        })
        .unwrap();
        active.recv().unwrap();
        assert_eq!(worker.join().unwrap().as_deref(), Some("host-operation"));
    }

    #[test]
    fn worker_panic_is_an_io_failure() {
        let worker: BlockingWorker<()> = BlockingWorker::spawn("failed-worker", || {
            panic!("test worker failed");
        })
        .unwrap();
        assert_eq!(worker.join().unwrap_err().kind(), io::ErrorKind::Other);
    }

    #[test]
    fn setup_failure_waits_for_workers_already_started() {
        let (done, finished) = mpsc::sync_channel(1);
        let worker = BlockingWorker::spawn("host-operation", move || {
            done.send(()).unwrap();
        })
        .unwrap();
        drop(worker);
        finished.try_recv().expect("drained before returning");
    }
}
