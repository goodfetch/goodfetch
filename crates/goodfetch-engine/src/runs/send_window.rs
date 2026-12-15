//! A live Run's send window (ADRs 0106 and 0145): the bodies of its
//! declared Effects that a command marks sent before it goes out, and the
//! safe point's wait for them, through the window the composition passes
//! in, if any. Nothing is marked or waited for when it passes in none.

use std::pin::Pin;
use std::sync::Arc;

use goodfetch_protocol::run::RunId;
use serde_json::Value;
use tokio::time::Instant;

pub use crate::active_effects::ActiveEffects;
use crate::call_error::CallError;
use crate::lease::LeaseCheck;
use crate::run_identity::RunIdentity;
use crate::run_state::RunState;
use crate::sync::Mutex;

/// How one declared Effect was answered during an observed attempt (ADRs 0105
/// and 0106).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObservedEffectState {
    /// Its body ran and committed an output.
    Performed,
    /// Answered from a prior committed journal entry without running its body.
    Journal,
    /// Answered as reconciled by a person without running its body.
    Reconciled,
    /// Uncertain (prior or after its body failed/was interrupted after a send).
    Uncertain,
    /// Its body ended without committing (dropped before/without leaving an
    /// uncertain entry).
    NotPerformed,
}

impl ObservedEffectState {
    /// Its wire name in `AttemptEffect.state` (ADR 0106).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Performed => "performed",
            Self::Journal => "journal",
            Self::Reconciled => "reconciled",
            Self::Uncertain => "uncertain",
            Self::NotPerformed => "not_performed",
        }
    }
}

/// One declared Effect observed during a Run whose send window was asked to
/// record declarations (such as `crawl.run_handler`, ADRs 0105 and 0106).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedEffect {
    /// The Effect key.
    pub key: String,
    /// How the declaration was answered.
    pub state: ObservedEffectState,
    /// Whether the Effect's body sent anything.
    pub sent: bool,
    /// Its committed output, when `Performed` or `Journal`.
    pub output: Option<Value>,
    /// Its uncertainty reason, when `Uncertain`.
    pub reason: Option<String>,
}

/// Shared list of currently active external browser drivers on a Run
/// (`page.lend`, `page.new_cdp_session`, `run.borrow`, shared Borrowed
/// Sessions; ADRs 0056, 0089 and 0106).
#[derive(Clone, Default)]
pub(crate) struct ExternalDrivers {
    commands: Arc<Mutex<Vec<&'static str>>>,
}

impl ExternalDrivers {
    pub(crate) fn push(&self, command: &'static str) -> ExternalDriverGuard {
        self.commands.lock().push(command);
        ExternalDriverGuard {
            drivers: Some(self.clone()),
            command,
        }
    }

    pub(crate) fn active_command(&self) -> Option<&'static str> {
        self.commands.lock().first().copied()
    }

    fn remove(&self, command: &'static str) {
        let mut commands = self.commands.lock();
        if let Some(index) = commands.iter().position(|&c| c == command) {
            commands.swap_remove(index);
        }
    }
}

/// Keeps a Run's Effect window aware that external code may drive its browser
/// while held: any declared Effect opened while this guard lives is marked
/// sent from its start (ADRs 0089 and 0106).
pub struct ExternalDriverGuard {
    drivers: Option<ExternalDrivers>,
    command: &'static str,
}

impl ExternalDriverGuard {
    /// A no-op guard when the composition registered no send window.
    pub(crate) fn inactive() -> Self {
        Self {
            drivers: None,
            command: "",
        }
    }
}

impl Drop for ExternalDriverGuard {
    fn drop(&mut self) {
        if let Some(drivers) = &self.drivers {
            drivers.remove(self.command);
        }
    }
}

/// ADR 0106's send window: the engine's declared Effects, which mark the
/// bodies a Run's command counts for sent before it goes out, and which a
/// Run's safe point waits for.
pub(crate) trait SendWindow: Send + Sync {
    /// Waits for each body of `run` whose owner still holds to be judged,
    /// at most `run`'s `timeout.close` and never past `by`, or until `run`
    /// stops at once, then judges each body still running as cut short,
    /// through `state`, its run file's writer.
    fn settle<'a>(
        &'a self,
        run: &'a RunIdentity,
        state: &'a RunState,
        by: Option<Instant>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

    /// Marks sent, synced, through `state`, each body of `run` declared
    /// through the attempt `lease` names, or outside any attempt when it
    /// names none or is `None`, that nothing was sent for yet, before
    /// `command` goes out.
    ///
    /// # Errors
    ///
    /// `run_state_unavailable` when the mark could not be written:
    /// `command` must not go out.
    fn sending<'a>(
        &'a self,
        run: &'a RunIdentity,
        state: &'a RunState,
        lease: Option<&'a dyn LeaseCheck>,
        command: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send + 'a>>;

    /// Returns the Run's in-memory count of running declared Effect bodies,
    /// read without locks, file opens or spawns on the Response cache hot
    /// path (ADRs 0046, 0106 and 0140).
    fn active_bodies(&self, run: &RunId) -> ActiveEffects;

    /// Registers an active external browser driver (`page.lend`,
    /// `page.new_cdp_session`, `run.borrow`, shared Borrowed browser) on `run`,
    /// marking every currently open unsent Effect body of `run` sent before
    /// returning a guard that also marks any Effect opened while it lives sent
    /// from its start (ADRs 0089 and 0106).
    fn begin_external_driver<'a>(
        &'a self,
        run: &'a RunIdentity,
        state: &'a RunState,
        command: &'static str,
    ) -> Pin<Box<dyn Future<Output = Result<ExternalDriverGuard, CallError>> + Send + 'a>>;

    /// Enables in-memory observation of declared Effects for `run` so
    /// `crawl.run_handler` can report each declaration's outcome without
    /// dumping uninvoked pre-seeded journal rows (ADRs 0105 and 0106).
    fn record_effects<'a>(
        &'a self,
        run: &'a RunIdentity,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

    /// Settles any still-open bodies of `run` immediately and returns every
    /// Effect declared while observation was enabled, disabling observation.
    fn take_recorded_effects<'a>(
        &'a self,
        run: &'a RunIdentity,
        state: &'a RunState,
    ) -> Pin<Box<dyn Future<Output = Vec<ObservedEffect>> + Send + 'a>>;

    /// Disables observation for `run` and drops any buffered observations.
    fn clear_recorded_effects<'a>(
        &'a self,
        run: &'a RunId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// A live Run's send window, which a function takes in place of the Run's
/// handle to mark its declared Effects sent before a command goes out
/// (ADR 0145).
#[derive(Clone)]
pub struct RunSendWindow {
    window: Option<Arc<dyn SendWindow>>,
    identity: RunIdentity,
    state: RunState,
    active_bodies: ActiveEffects,
}

impl std::fmt::Debug for RunSendWindow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunSendWindow")
            .field("run_id", self.identity.id())
            .field("window", &self.window.is_some())
            .field("in_effect", &self.active_bodies.is_running())
            .finish_non_exhaustive()
    }
}

impl RunSendWindow {
    /// The send window of the Run `identity` names, whose run file `state`
    /// writes, through `window`, the composition's, if any.
    pub(super) fn new(
        window: Option<Arc<dyn SendWindow>>,
        identity: RunIdentity,
        state: RunState,
    ) -> Self {
        let active_bodies = window
            .as_ref()
            .map_or_else(ActiveEffects::default, |w| w.active_bodies(identity.id()));
        Self {
            window,
            identity,
            state,
            active_bodies,
        }
    }

    /// The Run's in-memory count of running declared Effect bodies, shared
    /// with the Response cache so checking whether an Effect's body runs
    /// performs a single atomic load with no I/O (ADRs 0046, 0106 and 0140).
    #[must_use]
    pub fn active_bodies(&self) -> ActiveEffects {
        self.active_bodies.clone()
    }

    /// Whether any declared Effect body of this Run is currently running.
    #[must_use]
    pub fn in_effect(&self) -> bool {
        self.active_bodies.is_running()
    }

    /// Marks sent, synced, each body of the Run declared through the
    /// attempt `lease` names, or outside any attempt when it names none or
    /// is `None`, before `command`, which may change a page or a site, goes
    /// out (ADR 0106's window). The attempt is read only when the Run has a
    /// body running, and nothing is marked when the composition passes in
    /// no window.
    ///
    /// # Errors
    ///
    /// `run_state_unavailable` when the mark could not be written:
    /// `command` must not go out.
    ///
    /// # Cancel safety
    ///
    /// Dropping its future before the write began marks nothing, and
    /// `command` must then not go out. A drop once the write was queued
    /// may leave the bodies `sent` in the journal while the engine still
    /// holds them open: the next mark writes only those still `open`
    /// there, so the first command stays the one recorded.
    pub async fn sending(
        &self,
        lease: Option<&dyn LeaseCheck>,
        command: &str,
    ) -> Result<(), CallError> {
        match &self.window {
            Some(window) => {
                window
                    .sending(&self.identity, &self.state, lease, command)
                    .await
            }
            None => Ok(()),
        }
    }

    /// Registers an active external browser driver on this Run: marks every
    /// currently open unsent Effect body of the Run sent and ensures any Effect
    /// opened while the returned guard lives is marked sent from its start
    /// (ADRs 0089 and 0106).
    ///
    /// # Errors
    ///
    /// `run_state_unavailable` when the mark could not be written: the
    /// external attach must not proceed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it returns drops any guard it created.
    pub async fn begin_external_driver(
        &self,
        command: &'static str,
    ) -> Result<ExternalDriverGuard, CallError> {
        match &self.window {
            Some(window) => {
                window
                    .begin_external_driver(&self.identity, &self.state, command)
                    .await
            }
            None => Ok(ExternalDriverGuard::inactive()),
        }
    }

    /// The safe point's wait for the Run's declared Effects (ADR 0106):
    /// waits for each body whose owner still holds to be judged, at most
    /// its `timeout.close` and never past `by`, then judges each body still
    /// running as cut short.
    pub(crate) async fn settle(&self, by: Option<Instant>) {
        if let Some(window) = &self.window {
            window.settle(&self.identity, &self.state, by).await;
        }
    }

    /// Starts observing declared Effects on this Run (used by
    /// `crawl.run_handler`, ADRs 0105 and 0106).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes may or may not have enabled
    /// observation; calling [`Self::clear_recorded_effects`] always clears it.
    pub async fn record_effects(&self) {
        if let Some(window) = &self.window {
            window.record_effects(&self.identity).await;
        }
    }

    /// Settles any still-open Effect bodies of this Run immediately and takes
    /// every declared Effect observed since [`Self::record_effects`].
    ///
    /// # Cancel safety
    ///
    /// Not cancel safe once polled: settling open bodies writes to run state.
    pub async fn take_recorded_effects(&self) -> Vec<ObservedEffect> {
        match &self.window {
            Some(window) => {
                window
                    .take_recorded_effects(&self.identity, &self.state)
                    .await
            }
            None => Vec::new(),
        }
    }

    /// Disables Effect observation on this Run and drops buffered entries.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: clearing is idempotent.
    pub async fn clear_recorded_effects(&self) {
        if let Some(window) = &self.window {
            window.clear_recorded_effects(self.identity.id()).await;
        }
    }
}
