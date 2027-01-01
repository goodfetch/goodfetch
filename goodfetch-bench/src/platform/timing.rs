//! Measure launch through exit independently of process-tree sampling.

use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

pub(super) struct ColdClock {
    started: Instant,
    pub(super) launch_unix_micros: Option<u64>,
    timeout: Duration,
    sample_interval: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Finish {
    Exited(Duration),
    TimedOut(Duration),
}

impl Finish {
    pub(super) fn elapsed(self) -> Duration {
        match self {
            Self::Exited(elapsed) | Self::TimedOut(elapsed) => elapsed,
        }
    }
}

impl ColdClock {
    pub(super) fn launch<T, E>(
        timeout: Duration,
        sample_interval: Duration,
        spawn: impl FnOnce() -> Result<T, E>,
    ) -> Result<(Self, T), E> {
        let sample_interval =
            sample_interval.clamp(Duration::from_millis(5), Duration::from_millis(250));
        let started = Instant::now();
        // Only the Proving ground observes the first request. Give it a
        // same-host origin while keeping exits and deadlines monotonic.
        let launch_unix_micros = crate::identity::unix_time_now()
            .and_then(|time| u64::try_from(time.as_micros()).ok())
            .filter(|&micros| micros != 0);
        let child = spawn()?;
        Ok((
            Self {
                started,
                launch_unix_micros,
                timeout,
                sample_interval,
            },
            child,
        ))
    }

    /// Keep the root wait independent from memory sampling. The owner pins
    /// the child or its native handle until this scope has joined the waiter.
    pub(super) fn observe<G>(
        self,
        guard: &mut G,
        wait: impl FnOnce() -> io::Result<()> + Send,
        mut sample: impl FnMut(&mut G, Duration, f64),
        signal_timeout: impl FnOnce(&mut G),
    ) -> io::Result<Finish> {
        let (sender, receiver) = mpsc::sync_channel(1);
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("workload-exit".into())
                .spawn_scoped(scope, move || {
                    let result = wait().map(|()| Instant::now());
                    let _ = sender.send(result);
                })?;
            let mut last_tick = Duration::ZERO;
            loop {
                let elapsed = self.started.elapsed();
                sample(
                    guard,
                    elapsed,
                    elapsed.saturating_sub(last_tick).as_secs_f64(),
                );
                last_tick = elapsed;
                if let Some(finish) = self.receive(&receiver)? {
                    if matches!(finish, Finish::TimedOut(_)) {
                        // Wake the blocking waiter before joining its thread.
                        signal_timeout(guard);
                    }
                    return Ok(finish);
                }
            }
        })
    }

    fn receive(&self, receiver: &Receiver<io::Result<Instant>>) -> io::Result<Option<Finish>> {
        let remaining = self.timeout.saturating_sub(self.started.elapsed());
        let interval = self.sample_interval.min(remaining);
        // Even a zero interval drains an exit already timestamped during a sample.
        match receiver.recv_timeout(interval) {
            Ok(result) => {
                let elapsed = result?
                    .checked_duration_since(self.started)
                    .ok_or_else(|| io::Error::other("exit timestamp predates workload launch"))?;
                Ok(Some(if elapsed <= self.timeout {
                    Finish::Exited(elapsed)
                } else {
                    Finish::TimedOut(elapsed)
                }))
            }
            Err(RecvTimeoutError::Timeout) if interval == remaining => {
                Ok(Some(Finish::TimedOut(self.started.elapsed())))
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                Err(io::Error::other("exit waiter disconnected"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_out_workload_is_signalled_before_waiter_join() {
        let (clock, ()) = ColdClock::launch(Duration::ZERO, Duration::from_millis(25), || {
            Ok::<_, io::Error>(())
        })
        .expect("launch");
        let (tx, rx) = mpsc::sync_channel(1);
        let mut signalled = false;
        let result = clock
            .observe(
                &mut signalled,
                move || {
                    rx.recv_timeout(Duration::from_secs(2))
                        .map_err(io::Error::other)
                },
                |_, _, _| {},
                move |flag| {
                    *flag = true;
                    tx.send(()).expect("signal the workload");
                },
            )
            .expect("monitor");
        assert!(signalled);
        assert!(matches!(result, Finish::TimedOut(_)));
    }

    #[test]
    fn measured_window_starts_before_process_launch() {
        let (clock, (launch_time, wall_time)) =
            ColdClock::launch(Duration::from_secs(1), Duration::from_millis(25), || {
                Ok::<_, io::Error>((Instant::now(), crate::identity::unix_time_now().unwrap()))
            })
            .expect("launch");
        assert!(clock.started <= launch_time);
        assert!(u128::from(clock.launch_unix_micros.unwrap()) <= wall_time.as_micros());
    }

    #[test]
    fn completed_exit_queued_during_sampling_wins_even_at_deadline() {
        let clock = ColdClock {
            launch_unix_micros: None,
            started: Instant::now()
                .checked_sub(Duration::from_secs(2))
                .expect("fixture clock"),
            timeout: Duration::from_secs(1),
            sample_interval: Duration::from_millis(250),
        };
        for elapsed in [Duration::from_millis(1), clock.timeout] {
            let (tx, rx) = mpsc::sync_channel(1);
            tx.send(Ok(clock.started + elapsed)).expect("queued exit");
            assert_eq!(
                clock.receive(&rx).expect("exit"),
                Some(Finish::Exited(elapsed))
            );
        }
    }

    #[test]
    fn queued_exit_after_cutoff_is_a_timeout_even_if_received_immediately() {
        let clock = ColdClock {
            launch_unix_micros: None,
            started: Instant::now(),
            timeout: Duration::from_secs(1),
            sample_interval: Duration::from_millis(25),
        };
        let late = clock.timeout + Duration::from_nanos(1);
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(Ok(clock.started + late)).expect("queued exit");
        assert_eq!(
            clock.receive(&rx).expect("late"),
            Some(Finish::TimedOut(late))
        );
    }

    #[test]
    fn waiter_errors_are_not_classified_as_workload_timeouts() {
        let clock = ColdClock {
            launch_unix_micros: None,
            started: Instant::now()
                .checked_sub(Duration::from_secs(2))
                .expect("fixture clock"),
            timeout: Duration::from_secs(1),
            sample_interval: Duration::from_millis(25),
        };
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(Err(io::Error::other("wait failure")))
            .expect("queued error");
        assert_eq!(
            clock.receive(&rx).expect_err("wait failure").to_string(),
            "wait failure"
        );
        drop(tx);
        assert!(clock.receive(&rx).is_err());
    }
}
