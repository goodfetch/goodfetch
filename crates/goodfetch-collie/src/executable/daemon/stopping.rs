//! Stopping the Daemon of the major. A request can end in a reply or
//! a lost Connection. Both leave the Client waiting for the same serving
//! lock, and a handover can require another request.

use std::time::Duration;

use goodfetch_engine::daemon::files::ExistingLock;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::daemon::{DaemonRuntimeFile, DaemonStopping, DaemonToken};
use tokio::runtime::Runtime;

use super::{ATTEMPTS, DaemonTarget, Failure, Machine, STOPPING, unavailable};

/// How often `Machine::stop` re-probes the serving lock while waiting for
/// the Daemon it asked to stop to release it or hand over.
const STOP_POLL: Duration = Duration::from_millis(10);

/// A stop runs on the Machine's Clock, using the same runtime across
/// handovers. Only a wait for a serving lock has a deadline.
pub(in crate::executable) struct Stop<'a> {
    waiting: &'a Runtime,
    phase: Phase,
}

enum Phase {
    Request,
    Waiting {
        daemon: StoppedDaemon,
        reply: Option<DaemonStopping>,
    },
}

impl<'a> Stop<'a> {
    /// Ask the running Daemon to stop once the command is ready.
    pub(in crate::executable) fn request(waiting: &'a Runtime) -> Self {
        Self {
            waiting,
            phase: Phase::Request,
        }
    }

    /// The Connection has closed. A lost reply leaves acceptance unknown,
    /// but the Daemon may already be stopping or handing over.
    pub(super) fn after_response(
        waiting: &'a Runtime,
        daemon: StoppedDaemon,
        response: Result<DaemonStopping, Failure>,
    ) -> Result<Self, Failure> {
        let reply = match response {
            Ok(reply) => Some(reply),
            Err(failure) if failure.is_connection_lost() => None,
            Err(failure) => return Err(failure),
        };
        Ok(Self {
            waiting,
            phase: Phase::Waiting { daemon, reply },
        })
    }
}

impl Machine<'_> {
    /// Waits at most [`STOPPING`] for each Daemon asked to stop to release
    /// its serving lock. Returns the last reply, if any. The `hello` and
    /// `daemon.stop` requests and the wait for the start lock of a Daemon
    /// handing over have no deadline, so a suspended Daemon still holds
    /// its Client.
    pub(in crate::executable) fn stop(
        &self,
        mut stop: Stop<'_>,
    ) -> Result<Option<DaemonStopping>, Failure> {
        let mut last_stopping = None;
        let mut attempts = 0;
        while attempts < ATTEMPTS {
            let check_handover = match stop.phase {
                Phase::Request => {
                    if let Some(connected) = self.connect(false, Product::Collie)? {
                        stop = connected.request_stop(stop.waiting)?;
                        continue;
                    }
                    // A Daemon starting or handing over can hold the start
                    // lock without a published runtime file.
                    true
                }
                Phase::Waiting { daemon, reply } => {
                    let wait =
                        self.wait_for_stopped_daemon(stop.waiting, &daemon, reply.is_some())?;
                    last_stopping = reply.or(last_stopping);
                    matches!(wait, StopWait::Released)
                }
            };
            // A handover drops the serving lock before starting the new
            // Daemon under the start lock. If the replacement has already
            // published, retry directly without taking either lock.
            if check_handover && !self.wait_for_handover_replacement()? {
                return Ok(last_stopping);
            }
            attempts += 1;
            stop.phase = Phase::Request;
        }
        Err(Failure::Unavailable(format!(
            "the Daemon of major {} went away {ATTEMPTS} times while stopping it",
            self.major()
        )))
    }

    /// Waits, at most [`STOPPING`], for `stopped` to release its serving
    /// lock without blocking unconditionally on a fast-handover
    /// replacement's serving lock. Once that deadline passes with the lock
    /// still held, it fails as [`Failure::StopTimedOut`], `accepted` telling
    /// whether `stopped` answered the stop. The deadline and each wait
    /// between two looks are the Machine's Clock's, on `runtime`, the
    /// runtime that Clock runs on.
    fn wait_for_stopped_daemon(
        &self,
        runtime: &Runtime,
        stopped: &StoppedDaemon,
        accepted: bool,
    ) -> Result<StopWait, Failure> {
        let files = self.files();
        // The Clock reads the time of the runtime it waits on.
        let _on_runtime = runtime.enter();
        let deadline = self.clock.now() + STOPPING;
        loop {
            match files
                .try_existing_serving_lock()
                .map_err(unavailable("the Daemon's serving lock cannot be probed"))?
            {
                ExistingLock::Missing => return Ok(StopWait::Released),
                ExistingLock::Acquired(lock) => {
                    drop(lock);
                    return Ok(StopWait::Released);
                }
                ExistingLock::Held => {
                    let current = self.running_file()?;
                    if current
                        .as_ref()
                        .is_some_and(|current| !stopped.matches(current))
                    {
                        return Ok(StopWait::Replaced);
                    }
                    let now = self.clock.now();
                    if now >= deadline {
                        return Err(Failure::StopTimedOut {
                            major: self.major(),
                            accepted,
                            pid: current.map(|current| current.pid),
                        });
                    }
                    runtime.block_on(self.clock.sleep_until(deadline.min(now + STOP_POLL)));
                }
            }
        }
    }

    /// Waits for any in-flight start or handover holding an existing
    /// `start_lock` to finish (without creating `daemon-start.lock`), then
    /// reports whether a Daemon is now running.
    ///
    /// Never holds `start_lock` across `connect()`, RPC, or `serving_lock()`
    /// because `begin_handover()` takes `start_lock` while holding
    /// `serving_lock`.
    fn wait_for_handover_replacement(&self) -> Result<bool, Failure> {
        let start = self
            .files()
            .existing_start_lock()
            .map_err(unavailable("the Daemon's start lock cannot be taken"))?;
        let running = self.running()?;
        drop(start);
        Ok(running.is_some())
    }
}

/// Identity of the Daemon instance `Machine::stop` just asked to stop.
pub(super) struct StoppedDaemon {
    pub(super) target: DaemonTarget,
    pub(super) token: DaemonToken,
    pub(super) pid: Option<u32>,
}

impl StoppedDaemon {
    /// Whether `current` names the same Daemon instance.
    fn matches(&self, current: &DaemonRuntimeFile) -> bool {
        self.pid == Some(current.pid)
            && self.token == current.token
            && self.target.plain_endpoint() == Some(&current.endpoint)
    }
}

/// Outcome of waiting for the Daemon `Machine::stop` just asked to stop.
enum StopWait {
    /// The stopped Daemon released its serving lock (or no lock file exists).
    Released,
    /// A different Daemon already holds the serving lock and published its
    /// runtime file after a fast handover.
    Replaced,
}
