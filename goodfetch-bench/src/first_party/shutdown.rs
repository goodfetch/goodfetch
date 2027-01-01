//! A complete RPC reply does not guarantee that the engine exited cleanly.
//! The driver waits for its own children before the outer containment check.

use std::collections::VecDeque;
use std::io::Write as _;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Child;
use tokio::task::JoinSet;
use tokio::time::{timeout, timeout_at};

use crate::adapter::WARM_QUIT_GRACE;

use super::{
    FoxhoundWarmRunner, MicroError, PersistentAttachedFoxhound, PersistentLinkedFoxhound,
    PersistentWarmHandledNode,
};

const GRACE: Duration = Duration::from_secs(2);

/// A matching RPC rejection is a reply, too. Record the independent
/// shutdown outcome before propagating either kind of job result.
#[must_use]
pub(super) struct Reply<T> {
    pub(super) result: Result<T, MicroError>,
    pub(super) exit: Result<(), MicroError>,
}

impl<T> Reply<T> {
    pub(super) fn record(self, error: &mut Option<MicroError>) -> Result<T, MicroError> {
        *error = self.exit.err();
        self.result
    }
}

pub(super) fn interrupted(error: &MicroError) -> bool {
    matches!(error, MicroError::Io { .. } | MicroError::Json { .. })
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

/// Poll the reader as part of the owning operation. There is no separate
/// task to leak if opening, driving or closing the worker fails.
pub(super) struct StderrTail {
    stream: tokio::process::ChildStderr,
    bytes: VecDeque<u8>,
}

impl StderrTail {
    pub(super) fn new(stream: tokio::process::ChildStderr) -> Self {
        Self {
            stream,
            bytes: VecDeque::new(),
        }
    }

    async fn drain(&mut self) {
        const LIMIT: usize = 4096;
        let mut buf = [0; 1024];
        while let Ok(n) = self.stream.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let overflow = (self.bytes.len() + n).saturating_sub(LIMIT);
            self.bytes.drain(..overflow);
            self.bytes.extend(&buf[..n]);
        }
    }

    pub(super) async fn during<F: Future>(&mut self, work: F) -> F::Output {
        tokio::pin!(work);
        tokio::select! {
            biased;
            result = &mut work => result,
            () = self.drain() => work.await,
        }
    }

    pub(super) async fn finish(mut self, budget: Budget) -> Vec<u8> {
        let _ = budget.settle(self.drain()).await;
        self.bytes.into()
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
            started: tokio::time::Instant::now().into_std(),
            limit: WARM_QUIT_GRACE,
        }
    }

    pub(super) fn remaining(self) -> Duration {
        // Deduct work on the same clock that drives the shutdown timers.
        let elapsed = tokio::time::Instant::from_std(self.started).elapsed();
        self.limit.saturating_sub(elapsed)
    }

    fn grace(self) -> Duration {
        GRACE.min(self.remaining() / 2)
    }

    // The exit notification can beat the last pipe read. Bound the drain
    // even when an inherited writer prevents EOF. Never renew a job budget.
    pub(super) async fn settle<F: Future>(self, read: F) -> Option<F::Output> {
        let window = self.grace().min(Duration::from_millis(80));
        timeout(window, read).await.ok()
    }

    fn session_deadline(self) -> tokio::time::Instant {
        tokio::time::Instant::from_std(self.started + self.limit)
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
        self.join_until(server, label, self.exit_deadline()).await
    }

    async fn join_until(
        self,
        server: &mut LinkedServer,
        label: &str,
        deadline: tokio::time::Instant,
    ) -> Result<(), MicroError> {
        let detail = match timeout_at(deadline, server.join_next()).await {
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

    pub(super) fn exit_deadline(self) -> tokio::time::Instant {
        tokio::time::Instant::now() + self.grace()
    }

    pub(super) async fn wait(self, child: &mut Child, label: &str) -> Result<(), MicroError> {
        self.wait_until(child, label, self.exit_deadline()).await
    }

    pub(super) async fn wait_until(
        self,
        child: &mut Child,
        label: &str,
        deadline: tokio::time::Instant,
    ) -> Result<(), MicroError> {
        if let Ok(status) = timeout_at(deadline, child.wait()).await {
            check_exit(status, label)
        } else {
            self.terminate(child).await;
            Err(timed_out(label))
        }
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
            let deadline = budget.session_deadline();
            let sent = timeout_at(deadline, self.writer.shutdown())
                .await
                .map_err(|_| timed_out(label))
                .and_then(|result| {
                    result.map_err(|source| MicroError::Io {
                        context: "closing warm linked Foxhound input".to_owned(),
                        source,
                    })
                });
            drop(self.writer);
            budget
                .join_until(&mut self.server, label, deadline)
                .await
                .and(sent)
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
            let label = "warm Attached Foxhound";
            let wait = budget.wait_until(&mut self.child, label, budget.session_deadline());
            if let Err(error) = self.stderr.during(wait).await {
                let bytes = self.stderr.finish(budget).await;
                return Err(super::append_attached_stderr(
                    error,
                    label,
                    String::from_utf8_lossy(&bytes).trim(),
                ));
            }
            Ok(())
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
        let deadline = Instant::now() + WARM_QUIT_GRACE;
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
    use goodfetch_engine::AttachedFailure;
    use serde_json::json;

    use super::*;
    use crate::first_party::{
        FoxhoundCrawlDrainMode, FoxhoundCrawlOutcome, FoxhoundTrial, foxhound_rpc,
    };

    #[derive(Debug, PartialEq, Eq)]
    enum LinkedExit {
        Clean,
        Failed,
        TimedOut,
    }

    async fn refused_finish() -> Result<FoxhoundCrawlOutcome, MicroError> {
        // hello and crawl.start succeed. An unrelated success must not
        // mask the following run.finish rejection on the same connection.
        let replies = br#"{"jsonrpc":"2.0","id":1,"result":{}}
{"jsonrpc":"2.0","id":2,"result":{}}
{"jsonrpc":"2.0","id":77,"result":{"lifecycle":"finished"}}
{"jsonrpc":"2.0","id":3,"error":{"code":-32005,"message":"The call's deadline passed before the Run finished.","data":{"code":"deadline_exceeded","retryable":true}}}
"#;
        let mut requests = Vec::new();
        let result = foxhound_rpc::cold(
            replies.as_slice(),
            &mut requests,
            "http://realistic.localhost:8080/sites/5/1",
            &json!({}),
            FoxhoundCrawlDrainMode::RawOutcomes,
            &mut FoxhoundTrial::start("raw", 500),
            "linked test",
        )
        .await;
        let requests = str::from_utf8(&requests).unwrap();
        let last = requests.lines().next_back().unwrap();
        let request: serde_json::Value = serde_json::from_str(last).unwrap();
        assert_eq!(request["id"], 3);
        assert_eq!(request["method"], "run.finish");
        result
    }

    #[rstest::rstest]
    #[case::before(199, Ok(()), LinkedExit::Clean)]
    #[case::at(200, Ok(()), LinkedExit::Clean)]
    #[case::after(201, Ok(()), LinkedExit::TimedOut)]
    #[case::failed_before(199, Err(AttachedFailure::Panicked), LinkedExit::Failed)]
    #[case::failed_at(200, Err(AttachedFailure::Panicked), LinkedExit::Failed)]
    #[case::failed_after(201, Err(AttachedFailure::Panicked), LinkedExit::TimedOut)]
    #[tokio::test(start_paused = true)]
    async fn a_linked_exit_shares_the_remaining_job_time(
        #[case] exit_ms: u64,
        #[case] outcome: Result<(), AttachedFailure>,
        #[case] expected_exit: LinkedExit,
    ) {
        let start = tokio::time::Instant::now();
        let budget = Budget::new(start.into_std(), 500);
        // Spend 100 ms on delivery. Half of the remaining 400 ms is for exit.
        tokio::time::advance(Duration::from_millis(100)).await;

        let mut server = LinkedServer::new();
        let (release, wait) = tokio::sync::oneshot::channel();
        let (finished, done) = tokio::sync::oneshot::channel();
        server.spawn(async move {
            wait.await.unwrap();
            finished.send(()).unwrap();
            outcome
        });
        let result = refused_finish().await;
        let exit = {
            let exit = budget.join(&mut server, "linked test");
            tokio::pin!(exit);
            assert!(futures_util::poll!(&mut exit).is_pending());
            if exit_ms <= 200 {
                tokio::time::advance(Duration::from_millis(exit_ms)).await;
                // At equality, make the completed task observable before
                // polling the expired timer on this single-thread runtime.
                release.send(()).unwrap();
                done.await.unwrap();
                exit.await
            } else {
                // Leave the task pending through expiry. A later exit must
                // find it cancelled and already reaped.
                let timeout = exit.await;
                assert_eq!(start.elapsed(), Duration::from_millis(300));
                tokio::time::advance(Duration::from_millis(exit_ms - 200)).await;
                assert!(release.send(()).is_err());
                assert!(done.await.is_err());
                timeout
            }
        };
        assert_eq!(start.elapsed(), Duration::from_millis(100 + exit_ms));
        assert!(server.is_empty());
        assert_refusal_and_exit(Reply { result, exit }, expected_exit).await;
    }

    fn worker_detail<'a>(error: &'a MicroError, label: &str) -> &'a str {
        let MicroError::WorkerFailed { brick, detail } = error else {
            panic!("expected a worker failure, got {error:?}");
        };
        assert_eq!(brick, label);
        assert!(!detail.is_empty());
        detail
    }

    fn record_with_exit<T>(
        reply: Reply<T>,
        label: &str,
    ) -> (Result<T, MicroError>, Option<String>) {
        let exit = reply
            .exit
            .as_ref()
            .err()
            .map(|error| worker_detail(error, label).to_owned());
        let mut failure = None;
        let result = reply.record(&mut failure);
        assert_eq!(
            failure.as_ref().map(|error| worker_detail(error, label)),
            exit.as_deref()
        );
        (result, exit)
    }

    async fn assert_refusal_and_exit(reply: Reply<FoxhoundCrawlOutcome>, expected: LinkedExit) {
        // A timeout and a failed join both report WorkerFailed. Observe the
        // same worker stalling separately, outside the measured job budget.
        let timeout = stalled_exit("linked test").await.unwrap_err();
        let timeout = worker_detail(&timeout, "linked test");
        let refusal = worker_detail(reply.result.as_ref().err().unwrap(), "linked test").to_owned();
        let (result, exit) = record_with_exit(reply, "linked test");
        assert_eq!(
            worker_detail(&result.err().unwrap(), "linked test"),
            refusal
        );
        assert_ne!(exit.as_deref(), Some(refusal.as_str()));
        let observed = match exit {
            None => LinkedExit::Clean,
            Some(detail) if detail == timeout => LinkedExit::TimedOut,
            Some(_) => LinkedExit::Failed,
        };
        assert_eq!(observed, expected);
    }

    async fn stalled_exit(label: &str) -> Result<(), MicroError> {
        let mut server = LinkedServer::new();
        server.spawn(std::future::pending());
        let start = tokio::time::Instant::now();
        let exit = Budget::new(start.into_std(), 500)
            .join(&mut server, label)
            .await;
        assert_eq!(start.elapsed(), Duration::from_millis(250));
        assert!(server.is_empty());
        exit
    }

    #[tokio::test(start_paused = true)]
    async fn a_linked_server_stalled_after_delivery_is_cancelled() {
        let reply = Reply {
            result: Ok(17),
            exit: stalled_exit("stalled").await,
        };
        let (result, exit) = record_with_exit(reply, "stalled");
        assert_eq!(result.unwrap(), 17);
        assert!(exit.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_linked_rejection_and_failed_join_preserve_both_causes() {
        let mut server = LinkedServer::new();
        server.spawn(async { Err(AttachedFailure::Panicked) });
        let result = refused_finish().await;
        let exit = Budget::new(tokio::time::Instant::now().into_std(), 500)
            .join(&mut server, "linked test")
            .await;
        assert_refusal_and_exit(Reply { result, exit }, LinkedExit::Failed).await;
        assert!(server.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_linked_server_failure_reaches_the_driver_after_the_final_reply() {
        let timeout = stalled_exit("linked test").await.unwrap_err();
        let mut server = LinkedServer::new();
        server.spawn(async { Err(AttachedFailure::Panicked) });
        let start = tokio::time::Instant::now();
        let reply = Reply {
            result: Ok("article"),
            exit: Budget::new(start.into_std(), 500)
                .join(&mut server, "linked test")
                .await,
        };
        let (result, exit) = record_with_exit(reply, "linked test");
        assert_eq!(result.unwrap(), "article");
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_ne!(exit.unwrap(), worker_detail(&timeout, "linked test"));
        assert!(server.is_empty());
    }
}
