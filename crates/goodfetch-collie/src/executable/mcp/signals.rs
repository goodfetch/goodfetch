//! Shutdown signal handling for `mcp --http` (ADR 0093).

use std::future::Future;

use tokio_util::sync::CancellationToken;

#[cfg(any(unix, windows))]
use super::super::link::Interrupts;

/// Register before the HTTP server announces readiness, even if its signal
/// task has not been polled yet.
pub(super) fn shutdown_on_interrupt(shutdown: CancellationToken) -> impl Future<Output = ()> {
    #[cfg(any(unix, windows))]
    let mut signals = Interrupts::listening();
    async move {
        #[cfg(any(unix, windows))]
        let interrupt = signals.next();
        #[cfg(not(any(unix, windows)))]
        let interrupt = tokio::signal::ctrl_c();
        tokio::select! {
            () = shutdown.cancelled() => {}
            _ = interrupt => shutdown.cancel(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::executable::link::received;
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
            let waiting = shutdown_on_interrupt(shutdown.clone());
            shutdown.cancel();
            waiting.await;
        });
    }
}
