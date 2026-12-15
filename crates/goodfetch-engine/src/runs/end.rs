//! The end of a live Run (ADR 0145): the command that asks the Runs'
//! registry's loop to end it as its driver says, with the signal that
//! `run.finish` let it finish and the mark that its end is decided. The
//! driver that ends a Run is the one that waits to be let finish, and the
//! registry alone sets the signal and the mark. A Run that stopped at its
//! safe point first waits for its declared Effects through its send window
//! (ADR 0106).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use goodfetch_protocol::run::RunId;
use tokio::sync::watch;

use super::Ending;
use super::send_window::RunSendWindow;

/// Sends a live Run's ending to the registry's loop without coupling
/// [`RunEnd`] to the registry's command channel.
pub(super) trait EndSender: Send + Sync {
    /// Delivers `ending` for the originating live Run to the registry's loop.
    fn send_end<'a>(
        &'a self,
        origin: Arc<Origin>,
        ending: Ending,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// Which phase of a safe-point stop a live Run has reached (#3537).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum StopPhase {
    /// The Run has not reached its safe point for a stop yet.
    #[default]
    Running,
    /// The Run reached its safe point and is waiting for running Effect bodies
    /// to close (bounded by `timeout.close` inside `settle_run`).
    SettlingEffects,
    /// Effect settlement finished and the Run is committing its end.
    Closing,
}

/// The registry can reuse a Run ID after discard (ADR 0102). Only handles
/// of the same live Run share this decision marker.
pub(super) struct Origin {
    pub(super) run_id: RunId,
    decided: OnceLock<()>,
}

/// The end of a live Run, which a function takes in place of the Run's
/// handle to end it, to wait until it is let finish or to learn whether
/// its end is decided (ADR 0145).
#[derive(Clone)]
pub struct RunEnd {
    pub(super) origin: Arc<Origin>,
    sender: Arc<dyn EndSender>,
    /// Whether `run.finish` let it finish, which only the registry sets.
    finish: watch::Receiver<bool>,
    /// Its send window, whose declared Effects a stop waits for.
    send_window: RunSendWindow,
    /// The safe-point stop phase, so `run.stop` does not time out while
    /// `settle_run` is legitimately settling Effects (#3537).
    phase: Arc<watch::Sender<StopPhase>>,
}

impl std::fmt::Debug for RunEnd {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunEnd")
            .field("run_id", &self.origin.run_id)
            .finish_non_exhaustive()
    }
}

impl RunEnd {
    /// The end of the Run `run_id`, sent to the registry through `sender`,
    /// let finish once `finish` says so, whose stop waits for the declared
    /// Effects of `send_window`.
    pub(super) fn new(
        run_id: RunId,
        sender: Arc<dyn EndSender>,
        finish: watch::Receiver<bool>,
        send_window: RunSendWindow,
    ) -> Self {
        Self {
            origin: Arc::new(Origin {
                run_id,
                decided: OnceLock::new(),
            }),
            sender,
            finish,
            send_window,
            phase: Arc::new(watch::Sender::new(StopPhase::Running)),
        }
    }

    /// Watches this Run's safe-point stop phase (#3537).
    pub(crate) fn stop_phase(&self) -> watch::Receiver<StopPhase> {
        self.phase.subscribe()
    }

    /// Whether the Run's end is decided: from the step of the registry's
    /// loop that decides it, the one from which `Runs::live` no longer
    /// finds the Run, on. What answers for a Run through a handle it holds,
    /// as a crawl's staging does, answers it as the registry would.
    pub fn is_decided(&self) -> bool {
        self.origin.decided.get().is_some()
    }

    /// Marks the Run's end decided, in the registry's step that takes its
    /// handle from the live Runs.
    pub(super) fn decide(&self) {
        self.origin.decided.get_or_init(|| ());
    }

    /// Whether `run.finish` let the Run finish: a driver that waits for new
    /// work while it has none, as a keep-alive crawl does, then ends it once
    /// its work is done.
    pub fn is_let_finish(&self) -> bool {
        *self.finish.borrow()
    }

    /// Answers once `run.finish` lets the Run finish.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing; a later call answers the same.
    pub async fn let_finish(&self) {
        let mut finish = self.finish.clone();
        if finish.wait_for(|finish| *finish).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Ends the Run as its driver says, once: its tasks stop, and its Run
    /// report is written and given to whoever waits for it. A Run that
    /// stopped at its safe point first waits, at most its `timeout.close`,
    /// for each declared Effect's body whose owner still holds to be
    /// judged (ADR 0106).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future during the Effects' wait leaves the Run live;
    /// dropping it after the end was sent still ends the Run.
    pub async fn end(&self, ending: Ending) {
        if matches!(ending, Ending::Stopped(_)) {
            let _ = self.phase.send(StopPhase::SettlingEffects);
            self.send_window.settle(None).await;
            let _ = self.phase.send(StopPhase::Closing);
        }
        self.sender.send_end(Arc::clone(&self.origin), ending).await;
    }
}
