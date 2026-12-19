//! A foreground Daemon (`daemon run`) started by a test, with its JSON stdout
//! log lines read on a background thread and graceful termination via
//! `Process::terminate()` / `Process::interrupt()` (ADRs 0049, 0062 and 0072).
#![expect(
    clippy::disallowed_methods,
    reason = "test helper spawning foreground Daemon processes and signalling them via Process::terminate()/interrupt()"
)]

use std::io::{BufRead as _, BufReader};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::cli::record_command_in;
use crate::env::TestEnv;
use crate::process::Process;
use crate::runtime_file::DaemonEndpoint;

/// How long a test waits for a line the foreground Daemon must log; a failure,
/// never a measure.
const LOG_DEADLINE: Duration = Duration::from_secs(60);

/// A foreground Daemon the test started, with its stdout's lines read on a
/// thread of their own. Once it exits, `daemon run` goes into the test's
/// command record with its exit code (ADR 0072).
pub struct Foreground {
    /// The test's folder, which holds its command record.
    folder: PathBuf,
    /// The child process handle.
    pub process: Process,
    lines: mpsc::Receiver<String>,
    /// Every line it wrote to stdout so far.
    pub logged: Vec<String>,
}

impl Foreground {
    /// Starts `executable daemon run` in `env`, with `variables` added to
    /// its environment.
    pub fn start(env: &TestEnv, executable: &str, variables: &[(&str, &str)]) -> Self {
        let mut command = env.process_command(executable);
        command
            .args(["daemon", "run"])
            .envs(variables.iter().copied());
        Self::spawned(env, &mut command)
    }

    /// Starts `command`, which runs `daemon run`, in `env`.
    pub fn spawned(env: &TestEnv, command: &mut std::process::Command) -> Self {
        let process = env
            .spawn(command.stderr(Stdio::null()))
            .expect("spawn foreground daemon");
        let stdout = process
            .child()
            .stdout
            .take()
            .expect("foreground daemon stdout is piped");
        let (sent, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if sent.send(line).is_err() {
                    return;
                }
            }
        });
        Self {
            folder: env.folder().to_owned(),
            process,
            lines,
            logged: Vec::new(),
        }
    }

    /// Its next line on stdout, which must be one JSON document.
    pub fn first_line(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(LOG_DEADLINE)
            .unwrap_or_else(|_| panic!("no line on its stdout: {:#?}", self.logged));
        self.logged.push(line.clone());
        serde_json::from_str(&line).expect("foreground daemon stdout line is valid JSON")
    }

    /// The fields of the first log record from here on whose message is
    /// `message`.
    pub fn record(&mut self, message: &str) -> Value {
        self.first_record("message", message)
    }

    /// The fields of a log record whose message is `message`, returning one
    /// already logged if present or waiting for it otherwise.
    pub fn logged_record(&mut self, message: &str) -> Value {
        for line in &self.logged {
            if let Ok(record) = serde_json::from_str::<Value>(line)
                && record["fields"]["message"] == json!(message)
            {
                return record["fields"].clone();
            }
        }
        self.record(message)
    }

    /// The fields of the first log record from here on whose field `name`
    /// is `value`.
    pub fn first_record(&mut self, name: &str, value: &str) -> Value {
        loop {
            let line = self
                .lines
                .recv_timeout(LOG_DEADLINE)
                .unwrap_or_else(|_| panic!("no `{name}` `{value}` in its log: {:#?}", self.logged));
            self.logged.push(line.clone());
            if let Ok(record) = serde_json::from_str::<Value>(&line)
                && record["fields"][name] == json!(value)
            {
                return record["fields"].clone();
            }
        }
    }

    /// The fields of the next refusal of a Connection it logs from here on,
    /// or `None` when it logs none within the deadline.
    pub fn refusal(&mut self) -> Option<Value> {
        while let Ok(line) = self.lines.recv_timeout(LOG_DEADLINE) {
            self.logged.push(line.clone());
            if let Ok(record) = serde_json::from_str::<Value>(&line)
                && record["target"] == json!("goodfetch::rpc::refusal")
            {
                return Some(record["fields"].clone());
            }
        }
        None
    }

    /// Where it serves, as it logged once it did.
    pub fn serving(&mut self) -> DaemonEndpoint {
        let serves = self.record("the foreground Daemon serves");
        DaemonEndpoint::Tcp(
            serves["endpoint"]
                .as_str()
                .expect("foreground Daemon endpoint is a string")
                .parse()
                .expect("foreground Daemon endpoint is a SocketAddr"),
        )
    }

    /// The one-time setup code logged once at startup by a fresh Exposed
    /// Daemon, if any.
    pub fn setup_code(&self) -> Option<String> {
        self.logged.iter().find_map(|line| {
            let record: Value = serde_json::from_str(line).ok()?;
            record["fields"]["setup_code"].as_str().map(str::to_owned)
        })
    }

    /// Sends a graceful termination signal (`terminate()` on Unix,
    /// `interrupt()` on Windows) and waits for it to exit, reading the rest of
    /// its log; whether it exited with 0.
    pub fn terminate(&mut self) -> bool {
        self.signal();
        self.exited()
    }

    /// Sends it `SIGTERM` on Unix, or `CTRL_BREAK_EVENT` to its process group
    /// on Windows.
    pub fn signal(&self) {
        #[cfg(unix)]
        {
            self.process
                .terminate()
                .expect("signal foreground daemon with SIGTERM");
        }
        #[cfg(windows)]
        {
            self.process
                .interrupt()
                .expect("signal foreground daemon with CTRL_BREAK_EVENT");
        }
    }

    /// Waits for it to exit, reading the rest of its log, and records
    /// `daemon run` with its exit code; whether it exited with 0.
    pub fn exited(&mut self) -> bool {
        let exited = self
            .process
            .child()
            .wait()
            .expect("wait for foreground Daemon exit");
        while let Ok(line) = self.lines.recv_timeout(LOG_DEADLINE) {
            self.logged.push(line);
        }
        record_command_in(&self.folder, &["daemon", "run"], exited.code())
            .expect("record daemon run command");
        exited.success()
    }
}
