//! A complete RPC reply does not guarantee that the engine exited cleanly.
//! The driver waits for its own children before the outer containment check.

use std::io::Write as _;
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt as _;
use tokio::process::Child;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{
    FoxhoundWarmRunner, MicroError, PersistentAttachedFoxhound, PersistentLinkedFoxhound,
    PersistentWarmHandledNode,
};

const GRACE: Duration = Duration::from_secs(2);

/// An RPC can finish before its worker reports a late failure. Keep the
/// complete reply until its owner has recorded both parts of the outcome.
#[must_use]
pub(super) struct Reply<T> {
    pub(super) value: T,
    pub(super) exit: Result<(), MicroError>,
}

impl<T> Reply<T> {
    pub(super) fn checked(self) -> Result<T, MicroError> {
        self.exit.map(|()| self.value)
    }

    pub(super) fn record(self, error: &mut Option<MicroError>) -> T {
        *error = self.exit.err();
        self.value
    }
}

pub(super) fn annotate(output: &mut super::AdapterTrialOutput, error: Option<MicroError>) {
    if let Some(error) = error {
        let detail = error.to_string();
        output.ok = false;
        crate::adapter::append_failed_reason(&mut output.error, &detail);
        crate::adapter::append_failed_reason(&mut output.teardown_error, &detail);
    }
}

fn check_exit(
    status: std::io::Result<std::process::ExitStatus>,
    label: &str,
) -> Result<(), MicroError> {
    let status = status.map_err(|source| MicroError::Io {
        context: format!("waiting for {label}"),
        source,
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("engine exited with {status}"),
        })
    }
}

pub(super) type LinkedServer = JoinSet<Result<(), goodfetch_engine::AttachedFailure>>;

/// All post-reply work shares the original trial deadline. At each step
/// reserve half the remaining time for reaping and returning the evidence.
#[derive(Clone, Copy)]
pub(super) struct Budget {
    pub(super) started: Instant,
    limit: Duration,
}

impl Budget {
    pub(super) fn new(started: Instant, timeout_ms: u64) -> Self {
        Self {
            started,
            limit: Duration::from_millis(timeout_ms),
        }
    }

    fn session_end() -> Self {
        Self {
            started: Instant::now(),
            limit: GRACE * 2,
        }
    }

    fn remaining(self) -> Duration {
        self.limit.saturating_sub(self.started.elapsed())
    }

    fn grace(self) -> Duration {
        GRACE.min(self.remaining() / 2)
    }

    pub(super) fn drive<F: Future>(self, runtime: tokio::runtime::Runtime, driver: F) -> F::Output {
        let result = runtime.block_on(driver);
        // Runtime drop otherwise waits indefinitely for blocking engine tasks.
        runtime.shutdown_timeout(self.grace());
        result
    }

    pub(super) async fn join(
        self,
        server: &mut LinkedServer,
        label: &str,
    ) -> Result<(), MicroError> {
        let detail = match timeout(self.grace(), server.join_next()).await {
            Ok(Some(Ok(Ok(())))) => return Ok(()),
            Ok(Some(Ok(Err(error)))) => error.to_string(),
            Ok(Some(Err(error))) => error.to_string(),
            Ok(None) => "missing server task".to_owned(),
            Err(_) => {
                let _ = timeout(self.grace(), server.shutdown()).await;
                return Err(timed_out(label));
            }
        };
        Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("linked engine failed to stop cleanly: {detail}"),
        })
    }

    pub(super) async fn terminate(self, child: &mut Child) {
        if child.id().is_some() {
            let _ = child.start_kill();
            let _ = timeout(self.grace(), child.wait()).await;
        }
    }

    pub(super) async fn wait(self, child: &mut Child, label: &str) -> Result<(), MicroError> {
        match timeout(self.grace(), child.wait()).await {
            Ok(status) => check_exit(status, label),
            Err(_) => {
                self.terminate(child).await;
                Err(timed_out(label))
            }
        }
    }

    /// The cold consumer signals delivery through a file. Wake immediately
    /// on exit. Only a complete reply starts the shorter shutdown grace.
    async fn wait_for_output(
        self,
        child: &mut Child,
        path: &std::path::Path,
        label: &str,
    ) -> Result<(), MicroError> {
        loop {
            let interval = self.remaining().min(Duration::from_millis(250));
            if interval.is_zero() {
                self.terminate(child).await;
                return Err(timed_out(label));
            }
            if let Ok(status) = timeout(interval, child.wait()).await {
                return check_exit(status, label);
            }
            if std::fs::read(path)
                .is_ok_and(|bytes| serde_json::from_slice::<serde::de::IgnoredAny>(&bytes).is_ok())
            {
                return self.wait(child, label).await;
            }
        }
    }

    pub(super) async fn stderr(self, tasks: &mut JoinSet<Vec<u8>>) -> Vec<u8> {
        if let Ok(Some(Ok(bytes))) = timeout(self.grace(), tasks.join_next()).await {
            bytes
        } else {
            tasks.abort_all();
            Vec::new()
        }
    }

    pub(super) fn handled(
        self,
        mut command: tokio::process::Command,
        output: &std::path::Path,
        label: &str,
    ) -> Result<(), MicroError> {
        // Only pipe and process supervision run here. The consumer owns its engine.
        self.drive(super::build_runtime(label, 1, 1)?, async {
            let mut child =
                command
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|source| MicroError::Io {
                        context: format!("spawning TypeScript handled program for {label}"),
                        source,
                    })?;
            let mut tasks = JoinSet::new();
            if let Some(stderr) = child.stderr.take() {
                tasks.spawn(super::read_bounded_tail(
                    stderr,
                    super::MAX_ATTACHED_STDERR_BYTES,
                ));
            }
            let result = self.wait_for_output(&mut child, output, label).await;
            if let Err(error) = result {
                let bytes = self.stderr(&mut tasks).await;
                let tail = String::from_utf8_lossy(&bytes);
                return Err(MicroError::WorkerFailed {
                    brick: label.to_owned(),
                    detail: format!("TypeScript handled program: {error}: {}", tail.trim()),
                });
            }
            Ok(())
        })
    }
}

fn timed_out(label: &str) -> MicroError {
    MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: "engine did not exit after shutdown".to_owned(),
    }
}

pub(super) trait Session {
    fn close(self) -> Result<(), MicroError>;
}

impl Session for PersistentLinkedFoxhound {
    fn close(mut self) -> Result<(), MicroError> {
        let label = "warm linked Foxhound";
        let budget = Budget::session_end();
        budget.drive(self.runtime, async {
            let sent = timeout(budget.grace(), self.writer.shutdown())
                .await
                .map_err(|_| timed_out(label))
                .and_then(|result| {
                    result.map_err(|source| MicroError::Io {
                        context: "closing warm linked Foxhound input".to_owned(),
                        source,
                    })
                });
            drop(self.writer);
            budget.join(&mut self.server, label).await.and(sent)
        })
    }
}

impl Session for PersistentAttachedFoxhound {
    fn close(mut self) -> Result<(), MicroError> {
        // ChildStdin::shutdown can leave the pipe open. The engine needs EOF
        // before it can finish and the driver can acknowledge quit.
        drop(self.writer);
        let budget = Budget::session_end();
        budget.drive(self.runtime, async {
            let result = budget.wait(&mut self.child, "warm Attached Foxhound").await;
            self.stderr_tasks.abort_all();
            result
        })
    }
}

impl Session for PersistentWarmHandledNode {
    fn close(mut self) -> Result<(), MicroError> {
        let label = "warm handled Node client";
        let sent = self
            .stdin
            .write_all(b"{\"type\":\"quit\"}\n")
            .and_then(|()| self.stdin.flush())
            .map_err(|source| MicroError::Io {
                context: format!("closing {label}"),
                source,
            });
        drop(self.stdin);
        let deadline = Instant::now() + GRACE;
        let error = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return check_exit(Ok(status), label).and(sent),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => break timed_out(label),
                Err(source) => {
                    break MicroError::Io {
                        context: format!("waiting for {label}"),
                        source,
                    };
                }
            }
        };
        let _ = self.child.kill();
        let _ = self.child.wait();
        Err(error)
    }
}

pub(super) fn retire(slot: &mut Option<impl Session>) -> Result<(), MicroError> {
    slot.take().map_or(Ok(()), Session::close)
}

impl FoxhoundWarmRunner {
    /// Finish all open engines and report any failure to honor shutdown.
    ///
    /// # Errors
    ///
    /// A failed exit, wait or quit invalidates the warm session.
    pub fn close(mut self) -> Result<(), MicroError> {
        self.close_all()
    }

    fn close_all(&mut self) -> Result<(), MicroError> {
        // Always reap every engine, including on an earlier shutdown error.
        retire(&mut self.attached)
            .and(retire(&mut self.linked))
            .and(retire(&mut self.handled))
    }
}

impl Drop for FoxhoundWarmRunner {
    fn drop(&mut self) {
        let _ = self.close_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_linked_server_stalled_after_delivery_is_cancelled() {
        let mut server = LinkedServer::new();
        server.spawn(std::future::pending());
        let exit = Budget::new(Instant::now(), 500)
            .join(&mut server, "stalled")
            .await;
        let mut failure = None;
        let reply = Reply { value: 17, exit };
        assert_eq!(reply.record(&mut failure), 17);
        let Some(MicroError::WorkerFailed { brick, detail }) = failure else {
            panic!("expected failed shutdown");
        };
        assert_eq!(brick, "stalled");
        assert!(detail.contains("shutdown"), "{detail}");
        assert!(server.is_empty());
    }

    #[tokio::test]
    async fn a_linked_server_failure_reaches_the_driver_after_the_final_reply() {
        let mut server = LinkedServer::new();
        server.spawn(async { Err(goodfetch_engine::AttachedFailure::Panicked) });
        let reply = Reply {
            value: "article",
            exit: Budget::session_end().join(&mut server, "linked test").await,
        };
        let mut failure = None;
        assert_eq!(reply.record(&mut failure), "article");
        let Some(MicroError::WorkerFailed { brick, detail }) = failure else {
            panic!("expected a failed server exit");
        };
        assert_eq!(brick, "linked test");
        assert!(detail.contains("panic"), "{detail}");
        assert!(server.is_empty());
    }
}
