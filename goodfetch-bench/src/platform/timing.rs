//! Measure launch through exit independently of process-tree sampling.

use std::io;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

use super::BlockingWorker;
use crate::types::HostError;

pub(super) struct ColdClock<P> {
    pub(super) launch_unix_micros: Option<u64>,
    window: sampling::Window,
    // Drop the sender before the worker. A failed launch or handle duplication
    // must release the worker even if observation never starts.
    process: SyncSender<P>,
    exited: Receiver<Instant>,
    worker: BlockingWorker<io::Result<()>>,
}

// A sampling panic unwinds through the worker before the caller's process
// guard. Wake the OS wait first, just as on a normal timeout.
struct SignalOnDrop<'a, G, F: FnOnce(&mut G)> {
    guard: &'a mut G,
    signal: Option<F>,
}

impl<G, F: FnOnce(&mut G)> Drop for SignalOnDrop<'_, G, F> {
    fn drop(&mut self) {
        if let Some(signal) = self.signal.take() {
            signal(self.guard);
        }
    }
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

impl<P: Send + 'static> ColdClock<P> {
    pub(super) fn launch<T>(
        timeout: Duration,
        sample_interval: Duration,
        wait: impl FnOnce(&P) -> io::Result<()> + Send + 'static,
        spawn: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<(Self, T), HostError> {
        let (process, root) = mpsc::sync_channel(1);
        let (sender, exited) = mpsc::sync_channel(1);
        let worker = BlockingWorker::spawn("workload-exit", move || {
            if let Ok(process) = root.recv() {
                wait(&process)?;
                let _ = sender.send(Instant::now());
            }
            Ok(())
        })
        .map_err(|source| HostError::Io {
            context: "starting workload exit waiter".to_owned(),
            source,
        })?;
        let window = sampling::Window::new(Instant::now(), timeout, sample_interval);
        // Only the Proving ground observes the first request. Give it a
        // same-host origin while keeping exits and deadlines monotonic.
        let launch_unix_micros = crate::identity::unix_time_now()
            .and_then(|time| u64::try_from(time.as_micros()).ok())
            .filter(|&micros| micros != 0);
        let clock = Self {
            launch_unix_micros,
            window,
            process,
            exited,
            worker,
        };
        Ok((clock, spawn()?))
    }

    /// Keep the root wait independent from memory sampling. The owner pins
    /// the child until the OS wait has completed, including on timeout.
    pub(super) fn observe<G>(
        self,
        guard: &mut G,
        process: P,
        mut sample: impl FnMut(&mut G, Duration, f64),
        signal: impl FnOnce(&mut G),
    ) -> io::Result<Finish> {
        self.process
            .send(process)
            .map_err(|_| io::Error::other("exit waiter disconnected before launch"))?;
        let mut active = SignalOnDrop {
            guard,
            signal: Some(signal),
        };
        let finish = self.window.observe(&self.exited, |elapsed, dt| {
            sample(active.guard, elapsed, dt);
        });
        if !matches!(finish, Ok(Finish::TimedOut(_))) {
            active.signal = None;
        }
        drop(active);
        // A failed wait is still an I/O failure when it completes during teardown.
        self.worker.join()??;
        finish
    }
}

mod sampling {
    use std::io;
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};

    use super::Finish;

    pub(super) struct Window {
        pub(super) started: Instant,
        timeout: Duration,
        sample_interval: Duration,
    }

    impl Window {
        pub(super) fn new(started: Instant, timeout: Duration, sample_interval: Duration) -> Self {
            Self {
                started,
                timeout,
                sample_interval: sample_interval
                    .clamp(Duration::from_millis(5), Duration::from_millis(250)),
            }
        }

        pub(super) fn observe(
            &self,
            receiver: &Receiver<Instant>,
            mut sample: impl FnMut(Duration, f64),
        ) -> io::Result<Finish> {
            let mut last_tick = Duration::ZERO;
            loop {
                let elapsed = self.started.elapsed();
                sample(elapsed, elapsed.saturating_sub(last_tick).as_secs_f64());
                last_tick = elapsed;
                if let Some(finish) = self.receive(receiver)? {
                    return Ok(finish);
                }
            }
        }

        fn receive(&self, receiver: &Receiver<Instant>) -> io::Result<Option<Finish>> {
            let remaining = self.timeout.saturating_sub(self.started.elapsed());
            let interval = self.sample_interval.min(remaining);
            // Even a zero interval drains an exit already timestamped during a sample.
            match receiver.recv_timeout(interval) {
                Ok(exited) => {
                    let elapsed = exited.checked_duration_since(self.started).ok_or_else(|| {
                        io::Error::other("exit timestamp predates workload launch")
                    })?;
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    const INTERVAL: Duration = Duration::from_millis(25);

    #[test]
    fn a_panicking_exit_waiter_returns_an_io_failure() {
        let (clock, ()) = ColdClock::launch(
            Duration::MAX,
            INTERVAL,
            |&()| panic!("exit waiter failed"),
            || Ok(()),
        )
        .expect("launch");
        let mut signalled = false;
        let error = clock
            .observe(&mut signalled, (), |_, _, _| {}, |flag| *flag = true)
            .expect_err("waiter panic");
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(!signalled);
    }

    #[test]
    fn a_wait_failure_during_timeout_teardown_reaches_the_caller() {
        let (signal, stopped) = mpsc::sync_channel(1);
        let (clock, ()) = ColdClock::launch(
            Duration::ZERO,
            INTERVAL,
            move |&()| {
                stopped.recv().map_err(io::Error::other)?;
                Err(io::ErrorKind::PermissionDenied.into())
            },
            || Ok(()),
        )
        .expect("launch");
        let error = clock
            .observe(
                &mut (),
                (),
                |&mut (), _, _| {},
                |&mut ()| signal.send(()).unwrap(),
            )
            .expect_err("failed wait");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn interrupted_sampling_wakes_the_waiter_before_unwinding() {
        let (signal, stopped) = mpsc::sync_channel(1);
        let (clock, ()) = ColdClock::launch(
            Duration::MAX,
            INTERVAL,
            move |&()| stopped.recv().map_err(io::Error::other),
            || Ok(()),
        )
        .expect("launch");
        let mut signalled = false;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            clock.observe(
                &mut signalled,
                (),
                |_, _, _| panic!("sample interrupted"),
                move |flag| {
                    *flag = true;
                    signal.send(()).expect("signal the workload");
                },
            )
        }));
        assert!(result.is_err());
        assert!(signalled);
    }

    #[test]
    fn timed_out_workload_is_signalled_before_waiter_join() {
        let (tx, rx) = mpsc::sync_channel(1);
        let (done, finished) = mpsc::sync_channel(1);
        let (clock, ()) = ColdClock::launch(
            Duration::ZERO,
            INTERVAL,
            move |&()| {
                rx.recv().map_err(io::Error::other)?;
                done.send(()).map_err(io::Error::other)
            },
            || Ok(()),
        )
        .expect("launch");
        let mut signalled = false;
        let result = clock
            .observe(
                &mut signalled,
                (),
                |_, _, _| {},
                move |flag| {
                    *flag = true;
                    tx.send(()).expect("signal the workload");
                },
            )
            .expect("monitor");
        assert!(signalled);
        finished.try_recv().expect("waiter finished before return");
        assert!(matches!(result, Finish::TimedOut(_)));
    }

    #[test]
    fn measured_window_starts_before_process_launch() {
        let (clock, (launch_time, wall_time)) = ColdClock::launch(
            Duration::from_secs(1),
            INTERVAL,
            |&()| Ok(()),
            || Ok((Instant::now(), crate::identity::unix_time_now().unwrap())),
        )
        .expect("launch");
        assert!(clock.window.started <= launch_time);
        assert!(u128::from(clock.launch_unix_micros.unwrap()) <= wall_time.as_micros());
    }

    #[rstest]
    #[case::before_deadline(Duration::from_millis(1), Finish::Exited(Duration::from_millis(1)))]
    #[case::at_deadline(Duration::from_secs(1), Finish::Exited(Duration::from_secs(1)))]
    fn completed_exit_queued_during_sampling_wins_even_at_deadline(
        #[case] exit: Duration,
        #[case] expected: Finish,
    ) {
        let started = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .expect("backdate the launch past the one-second timeout");
        let window = sampling::Window::new(started, Duration::from_secs(1), INTERVAL);
        let (tx, rx) = mpsc::sync_channel(1);
        let result = window.observe(&rx, |_, _| {
            tx.send(started + exit).expect("queued exit");
        });
        assert_eq!(result.expect("exit"), expected);
    }

    #[test]
    fn queued_exit_after_cutoff_is_a_timeout_even_if_received_immediately() {
        let started = Instant::now();
        let window = sampling::Window::new(started, Duration::from_secs(1), INTERVAL);
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(started + Duration::new(1, 1)).expect("queued exit");
        assert_eq!(
            window.observe(&rx, |_, _| {}).expect("late"),
            Finish::TimedOut(Duration::new(1, 1))
        );
    }

    #[test]
    fn waiter_errors_are_not_classified_as_workload_timeouts() {
        let (clock, ()) = ColdClock::launch(
            Duration::MAX,
            INTERVAL,
            |&()| Err(io::ErrorKind::PermissionDenied.into()),
            || Ok(()),
        )
        .expect("launch");
        let mut signalled = false;
        let error = clock
            .observe(&mut signalled, (), |_, _, _| {}, |flag| *flag = true)
            .expect_err("wait failure");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(!signalled);
    }

    #[test]
    fn a_disconnected_waiter_is_not_a_workload_timeout() {
        let window = sampling::Window::new(Instant::now(), Duration::ZERO, INTERVAL);
        let (tx, rx) = mpsc::sync_channel(1);
        drop(tx);
        let error = window.observe(&rx, |_, _| {}).expect_err("disconnected");
        assert_eq!(error.kind(), io::ErrorKind::Other);
    }
}
