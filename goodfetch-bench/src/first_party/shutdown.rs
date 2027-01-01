//! A complete RPC reply does not guarantee that the engine exited cleanly.
//! The driver waits for its own children before the outer containment check.

use std::io::Write as _;
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt as _;
use tokio::task::JoinSet;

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

pub(super) fn check_exit(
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

pub(super) async fn join(server: &mut LinkedServer, label: &str) -> Result<(), MicroError> {
    let detail = match server.join_next().await {
        Some(Ok(Ok(()))) => return Ok(()),
        Some(Ok(Err(error))) => error.to_string(),
        Some(Err(error)) => error.to_string(),
        None => "missing server task".to_owned(),
    };
    Err(MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: format!("linked engine failed to stop cleanly: {detail}"),
    })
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
        self.runtime.block_on(async {
            let sent = self
                .writer
                .shutdown()
                .await
                .map_err(|source| MicroError::Io {
                    context: "closing warm linked Foxhound input".to_owned(),
                    source,
                });
            drop(self.writer);
            let label = "warm linked Foxhound";
            if let Ok(ended) = tokio::time::timeout(GRACE, join(&mut self.server, label)).await {
                ended.and(sent)
            } else {
                self.server.shutdown().await;
                Err(timed_out(label))
            }
        })
    }
}

impl Session for PersistentAttachedFoxhound {
    fn close(mut self) -> Result<(), MicroError> {
        // ChildStdin::shutdown can leave the pipe open. The engine needs EOF
        // before it can finish and the driver can acknowledge quit.
        drop(self.writer);
        self.runtime.block_on(async {
            let label = "warm Attached Foxhound";
            let result = match tokio::time::timeout(GRACE, self.child.wait()).await {
                Ok(status) => check_exit(status, label),
                Err(_) => Err(timed_out(label)),
            };
            if result.is_err() && self.child.id().is_some() {
                let _ = self.child.kill().await;
                let _ = self.child.wait().await;
            }
            self.stderr_tasks.shutdown().await;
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
    async fn a_linked_server_failure_reaches_the_driver_after_the_final_reply() {
        let mut server = LinkedServer::new();
        server.spawn(async { Err(goodfetch_engine::AttachedFailure::Panicked) });
        let reply = Reply {
            value: "article",
            exit: join(&mut server, "linked test").await,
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
