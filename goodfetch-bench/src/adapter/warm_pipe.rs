//! Persistent NDJSON pipes. The controller must be able to enforce the same
//! deadline while a worker is blocked reading stdin or producing its reply.

use std::io::{self, BufReader, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use super::{
    AdapterError, WARM_PROTOCOL_VERSION, WarmMessageIn, WarmMessageOut,
    append_stderr_tail_to_detail, diagnostic_tail,
};
use crate::platform::BlockingWorker;

#[derive(Default)]
pub(super) struct PipeWorkers {
    reader: Option<BlockingWorker<()>>,
    writer: Option<BlockingWorker<io::Result<()>>>,
    stderr: Option<BlockingWorker<io::Result<String>>>,
}

pub(super) struct WarmChannel {
    commands: SyncSender<Command>,
    replies: Receiver<Reply>,
}

pub(super) enum Command {
    Run(Vec<u8>),
    Quit(Vec<u8>),
}

struct Reply {
    finished: Instant,
    line: Result<String, String>,
}

#[derive(Debug)]
pub(super) enum Failure {
    Timeout,
    Pipe(String),
}

/// One monotonic origin for the deadline, sampling and the full wall charge.
/// A completed write never starts another window.
#[derive(Clone, Copy)]
pub(super) struct ReplyWindow {
    started: Instant,
    timeout: Duration,
}

impl ReplyWindow {
    pub(super) fn new(started: Instant, timeout: Duration) -> Self {
        Self { started, timeout }
    }

    pub(super) fn elapsed_at(self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started)
    }

    fn complete(self, Reply { finished, line }: Reply) -> Result<(Duration, String), Failure> {
        let elapsed = self.elapsed_at(finished);
        if elapsed > self.timeout {
            return Err(Failure::Timeout);
        }
        // A pipe can close between jobs. Only a received frame can be an
        // unsolicited reply, even when both were observed before dispatch.
        let line = line.map_err(Failure::Pipe)?;
        if finished < self.started {
            return Err(Failure::Pipe(
                "warm adapter replied before the command was sent".to_owned(),
            ));
        }
        Ok((elapsed, line))
    }
}

impl PipeWorkers {
    /// Keep partially started workers on the session so it can wake them by
    /// terminating the child before joining, even if a later spawn fails.
    pub(super) fn attach(
        &mut self,
        name: &str,
        stdin: Option<impl Write + Send + 'static>,
        stdout: Option<impl Read + Send + 'static>,
        stderr: Option<impl Read + Send + 'static>,
    ) -> Result<WarmChannel, AdapterError> {
        let missing = |pipe| AdapterError::Protocol {
            competitor: name.to_owned(),
            detail: format!("warm adapter {pipe} pipe unavailable"),
        };
        let stderr = stderr.ok_or_else(|| missing("stderr"))?;
        let stdin = stdin.ok_or_else(|| missing("stdin"))?;
        let stdout = stdout.ok_or_else(|| missing("stdout"))?;
        let (commands, requests) = mpsc::sync_channel(1);
        // The controller has one outstanding request. Avoid retaining a
        // backlog of full-size frames if a worker emits unsolicited output.
        let (events, replies) = mpsc::sync_channel(1);
        self.stderr = Some(spawn(name, "stderr", move || diagnostic_tail(stderr))?);
        let output = events.clone();
        self.reader = Some(spawn(name, "stdout", move || read_lines(stdout, &output))?);
        self.writer = Some(spawn(name, "stdin", move || {
            write_commands(stdin, requests, &events)
        })?);
        Ok(WarmChannel { commands, replies })
    }

    pub(super) fn has_panicked(&self) -> bool {
        self.reader
            .as_ref()
            .is_some_and(BlockingWorker::has_panicked)
            || self
                .writer
                .as_ref()
                .is_some_and(BlockingWorker::has_panicked)
            || self
                .stderr
                .as_ref()
                .is_some_and(BlockingWorker::has_panicked)
    }

    /// Join all three before returning an error. A failing writer or reader
    /// must still leave the child's last diagnostic available to the caller.
    pub(super) fn join(&mut self) -> Result<String, AdapterError> {
        let (operation, writer) = match self.writer.take().map(BlockingWorker::join).transpose() {
            Ok(delivery) => ("writing warm quit to stdin", delivery.transpose()),
            Err(error) => ("joining warm stdin worker", Err(error)),
        };
        let reader = self.reader.take().map(BlockingWorker::join).transpose();
        let stderr = self
            .stderr
            .take()
            .map(|worker| worker.join().and_then(std::convert::identity))
            .transpose();
        let (tail, mut failure) = match stderr {
            Ok(tail) => (tail.unwrap_or_default(), None),
            Err(source) => (
                String::new(),
                Some(AdapterError::Io {
                    context: "draining warm stderr".into(),
                    source,
                }),
            ),
        };
        for (context, result) in [(operation, writer), ("joining warm stdout worker", reader)] {
            if let Err(source) = result {
                let error = AdapterError::Io {
                    context: append_stderr_tail_to_detail(context.into(), &tail),
                    source,
                };
                failure = Some(error.with_cleanup(failure, None));
            }
        }
        failure.map_or(Ok(tail), Err)
    }
}

fn spawn<T: Send + 'static>(
    name: &str,
    pipe: &str,
    task: impl FnOnce() -> T + Send + 'static,
) -> Result<BlockingWorker<T>, AdapterError> {
    BlockingWorker::spawn(&format!("bench-warm-{pipe}-{name}"), task).map_err(|source| {
        AdapterError::Io {
            context: format!("spawning warm {pipe} worker"),
            source,
        }
    })
}

pub(super) fn encode(message: &WarmMessageIn) -> Result<Command, AdapterError> {
    let mut line = serde_json::to_vec(message).map_err(|source| AdapterError::Json {
        context: "serializing warm NDJSON request".to_owned(),
        source,
    })?;
    line.push(b'\n');
    Ok(match message {
        WarmMessageIn::Run { .. } => Command::Run(line),
        WarmMessageIn::Quit => Command::Quit(line),
    })
}

impl WarmChannel {
    pub(super) fn wait_for_ready(
        &self,
        workers: &PipeWorkers,
        window: ReplyWindow,
    ) -> Result<(), String> {
        let (_, line) = self
            .receive(workers, window, |_| {})
            .map_err(|error| match error {
                Failure::Timeout => format!(
                    "timed out after {}ms awaiting warm handshake",
                    window.timeout.as_millis()
                ),
                Failure::Pipe(detail) => detail,
            })?;
        match serde_json::from_str::<WarmMessageOut>(&line) {
            Ok(WarmMessageOut::Ready {
                protocol: WARM_PROTOCOL_VERSION,
                ..
            }) => Ok(()),
            Ok(other) => Err(format!(
                "expected `ready` handshake (protocol={WARM_PROTOCOL_VERSION}), got {other:?}"
            )),
            Err(error) => Err(format!("invalid warm handshake: {error}")),
        }
    }

    pub(super) fn send(&self, command: Command) -> Result<(), String> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                TrySendError::Disconnected(_) => "warm adapter stdin closed".to_owned(),
                TrySendError::Full(_) => "warm adapter command already queued".to_owned(),
            })
    }

    /// The reader timestamps the complete line before parsing or controller
    /// sampling. Always inspect the queue before declaring a deadline missed.
    pub(super) fn receive(
        &self,
        workers: &PipeWorkers,
        window: ReplyWindow,
        mut tick: impl FnMut(Duration),
    ) -> Result<(Duration, String), Failure> {
        loop {
            let remaining = window
                .timeout
                .saturating_sub(window.elapsed_at(Instant::now()));
            let interval = remaining.min(Duration::from_millis(15));
            let reply = self.replies.recv_timeout(interval);
            if workers.has_panicked() {
                return Err(Failure::Pipe("warm pipe worker panicked".into()));
            }
            match reply {
                Ok(reply) => return window.complete(reply),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Failure::Pipe("warm adapter output closed".to_owned()));
                }
                Err(RecvTimeoutError::Timeout) if interval == remaining => {
                    return Err(Failure::Timeout);
                }
                Err(RecvTimeoutError::Timeout) => tick(window.elapsed_at(Instant::now())),
            }
        }
    }
}

fn write_commands(
    mut stdin: impl Write,
    requests: Receiver<Command>,
    events: &SyncSender<Reply>,
) -> io::Result<()> {
    let mut write = |bytes: &[u8]| stdin.write_all(bytes).and_then(|()| stdin.flush());
    let mut delivery = Ok(());
    for command in requests {
        // A job has a waiting receiver. Quit has none, so the owner checks
        // its delivery when joining this worker after the bounded shutdown.
        let line = match command {
            Command::Run(line) => line,
            Command::Quit(line) => return delivery.and_then(|()| write(&line)),
        };
        // A Done can arrive before Run finishes flushing. Keep the first
        // failure for an already queued Quit without writing to a broken pipe.
        delivery = delivery.and_then(|()| write(&line));
        if let Err(error) = &delivery {
            let _ = events.send(Reply {
                finished: Instant::now(),
                line: Err(format!("warm stdin write error: {error}")),
            });
        }
    }
    Ok(())
}

fn read_lines(stdout: impl Read, events: &SyncSender<Reply>) {
    let mut reader = BufReader::new(stdout);
    loop {
        let read = super::read_warm_reply(&mut reader);
        let finished = Instant::now();
        let line = match read {
            Ok(line) if line.trim().is_empty() => continue,
            Ok(line) => Ok(line),
            Err(err) => Err(format!("warm stdout read error: {err}")),
        };
        let failed = line.is_err();
        if events.send(Reply { finished, line }).is_err() || failed {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::{AdapterError, Command, Failure, PipeWorkers, ReplyWindow, WarmMessageIn, encode};

    fn receive(window: ReplyWindow, reply: super::Reply) -> Result<(Duration, String), Failure> {
        let (commands, _) = mpsc::sync_channel(1);
        let (events, replies) = mpsc::sync_channel(1);
        let pipe = super::WarmChannel { commands, replies };
        events.send(reply).unwrap();
        pipe.receive(&PipeWorkers::default(), window, |_| {})
    }

    fn frame(finished: Instant) -> super::Reply {
        super::Reply {
            finished,
            line: Ok("done".to_owned()),
        }
    }

    #[test]
    fn warm_wall_time_includes_the_blocked_command_write() {
        let dispatch = Instant::now();
        let window = ReplyWindow::new(dispatch, Duration::from_secs(1));
        let write_completed = dispatch + Duration::from_millis(200);
        let reply = write_completed + Duration::from_millis(12);

        assert_eq!(
            receive(window, frame(reply)).unwrap().0,
            Duration::from_millis(212)
        );
    }

    #[test]
    fn warm_timeout_charges_the_full_blocked_write() {
        let dispatch = Instant::now();
        let window = ReplyWindow::new(dispatch, Duration::from_millis(50));
        let write_completed = dispatch + Duration::from_millis(55);

        assert_eq!(
            window.elapsed_at(write_completed),
            Duration::from_millis(55)
        );
        assert!(matches!(
            receive(window, frame(write_completed)),
            Err(Failure::Timeout)
        ));
    }

    #[test]
    fn a_warm_reply_completed_at_the_deadline_is_on_time() {
        let dispatch = Instant::now();
        let window = ReplyWindow::new(dispatch, Duration::from_millis(50));
        let reply = dispatch + Duration::from_millis(50);
        assert_eq!(
            receive(window, frame(reply)).unwrap().0,
            Duration::from_millis(50)
        );
    }

    #[test]
    fn a_reply_from_before_warm_dispatch_fails_the_pipe() {
        let reply = Instant::now();
        let dispatch = reply + Duration::from_millis(1);
        let window = ReplyWindow::new(dispatch, Duration::from_millis(50));
        assert!(matches!(
            receive(window, frame(reply)),
            Err(Failure::Pipe(_))
        ));
    }

    #[rstest::rstest]
    #[case::before_dispatch(0, false)]
    #[case::at_the_deadline(51, false)]
    #[case::late(52, true)]
    fn a_pipe_failure_cannot_be_mistaken_for_a_reply(
        #[case] finished_ms: u64,
        #[case] timed_out: bool,
    ) {
        let start = Instant::now();
        let dispatch = start + Duration::from_millis(1);
        let window = ReplyWindow::new(dispatch, Duration::from_millis(50));
        let error = receive(
            window,
            super::Reply {
                finished: start + Duration::from_millis(finished_ms),
                line: Err("warm stdout read error: EOF".into()),
            },
        )
        .unwrap_err();

        if timed_out {
            assert!(matches!(error, Failure::Timeout));
        } else {
            let Failure::Pipe(detail) = error else {
                panic!("expected the original pipe failure");
            };
            assert_eq!(detail, "warm stdout read error: EOF");
        }
    }

    struct CrashingPipe;

    impl io::Read for CrashingPipe {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("simulated pipe panic");
        }
    }

    struct RejectFlush {
        first: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    }

    impl io::Write for RejectFlush {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if let Some((entered, resume)) = self.first.take() {
                entered.send(()).unwrap();
                resume.recv().unwrap();
            }
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    #[rstest::rstest]
    #[case::quit_only(false)]
    #[case::quit_queued_during_a_failed_job_write(true)]
    fn shutdown_requires_the_queued_quit_to_flush(#[case] pending: bool) {
        let (entered, flushing) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let mut pipes = PipeWorkers::default();
        let channel = pipes
            .attach(
                "fixture",
                Some(RejectFlush {
                    first: Some((entered, resume)),
                }),
                Some(io::empty()),
                Some("final-stderr".as_bytes()),
            )
            .unwrap();
        if pending {
            // A reply can arrive while the writer is still flushing Run.
            channel.send(Command::Run(b"job\n".to_vec())).unwrap();
            flushing.recv().unwrap();
        }
        channel.send(encode(&WarmMessageIn::Quit).unwrap()).unwrap();
        drop(channel);
        release.send(()).unwrap();

        let result = pipes.join();

        assert!(matches!(
            result,
            Err(AdapterError::Io { context, source })
                if source.kind() == io::ErrorKind::BrokenPipe && context.contains("final-stderr")
        ));
    }

    #[test]
    fn a_stderr_worker_panic_fails_shutdown() {
        let mut pipes = PipeWorkers::default();
        let channel = pipes
            .attach(
                "fixture",
                Some(io::sink()),
                Some(io::empty()),
                Some(CrashingPipe),
            )
            .unwrap();
        drop(channel);
        assert!(matches!(
            pipes.join(),
            Err(AdapterError::Io { source, .. }) if source.kind() == io::ErrorKind::Other
        ));
    }

    #[test]
    fn a_reader_panic_interrupts_the_wait_and_preserves_stderr() {
        let mut pipes = PipeWorkers::default();
        let channel = pipes
            .attach(
                "fixture",
                Some(io::sink()),
                Some(CrashingPipe),
                Some("child-marker".as_bytes()),
            )
            .unwrap();
        // The writer is still listening. Only the owner's panic notification
        // can interrupt the wait while its reply sender is live.
        let window = ReplyWindow::new(Instant::now(), Duration::MAX);
        let reply = channel.receive(&pipes, window, |_| {});
        drop(channel);
        let result = pipes.join();
        assert!(matches!(reply, Err(Failure::Pipe(_))));
        assert!(matches!(
            result,
            Err(AdapterError::Io { context, source })
                if source.kind() == io::ErrorKind::Other && context.contains("child-marker")
        ));
    }
}
