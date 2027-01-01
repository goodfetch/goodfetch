//! Persistent NDJSON pipes. The controller must be able to enforce the same
//! deadline while a worker is blocked reading stdin or producing its reply.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{AdapterError, WARM_PROTOCOL_VERSION, WarmMessageIn, WarmMessageOut};

const STDERR_LIMIT: usize = 16 * 1024;

#[derive(Default)]
pub(super) struct PipeThreads {
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<String>>,
}

pub(super) struct WarmChannel {
    commands: Sender<Vec<u8>>,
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

impl PipeThreads {
    /// Keep partial thread handles on the session so its Drop guard still
    /// terminates the child and joins every started thread on setup failure.
    pub(super) fn attach(
        &mut self,
        child: &mut Child,
        name: &str,
    ) -> Result<WarmChannel, AdapterError> {
        let missing = |pipe| AdapterError::Protocol {
            competitor: name.to_owned(),
            detail: format!("warm adapter {pipe} pipe unavailable"),
        };
        let stderr = child.stderr.take().ok_or_else(|| missing("stderr"))?;
        let stdin = child.stdin.take().ok_or_else(|| missing("stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| missing("stdout"))?;
        let (commands, requests) = mpsc::channel();
        let (events, replies) = mpsc::sync_channel(64);
        self.stderr = Some(spawn(name, "stderr", move || stderr_tail(stderr))?);
        let output = events.clone();
        self.reader = Some(spawn(name, "stdout", move || read_lines(stdout, &output))?);
        self.writer = Some(spawn(name, "stdin", move || {
            write_commands(stdin, requests, &events);
        })?);
        Ok(WarmChannel { commands, replies })
    }

    pub(super) fn join(&mut self) -> String {
        for handle in [self.writer.take(), self.reader.take()]
            .into_iter()
            .flatten()
        {
            let _ = handle.join();
        }
        self.stderr
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }
}

fn spawn<T: Send + 'static>(
    name: &str,
    pipe: &str,
    task: impl FnOnce() -> T + Send + 'static,
) -> Result<JoinHandle<T>, AdapterError> {
    std::thread::Builder::new()
        .name(format!("bench-warm-{pipe}-{name}"))
        .spawn(task)
        .map_err(|source| AdapterError::Io {
            context: format!("spawning warm {pipe} thread"),
            source,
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
    pub(super) fn wait_for_ready(&self, started: Instant, timeout: Duration) -> Result<(), String> {
        let (_, line) = self
            .receive(started, timeout, |_| {})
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
        self.commands
            .send(command)
            .map_err(|_| Failure::Pipe("warm adapter stdin closed".to_owned()))
    }

    /// The reader timestamps the complete line before parsing or controller
    /// sampling. Always inspect the queue before declaring a deadline missed.
    pub(super) fn receive(
        &self,
        started: Instant,
        timeout: Duration,
        mut tick: impl FnMut(Instant),
    ) -> Result<(Instant, String), Failure> {
        loop {
            let remaining = timeout.saturating_sub(started.elapsed());
            let interval = remaining.min(Duration::from_millis(15));
            match self.replies.recv_timeout(interval) {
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

fn write_commands(mut stdin: ChildStdin, requests: Receiver<Vec<u8>>, events: &SyncSender<Reply>) {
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

fn read_lines(stdout: ChildStdout, events: &SyncSender<Reply>) {
    let mut reader = BufReader::new(stdout);
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line);
        let finished = Instant::now();
        let line = match read {
            Ok(0) => Err("warm adapter closed stdout before replying".to_owned()),
            Ok(_) if !line.ends_with('\n') => {
                Err("warm adapter returned an unterminated NDJSON line".to_owned())
            }
            Ok(_) if line.trim().is_empty() => continue,
            Ok(_) => Ok(line),
            Err(err) => Err(format!("warm stdout read error: {err}")),
        };
        let failed = line.is_err();
        if events.send(Reply { finished, line }).is_err() || failed {
            break;
        }
    }
}

fn stderr_tail(mut pipe: ChildStderr) -> String {
    let mut ring = VecDeque::new();
    let mut buf = [0_u8; 4096];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => push_bounded_tail(&mut ring, &buf[..n]),
        }
    }
    String::from_utf8_lossy(ring.make_contiguous())
        .trim()
        .to_owned()
}

fn push_bounded_tail(ring: &mut VecDeque<u8>, chunk: &[u8]) {
    if chunk.is_empty() {
        return;
    }
    if chunk.len() >= STDERR_LIMIT {
        ring.clear();
        let start = chunk.len() - STDERR_LIMIT;
        ring.extend(&chunk[start..]);
        return;
    }
    let excess = (ring.len() + chunk.len()).saturating_sub(STDERR_LIMIT);
    if excess > 0 {
        ring.drain(..excess);
    }
    ring.extend(chunk);
}
