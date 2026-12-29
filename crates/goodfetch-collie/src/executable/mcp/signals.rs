//! Shutdown signal handling for `mcp --http` (ADR 0093).

#[cfg(any(unix, windows))]
use std::future::Future;

use tokio_util::sync::CancellationToken;

/// Shutdown signals for `mcp --http`, installed before startup readiness is
/// announced so an immediate `SIGTERM`/`SIGINT` (Unix) or Ctrl-C /
/// `CTRL_BREAK_EVENT` (Windows, ADR 0093) never races listener registration.
pub(super) struct ShutdownSignals {
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    /// `CTRL_BREAK_EVENT`, which a process group receives where Unix sends
    /// `SIGTERM`/`SIGINT` (ADR 0093).
    #[cfg(windows)]
    ctrl_break: Option<tokio::signal::windows::CtrlBreak>,
}

impl ShutdownSignals {
    #[cfg(unix)]
    pub(super) fn listening() -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        Self {
            interrupt: signal(SignalKind::interrupt()).ok(),
            terminate: signal(SignalKind::terminate()).ok(),
        }
    }

    #[cfg(windows)]
    pub(super) fn listening() -> Self {
        Self {
            ctrl_c: tokio::signal::windows::ctrl_c().ok(),
            ctrl_break: tokio::signal::windows::ctrl_break().ok(),
        }
    }

    #[cfg(not(any(unix, windows)))]
    pub(super) fn listening() -> Self {
        Self {}
    }

    pub(super) async fn wait(mut self, shutdown: CancellationToken) {
        #[cfg(unix)]
        {
            tokio::select! {
                () = shutdown.cancelled() => {}
                () = received(self.interrupt.as_mut().map(tokio::signal::unix::Signal::recv)) => {}
                () = received(self.terminate.as_mut().map(tokio::signal::unix::Signal::recv)) => {}
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                () = shutdown.cancelled() => {}
                () = received(self.ctrl_c.as_mut().map(tokio::signal::windows::CtrlC::recv)) => {}
                () = received(self.ctrl_break.as_mut().map(tokio::signal::windows::CtrlBreak::recv)) => {}
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            tokio::select! {
                () = shutdown.cancelled() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
    }
}

/// Resolves once the signal `listening` waits for arrives; never when the
/// signal could not be registered or its stream ended.
#[cfg(any(unix, windows))]
async fn received(listening: Option<impl Future<Output = Option<()>>>) {
    let arrived = match listening {
        Some(listening) => listening.await.is_some(),
        None => false,
    };
    if !arrived {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::runtime::{self, Threads};

    #[test]
    fn shutdown_signal_helper_resolves_only_on_delivered_signal_and_honors_cancellation() {
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(
            pin!(received(Some(std::future::ready(Some(()))))).poll(&mut cx),
            Poll::Ready(())
        );
        assert_eq!(
            pin!(received(Some(std::future::ready(None)))).poll(&mut cx),
            Poll::Pending
        );
        assert_eq!(
            pin!(received(None::<std::future::Ready<Option<()>>>)).poll(&mut cx),
            Poll::Pending
        );

        let rt = runtime::multi_thread(Threads::of(None));
        rt.block_on(async {
            let shutdown = CancellationToken::new();
            let signals = ShutdownSignals::listening();
            shutdown.cancel();
            signals.wait(shutdown).await;
        });
    }
}
