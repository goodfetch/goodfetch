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
    writer: Option<BlockingWorker<()>>,
    stderr: Option<BlockingWorker<io::Result<String>>>,
}

pub(super) struct WarmChannel {
    commands: SyncSender<Vec<u8>>,
    replies: Receiver<Reply>,
}

struct Reply {
    finished: Instant,
    line: Result<String, String>,
}

pub(super) enum Failure {
    Timeout,
    Pipe(String),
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
            write_commands(stdin, requests, &events);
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
        let writer = self.writer.take().map(BlockingWorker::join).transpose();
        let reader = self.reader.take().map(BlockingWorker::join).transpose();
        let stderr = self
            .stderr
            .take()
            .map(|worker| worker.join().and_then(std::convert::identity))
            .transpose()
            .map_err(|source| AdapterError::Io {
                context: "draining warm stderr".into(),
                source,
            })?
            .unwrap_or_default();
        for (pipe, result) in [("stdin", writer), ("stdout", reader)] {
            result.map_err(|source| AdapterError::Io {
                context: append_stderr_tail_to_detail(
                    format!("joining warm {pipe} worker"),
                    &stderr,
                ),
                source,
            })?;
        }
        Ok(stderr)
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

pub(super) fn encode(message: &WarmMessageIn) -> Result<Vec<u8>, AdapterError> {
    let mut line = serde_json::to_vec(message).map_err(|source| AdapterError::Json {
        context: "serializing warm NDJSON request".to_owned(),
        source,
    })?;
    line.push(b'\n');
    Ok(line)
}

impl WarmChannel {
    pub(super) fn wait_for_ready(
        &self,
        workers: &PipeWorkers,
        started: Instant,
        timeout: Duration,
    ) -> Result<(), String> {
        let (_, line) =
            self.receive(workers, started, timeout, |_| {})
                .map_err(|error| match error {
                    Failure::Timeout => format!(
                        "timed out after {}ms awaiting warm handshake",
                        timeout.as_millis()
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

    pub(super) fn send(&self, command: Vec<u8>) -> Result<(), Failure> {
        self.commands.try_send(command).map_err(|error| {
            Failure::Pipe(match error {
                TrySendError::Disconnected(_) => "warm adapter stdin closed".to_owned(),
                TrySendError::Full(_) => "warm adapter command already queued".to_owned(),
            })
        })
    }

    /// The reader timestamps the complete line before parsing or controller
    /// sampling. Always inspect the queue before declaring a deadline missed.
    pub(super) fn receive(
        &self,
        workers: &PipeWorkers,
        started: Instant,
        timeout: Duration,
        mut tick: impl FnMut(Instant),
    ) -> Result<(Instant, String), Failure> {
        loop {
            let remaining = timeout.saturating_sub(started.elapsed());
            let interval = remaining.min(Duration::from_millis(15));
            let reply = self.replies.recv_timeout(interval);
            if workers.has_panicked() {
                return Err(Failure::Pipe("warm pipe worker panicked".into()));
            }
            match reply {
                Ok(Reply { finished, line }) => {
                    let elapsed = finished.checked_duration_since(started).ok_or_else(|| {
                        Failure::Pipe("warm adapter replied before the command was sent".to_owned())
                    })?;
                    if elapsed > timeout {
                        return Err(Failure::Timeout);
                    }
                    return line.map(|line| (finished, line)).map_err(Failure::Pipe);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Failure::Pipe("warm adapter output closed".to_owned()));
                }
                Err(RecvTimeoutError::Timeout) if interval == remaining => {
                    return Err(Failure::Timeout);
                }
                Err(RecvTimeoutError::Timeout) => tick(Instant::now()),
            }
        }
    }
}

fn write_commands(mut stdin: impl Write, requests: Receiver<Vec<u8>>, events: &SyncSender<Reply>) {
    // One writer owns the pipe for the entire session, including quit.
    for command in requests {
        if let Err(error) = stdin.write_all(&command).and_then(|()| stdin.flush()) {
            let _ = events.send(Reply {
                finished: Instant::now(),
                line: Err(format!("warm stdin write error: {error}")),
            });
            break;
        }
    }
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
    use std::time::{Duration, Instant};

    use super::{AdapterError, Failure, PipeWorkers};

    struct CrashingPipe;

    impl io::Read for CrashingPipe {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("simulated pipe panic");
        }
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
        let reply = channel.receive(&pipes, Instant::now(), Duration::MAX, |_| {});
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
