//! A live Run's identity (ADR 0145): one small read-only value behind one
//! reference count that says which Run this is, its Run ID, its folder, its
//! clock, its resolved settings, its stop signal, its metrics, its
//! `tracing` span and its task owner, which a function takes without a
//! `Run`. No holder changes what it says of the Run: it hands out its task
//! owner's starting side alone (ADR 0145's note of 2026-11-10), and reads
//! its stop signal, which the Runs' registry alone sets, through the one
//! [`StopAsker`] it builds with the identity when the Run opens. What needs
//! nothing but the identity is read from it: a point in time from its
//! clock. The identity a Page's parts are given starts their tasks on the
//! Page's owner rather than the Run's (ADR 0146).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::run::{RunId, RunInstance, StopReason};
use tokio::sync::watch;
use tracing::Instrument as _;

use crate::clock::Clock;
use crate::metrics::Metrics;
use crate::settings::{RunRecipe, RunSettings};
use crate::tasks::{TaskOwner, TaskStarter};

/// A live Run's identity, and the owner its tasks start on: the Run's, or
/// one below it that [`RunIdentity::starting_on`] names, such as a Page's.
/// Cloning it is one reference count, or two for an owner below the Run.
#[derive(Clone)]
pub struct RunIdentity(Arc<Identity>, Option<Arc<TaskStarter>>);

/// What a Run's identity says of it.
struct Identity {
    id: RunId,
    run_instance: Option<RunInstance>,
    folder: PathBuf,
    browsers_path: Option<PathBuf>,
    clock: Clock,
    settings: Option<RunSettings>,
    /// Whether this Run was started as a Recipe run (via a Recipe settings
    /// layer or the reserved `goodfetch.recipe` tag, ADRs 0036 and 0056).
    recipe_run: bool,
    /// The persisted Recipe identity (`name` and `product`) recorded in run
    /// state, restored on resume even when settings were opened without a
    /// manifest (ADR 0096).
    recipe: Option<RunRecipe>,
    /// Whether this Run runs in strict local zero-egress Response recording
    /// replay mode (`recording.mode == "strict_replay"`, ADR 0105, #4868).
    strict_replay: bool,
    /// The reason it was asked to stop at its next safe point, once asked,
    /// or the reason it stopped at once.
    stop: watch::Receiver<Option<StopReason>>,
    metrics: Metrics,
    span: tracing::Span,
    owner: Arc<TaskOwner>,
}

/// What the Runs' registry builds a Run's identity from as the Run opens.
pub(crate) struct Parts {
    pub(crate) id: RunId,
    pub(crate) folder: PathBuf,
    pub(crate) clock: Clock,
    pub(crate) settings: Option<RunSettings>,
    pub(crate) recipe_run: bool,
    pub(crate) recipe: Option<RunRecipe>,
    pub(crate) strict_replay: bool,
    pub(crate) metrics: Metrics,
    /// Its `tracing` span, a root of its own (ADR 0132), which each of its
    /// tasks runs in.
    pub(crate) span: tracing::Span,
    /// Its task owner, which the registry alone cancels, waits for and
    /// stops.
    pub(crate) owner: Arc<TaskOwner>,
}

impl std::fmt::Debug for RunIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunIdentity")
            .field("id", &self.0.id)
            .finish_non_exhaustive()
    }
}

impl RunIdentity {
    /// The identity `parts` make, with no stop asked yet, and the one
    /// value that asks its Run to stop, which the Runs' registry keeps.
    pub(crate) fn new(parts: Parts) -> (Self, StopAsker) {
        let Parts {
            id,
            folder,
            clock,
            settings,
            recipe_run,
            recipe,
            strict_replay,
            metrics,
            span,
            owner,
        } = parts;
        let (asker, stop) = watch::channel(None);
        let identity = Self(
            Arc::new(Identity {
                id,
                run_instance: None,
                folder,
                browsers_path: None,
                clock,
                settings,
                recipe_run,
                recipe,
                strict_replay,
                stop,
                metrics,
                span,
                owner,
            }),
            None,
        );
        (identity, StopAsker(Arc::new(asker)))
    }

    /// Attaches the engine home's explicit `GOODFETCH_BROWSERS_PATH` override
    /// (`browsers_path`) to a freshly constructed identity before it is shared.
    #[must_use]
    pub(crate) fn with_browsers_path(mut self, browsers_path: Option<PathBuf>) -> Self {
        if let Some(identity) = Arc::get_mut(&mut self.0) {
            identity.browsers_path = browsers_path;
        }
        self
    }

    /// Attaches the Run's immutable 128-bit instance ID (`run_instance`) to a
    /// freshly constructed identity before it is shared.
    #[must_use]
    pub(crate) fn with_run_instance(mut self, run_instance: Option<RunInstance>) -> Self {
        if let Some(identity) = Arc::get_mut(&mut self.0) {
            identity.run_instance = run_instance;
        }
        self
    }

    /// Its Run ID.
    pub fn id(&self) -> &RunId {
        &self.0.id
    }

    /// Its immutable 128-bit instance ID, when recorded on the Run's state.
    #[must_use]
    pub fn run_instance(&self) -> Option<&RunInstance> {
        self.0.run_instance.as_ref()
    }

    /// Its folder, which holds its state and its Run trace.
    pub fn folder(&self) -> &Path {
        &self.0.folder
    }

    /// The engine home's explicit `GOODFETCH_BROWSERS_PATH` override, if any.
    #[must_use]
    pub fn browsers_path(&self) -> Option<&Path> {
        self.0.browsers_path.as_deref()
    }

    /// The engine's clock.
    pub fn clock(&self) -> Clock {
        self.0.clock
    }

    /// The settings it was started with, when its start resolved them.
    pub fn settings(&self) -> Option<&RunSettings> {
        self.0.settings.as_ref()
    }

    /// Whether this Run is a Recipe run (either its settings carry a Recipe
    /// layer or its tags carry the reserved `goodfetch.recipe` tag, ADR 0056).
    pub fn is_recipe_run(&self) -> bool {
        self.0.recipe_run
            || self
                .0
                .settings
                .as_ref()
                .is_some_and(|settings| settings.resolved().recipe_run())
    }

    /// The Recipe whose manifest opened this Run, if any (ADR 0096).
    pub fn recipe(&self) -> Option<&RunRecipe> {
        self.0.recipe.as_ref().or_else(|| {
            self.0
                .settings
                .as_ref()
                .and_then(|settings| settings.resolved().recipe())
        })
    }

    /// Whether this Run is a Recipe run whose manifest names a Product smaller
    /// than Foxhound (i.e. Collie), so Foxhound-only operations, Plugin kinds
    /// and Hook stages are refused on it on both engines (ADR 0096).
    pub fn is_collie_recipe_run(&self) -> bool {
        self.recipe()
            .is_some_and(|recipe| !recipe.product.contains(Product::Foxhound))
    }

    /// Whether this Run runs in strict local zero-egress Response recording
    /// replay mode (`recording.mode == "strict_replay"`, ADR 0105, #4868).
    #[must_use]
    pub fn is_strict_replay(&self) -> bool {
        self.0.strict_replay
    }

    /// Whether `fetch.strict_http` is enabled for this Run (Spec #4754 /
    /// #4850; ADR 0048).
    #[must_use]
    pub fn is_strict_http(&self) -> bool {
        self.settings()
            .is_some_and(|settings| settings.resolved().is_strict_http())
    }

    /// The runtime's metrics, which what the Run runs records in (ADR
    /// 0050).
    pub fn metrics(&self) -> &Metrics {
        &self.0.metrics
    }

    /// Its `tracing` span, whose field is its Run ID: the parent of what its
    /// driver and its pages record (ADR 0132).
    pub fn span(&self) -> &tracing::Span {
        &self.0.span
    }

    /// The starting side of the owner its tasks start on, whose tasks and
    /// blocking work stop with the Run: the Run's own, whose cancelling,
    /// waiting for and stopping stay the Runs' registry's (ADR 0145's note
    /// of 2026-11-10), or the one below it [`RunIdentity::starting_on`]
    /// named, which its holder stops.
    pub fn owner(&self) -> &TaskStarter {
        self.1.as_deref().unwrap_or(&self.0.owner)
    }

    /// The same Run's identity, whose tasks start on `tasks`, an owner below
    /// the Run's, such as a Page's: what the parts of that owner's value
    /// are given, so that the owner's stop waits for theirs too (ADR 0146).
    #[must_use]
    pub fn starting_on(&self, tasks: &TaskStarter) -> Self {
        Self(Arc::clone(&self.0), Some(Arc::new(tasks.clone())))
    }

    /// Starts `future` as one of the tasks of the owner it starts them on,
    /// in the Run's span.
    pub fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.owner().spawn(future.instrument(self.0.span.clone()));
    }

    /// Whether the Run was asked to stop at its next safe point.
    pub(crate) fn is_stopping(&self) -> bool {
        self.0.stop.borrow().is_some()
    }

    /// The reason the Run was asked to stop at its next safe point, if already
    /// requested.
    #[must_use]
    pub fn stop_reason(&self) -> Option<StopReason> {
        self.0.stop.borrow().clone()
    }

    /// Answers once something asks the Run to stop at its next safe point,
    /// with the reason it stops for; never, once the Run is gone without
    /// one.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing; a later call answers the same.
    pub async fn stopping(&self) -> StopReason {
        let mut stop = self.0.stop.clone();
        let asked = stop
            .wait_for(Option::is_some)
            .await
            .map(|reason| reason.clone());
        match asked {
            Ok(Some(reason)) => reason,
            _ => std::future::pending().await,
        }
    }

    /// The wall time now, as a point in time of the Run's (ADR 0102).
    pub fn point_in_time(&self) -> SystemTime {
        self.0.clock.point_in_time()
    }

    /// The wall time `wait` from now, as a point in time of the Run's, such
    /// as when a domain is next admitted (ADR 0102).
    pub fn point_in_time_after(&self, wait: Duration) -> SystemTime {
        self.0.clock.point_in_time_after(wait)
    }
}

/// The value of the Runs' registry's that asks one Run to stop, built with
/// its identity: the registry holds it, and hands it to a power that must
/// ask for a stop, such as charging at a Limit's refusal (ADR 0145). Cheap
/// to clone; every clone asks the same Run.
#[derive(Clone)]
pub struct StopAsker(Arc<watch::Sender<Option<StopReason>>>);

impl StopAsker {
    /// Asks the Run to stop at its next safe point for `reason`, waking
    /// whoever waits for it; the first reason asked stays.
    pub fn at_safe_point(&self, reason: StopReason) {
        self.0.send_if_modified(|stop| {
            let unset = stop.is_none();
            if unset {
                *stop = Some(reason);
            }
            unset
        });
    }

    /// Keeps `reason`, unless one was asked before, as what a call in
    /// flight reads once the Run's tasks are cancelled (ADR 0113), waking
    /// nothing that waits for a safe point: the Run ends now, not at one.
    pub(crate) fn at_once(&self, reason: StopReason) {
        self.0.send_if_modified(|stop| {
            if stop.is_none() {
                *stop = Some(reason);
            }
            false
        });
    }
}

#[cfg(test)]
mod tests;
