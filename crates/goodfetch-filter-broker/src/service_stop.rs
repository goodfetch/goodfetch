//! Lock-synchronized Windows service stop coordination and main-loop error
//! reporting without detached polling threads (ADR 0033).

use std::sync::Arc;

use crate::broker::EventLogSink;
use crate::events::BrokerEvent;
use crate::sync::{AtomicBool, Mutex, Ordering};

/// Win32 `ERROR_SERVICE_SPECIFIC_ERROR` reported to SCM when the broker's main
/// pipe loop fails fatally.
pub const SERVICE_SPECIFIC_ERROR_CODE: u32 = 1066;

/// Coordinates asynchronous SCM stop signals (`service_ctrl_handler`) with the
/// active named-pipe loop's `Arc<AtomicBool>` without spawning a polling
/// thread.
pub struct ServiceStopCoordinator {
    stop_requested: AtomicBool,
    active_flag: Mutex<Option<Arc<AtomicBool>>>,
}

impl ServiceStopCoordinator {
    /// Creates an idle stop coordinator.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            stop_requested: AtomicBool::new(false),
            active_flag: Mutex::new(None),
        }
    }

    /// Registers a fresh active stop flag for one service run, inheriting any
    /// stop request that arrived before the run started.
    #[must_use]
    pub fn begin_run(&self) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        if let Some(mut slot) = self.active_flag.lock_if_live() {
            if self.stop_requested.load(Ordering::Acquire) {
                flag.store(true, Ordering::Release);
            }
            *slot = Some(Arc::clone(&flag));
        } else if self.stop_requested.load(Ordering::Acquire) {
            flag.store(true, Ordering::Release);
        }
        flag
    }

    /// Signals stop to both the pending latch and any currently active service
    /// run immediately.
    pub fn request_stop(&self) {
        if let Some(slot) = self.active_flag.lock_if_live() {
            self.stop_requested.store(true, Ordering::Release);
            if let Some(flag) = slot.as_ref() {
                flag.store(true, Ordering::Release);
            }
        } else {
            self.stop_requested.store(true, Ordering::Release);
        }
    }

    /// Clears the active run's stop handle and resets the pending latch after
    /// the service loop exits.
    pub fn end_run(&self) {
        if let Some(mut slot) = self.active_flag.lock_if_live() {
            *slot = None;
            self.stop_requested.store(false, Ordering::Release);
        } else {
            self.stop_requested.store(false, Ordering::Release);
        }
    }
}

impl Default for ServiceStopCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

/// Exit status pair `(dwWin32ExitCode, dwServiceSpecificExitCode)` reported to
/// the Windows Service Control Manager on `SERVICE_STOPPED`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceExitStatus {
    /// Win32 error code (`0` on clean stop, `ERROR_SERVICE_SPECIFIC_ERROR` on
    /// fatal pipe-loop failure).
    pub win32_exit_code: u32,
    /// Service-specific exit code (`0` on clean stop, `1` on fatal failure).
    pub service_specific_exit_code: u32,
}

impl ServiceExitStatus {
    /// Clean shutdown with no error.
    pub const OK: Self = Self {
        win32_exit_code: 0,
        service_specific_exit_code: 0,
    };

    /// Fatal broker pipe-loop failure.
    pub const FAILED: Self = Self {
        win32_exit_code: SERVICE_SPECIFIC_ERROR_CODE,
        service_specific_exit_code: 1,
    };
}

/// Runs `serve` with a stop flag managed by `coordinator`, always detaching the
/// flag on exit, logging any fatal error to `event_log`, and returning the SCM
/// exit status pair.
pub fn run_service_loop<E, F>(
    coordinator: &ServiceStopCoordinator,
    event_log: &mut E,
    serve: F,
) -> ServiceExitStatus
where
    E: EventLogSink,
    F: FnOnce(&Arc<AtomicBool>) -> Result<(), String>,
{
    struct RunGuard<'a>(&'a ServiceStopCoordinator);
    impl Drop for RunGuard<'_> {
        fn drop(&mut self) {
            self.0.end_run();
        }
    }

    let stop = coordinator.begin_run();
    let _guard = RunGuard(coordinator);
    match serve(&stop) {
        Ok(()) => ServiceExitStatus::OK,
        Err(error) => {
            event_log.write(BrokerEvent::ServiceFailed { error });
            ServiceExitStatus::FAILED
        }
    }
}
