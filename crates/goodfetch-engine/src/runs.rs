//! The engine's Runs (ADRs 0002, 0003, 0029, 0031, 0036, 0098 and 0102): a
//! registry, an actor of the engine's owner, that starts each Run in its
//! own folder (the per-user, per-major data folder's, or the one
//! `run_state.location` names), takes the writer's lock on the lock file
//! beside its state and the Run's first run epoch, records it in run state
//! and in the Run index, returns the Run a start's Run ID already names, and
//! ends each Run once, with its Run report: `finished` by `run.finish` or by
//! its driver, `stopped` by an abort. Its Lifecycle changes only as the
//! Run's transition table ([`lifecycle`], ADR 0128) says: a late event
//! changes nothing, and a refused one answers its Error code. Every axis
//! change rewrites the Run's
//! Run index row, then is published as `run.axes_changed`, a lossless event
//! that a full subscriber's queue makes wait (ADR 0024).
//!
//! An abort of a Run no engine runs takes its writer role (ADR 0031): the
//! writer lock, then the next run epoch, then the end. When the lock is
//! held, the abort goes to the owner the Run index names, and when that
//! owner does not take it, the lock is retried with backoff, since a
//! reader's test may hold it for a moment (the `writer` module), before the
//! abort fails as busy. `runs reindex` rebuilds the Run index from the run
//! folders ([`reindex`]). A [`RunReader`] reads a Run's committed state
//! without its writer lock, following this engine's writer while it works.
//!
//! A Checkpoint of a Run (ADRs 0002, 0102 and 0116) is written on
//! `run.checkpoint`, every `checkpoint.interval` of its clock, and after the
//! end of every stop: an abort, a pause, a migration. A resume takes the
//! writer role of an interrupted Run from its run file or from a Checkpoint
//! made its run file, at the run epoch past both (ADR 0003), refuses a Run
//! bound to another machine (ADR 0056), and hands the Run to the driver of
//! its kind again. Stops and Checkpoints are announced on the event stream
//! (RT-14).
//!
//! A Run's driver, such as Foxhound's crawl, holds its [`RunParts`]: its
//! identity, with its clock and its tasks, and one value per power, such
//! as its run state's writer, its page bodies and its end, which says
//! whether `run.finish` let it finish, which a keep-alive crawl waits for
//! (RT-12). The registry keeps the rest of a live Run (ADR 0145). The
//! program's own status line about its Run (RT-15) is kept in its run
//! state, which a resume reads back, written into its Run index row and
//! published as `run.progress`. A Run's progress (ADR 0102) changes as
//! its registry and its driver change it, a Human pause beginning or
//! ending included; a read follows it while this engine works the Run and
//! reads run state otherwise, and a read of a Run another engine works
//! goes to that engine, the owner the Run index names. On a Daemon, each
//! Run belongs to the Connection that started it, whose end stops it
//! (ADR 0078).
//!
//! Size: one registry actor, its handles and the commands it answers, kept
//! whole so every change to a Run's state passes through one loop, and
//! [`RunParts`], the identity and the powers it hands a live Run's driver
//! (ADR 0145). A Run's
//! disk work runs beside that loop, which keeps each Run's calls in order
//! meanwhile, `beside`'s; a start's or a resume's opening is `opening`'s. A Run's
//! identity and the value that asks it to stop are `run_identity`'s; its
//! charging, with what a refusal does to it, the ledger's charging
//! module's; its Secrets with the making of its data key `keys`', its Run
//! report's warnings with why it did nothing `report`'s, its send window
//! `send_window`'s, and its end, with the signal that it was let finish,
//! `end`'s (ADR 0145). The record that
//! a Run uses another Product's entry is a command of the registry's
//! handle, [`Runs::uses`], and the two records a Run leaves in the Run
//! index for "Needs you" are `run_index`'s, over its identity. No caller
//! outside the registry holds the Run itself: it holds its parts, and asks
//! the registry, through [`Runs`], for anything else.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::Instrument as _;

use goodfetch_protocol::audit::{Actor, CERTIFICATE_EXCEPTIONS_USED};
use goodfetch_protocol::catalog::{Product, Setting};
use goodfetch_protocol::checkpoint::{
    RUN_ABORTING, RUN_CHECKPOINTING, RUN_MIGRATING, RUN_STOPPING, RunAborting, RunBinding,
    RunCheckpointing, RunMigrating, RunStatePosition, RunStopping,
};
use goodfetch_protocol::connection::{
    ENGINE_PANICKED, EngineInstance, EnginePanickedDetails, PanicEnded, ProductVersion, StoppedBy,
    Surface,
};
use goodfetch_protocol::formats::Compatibility;
use goodfetch_protocol::governor::RUN_SHARE;
use goodfetch_protocol::jsonrpc::ErrorObject;
use goodfetch_protocol::run::{
    AxisReason, Checkpoint, Completeness, EndingError, Lifecycle, LimitScope,
    MAX_PROGRESS_MESSAGE_CHARACTERS, NothingDone, Presence, ProgressMessage, RUN_IN_USE,
    RUN_STATE_MEMORY_BUDGET, ReachedLimit, RunAxes, RunConflictReason, RunId, RunIndexRow,
    RunInstance, RunKind, RunListParams, RunOwner, RunProgress, RunReport, RunStarted, RunStorage,
    RunUsage, RunWarning, RunWriter, StartInput, StartedAs, StopReason, Tags, Verdict,
};
use goodfetch_protocol::run_trace::{
    DEFAULT_TRACE_MAX_SIZE, NoTraceMark, TRACE_FRAME_INTERVAL, TRACE_KEEP, TRACE_MAX_SIZE,
    TraceGap, TraceKeep,
};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::{RUN_STATE_KEY_REFERENCE, TIMEOUT_SECRET};
use goodfetch_protocol::security::{
    SECURITY_FIELD_ENCRYPTION, SECURITY_REDACTION, SECURITY_SECURE_DELETE,
};
use goodfetch_protocol::settings::{ExplainedSetting, SettingsLayer, WeakenedSetting};
use goodfetch_protocol::storage::{SampledFolder, StorageLevel};
use goodfetch_protocol::usage::{
    LEDGER_READ_INTERVAL, Limit, THRESHOLDS_DEFAULT, USAGE_THRESHOLDS,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

pub use self::clean_up::{
    Answering, Chosen, CleanUpRefresher, CleanUpVersions, Fallback, Holding, RulesContext, Switched,
};
pub use self::end::RunEnd;
pub(crate) use self::end::StopPhase;
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub use self::import::fuzz_run_state_import;
pub use self::keys::RunKeys;
pub use self::progress::{
    HUMAN_PAUSE_ENDED_NOTIFICATION, HUMAN_PAUSE_STARTED_NOTIFICATION, PartValue, PauseHeld,
    PauseWatcher, Progress, ProgressPart, TypedPart, TypedParts,
};
pub use self::reader::{CheckpointRead, RunFileOpener, RunReader};
pub use self::reindex::{Reindexed, reindex};
pub use self::report::{ExplainPart, ReportPart, read_usage_from_connection};
pub(crate) use self::send_window::ExternalDrivers;
pub(crate) use self::send_window::SendWindow;
pub use self::send_window::{
    ActiveEffects, ExternalDriverGuard, ObservedEffect, ObservedEffectState, RunSendWindow,
};
pub use self::writer::{Writer, test_writer};
pub use crate::plugin_kinds::{limit_not_understood, limit_reached};
pub use crate::run_state::UnsupportedFolder;
pub use crate::run_warnings::{RUN_WARNING_NOTIFICATION, ReportWarnings};

use self::beside::{Order, Queues, Reach, Reply};
use self::ended::{EndedHere, EndedRuns};
use self::folder::{
    ChangeableSettings, ChangedSetting, Compared, FixedSettings, Found, Recorded, RunRow,
    canonical_inputs, input_differences, masked_tags, read_report, text, write_end,
};
use self::keys::KeysParts;
use self::lifecycle::{InvalidRunTransition, Next, RunEvent};
use self::plugin_secret::PluginSecretResolver;
use self::progress::Progressing;
use self::reader::Following;
use self::report::EndFacts;
pub(crate) use self::slices::Limits;
use self::takeover::TakeOver;
use self::writer::{LockError, take_lock};
use crate::CallError;
use crate::admission::{self, Admission, AdmissionError, Gates};
use crate::audit::Origin;
use crate::checkpoint::{self, CHECKPOINT_FILE, WriteError};
use crate::clock::Clock;
use crate::controls::Controls;
use crate::engine_context::{CALLER, EngineContext};
use crate::entropy::{Entropy, RunEntropy};
use crate::events::Events;
use crate::governor::{
    Filesystem, Governor, Held, LastResort, RunGovernor, StorageSample, last_resort_run,
};
use crate::home::RunStateLocation;
use crate::ledger::{
    ChargeError, Charged, ChargingParts, CrossingsNotifier, RunCharging, StorageFailed,
};
use crate::local_addresses::{self, Rotation};
use crate::mask::{Masks, Redaction, Scope};
pub use crate::metrics::StorageHolds;
use crate::metrics::{FolderStorage, Metrics};

/// A folder a Product crate contributes to the storage metrics under its own
/// `holds` label (ADR 0122), resolved from the engine's settings (such as
/// Foxhound's `warc.folder` under `holds: warc`).
pub type SampledFolderResolver =
    Arc<dyn Fn(&crate::settings::Resolved) -> Option<PathBuf> + Send + Sync>;
use crate::plugin_kinds::SdkHandlers;
use crate::plugin_kinds::run_plugins::RunPlugins;
use crate::politeness::{
    OnStorageFailures, OnStoreDegraded, PolitenessOptions, PolitenessTables, RunPoliteness,
    RunPolitenessParts, SharedPoliteness, SharedPolitenessParts, StoreDegradedStatus,
};
use crate::response_cache::ResponseCache;
use crate::robots_txt::OwnCopies;
use crate::run_files::{self, KeepError, KeptExport, RunFiles};
use crate::run_identity::{self, RunIdentity, StopAsker};
use crate::run_index::RunIndex;
use crate::run_key::{KeyError, RunKey, StoredKey};
use crate::run_state::install::InstallDatabase;
use crate::run_state::{
    Durability, RUN_FILE, RunState, RunStateError, RunStateOptions, RunStateTables, Syncing,
};
use crate::run_trace::{self, CallLog, RawCallLine, RunTrace};
use crate::secrets::{Purpose, RunSecrets, SecretError, Secrets};
use crate::settings::{Resolved, ResumeSettings, RunSettings, get_or_default};
use crate::tasks::{OwnerKind, TaskOwner};
use crate::trace::{self, Link, RawCallMeta, RawMark};
use crate::transition;

/// The identity of the machine a Goodfetch home is on, in that home: what a
/// Run bound to its machine records (ADR 0056).
const MACHINE_FILE: &str = "machine-id";

/// How many commands wait for the registry before their senders wait.
const COMMANDS: usize = 256;

/// Lightweight check inputs passed to [`RunEndHandler::has_work`] before
/// deciding whether to keep the Run's [`RunState`] writer open past the end
/// record (ADRs 0027 and 0140).
pub struct RunEndCheck<'a> {
    /// The engine's shared context (machine settings, clock).
    pub engine: &'a EngineContext,
    /// The Product running this engine.
    pub product: Product,
    /// The Run's tags (for matching `notifications.channels.<name>.runs`).
    pub tags: &'a Tags,
    /// The Run's ending Lifecycle (for skipping observers whose events cannot
    /// fire for this ending).
    pub lifecycle: Lifecycle,
    /// The Run's resolved settings when its start resolved them.
    pub settings: Option<&'a Resolved>,
}

/// Facts passed to a [`RunEndObserver`] once a Run's end has been recorded,
/// while its [`RunState`] writer and [`RunTrace`] are still open so durable
/// per-Run tables (such as the Notification delivery ledger, ADR 0027) and
/// trace logs (such as Notification delivery failures, issue 3892) can commit
/// before close.
pub struct RunEndedContext<'a> {
    /// The Run's assembled report.
    pub report: &'a RunReport,
    /// The Run's open state writer.
    pub state: &'a RunState,
    /// The Run's open trace writer.
    pub trace: &'a RunTrace,
    /// The engine's shared context (settings, clock, blocking pool).
    pub engine: &'a EngineContext,
    /// The Product running this engine.
    pub product: Product,
    /// The Run's tags (for matching `notifications.channels.<name>.runs`).
    pub tags: &'a Tags,
    /// The Run's resolved settings when its start resolved them.
    pub settings: Option<&'a Resolved>,
    /// The Run's Secrets resolver, kept alive until run-end observers finish.
    pub secrets: &'a RunSecrets,
    /// The SDK handlers declared by the Run's owning Connection, if any.
    pub sdk_handlers: Option<&'a SdkHandlers>,
}

impl RunEndedContext<'_> {
    /// Creates a scoped [`RunPlugins`] bound to a child [`TaskOwner`] of the
    /// engine's owner for post-Run Notification channel Plugins (ADR 0027).
    /// Callers stop the returned [`TaskOwner`] once delivery finishes.
    #[must_use]
    pub fn notification_plugins(&self) -> (Arc<TaskOwner>, Arc<RunPlugins>) {
        let owner = Arc::new(self.engine.owner().child_for(OwnerKind::Run));
        let plugins = Arc::new(
            RunPlugins::new(
                self.engine.home(),
                self.engine.places().cloned(),
                self.product,
                self.report.run_id.clone(),
                (Arc::clone(&owner), self.engine.clock()),
            )
            .with_audit(self.engine.audit().clone())
            .with_shim(self.engine.plugin_shim().clone())
            .with_sdk_handlers(self.sdk_handlers.cloned())
            .with_sandbox_probe(self.engine.sandbox_probe().clone()),
        );
        (owner, plugins)
    }
}

/// Callback invoked once a Run's end is recorded and while its [`RunState`] is
/// still open (ADR 0027).
pub trait RunEndHandler: Send + Sync + 'static {
    /// Whether this handler currently has active work (such as registered
    /// webhook subscriptions or configured `notifications.channels`) that
    /// needs the [`RunState`] writer to stay open after the end record is
    /// written. Returning `false` lets Run close use a single `write_last`
    /// transaction without advancing the journal position.
    fn has_work<'a>(
        &'a self,
        _check: &'a RunEndCheck<'a>,
    ) -> Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async { true })
    }

    /// Observes the ended Run.
    fn on_run_end<'a>(
        &'a self,
        context: &'a RunEndedContext<'a>,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
}

/// Newtype hiding dynamic dispatch for a [`RunEndHandler`] (STYLE.md).
#[derive(Clone)]
pub struct RunEndObserver(Arc<dyn RunEndHandler>);

impl RunEndObserver {
    /// Wraps `handler` as a [`RunEndObserver`].
    pub fn new(handler: impl RunEndHandler) -> Self {
        Self(Arc::new(handler))
    }

    /// Whether the underlying handler has work for a Run's end.
    pub(crate) async fn has_work(&self, check: &RunEndCheck<'_>) -> bool {
        self.0.has_work(check).await
    }

    /// Invokes the underlying handler for `context`.
    pub(crate) async fn on_run_end(&self, context: &RunEndedContext<'_>) {
        self.0.on_run_end(context).await;
    }
}

/// What the registry starts from.
pub(crate) struct RunsSetup {
    /// What the engine gives its Runs: its home, clock and settings, and
    /// the user's Audit log, known-certificates store and Usage ledger.
    pub(crate) engine: EngineContext,
    /// The engine's Secret-provider driver, which each Run resolves its
    /// Secret references through.
    pub(crate) secrets: Secrets,
    /// Every live Run's resolved values, which each Run's own join.
    pub(crate) masks: Masks,
    /// The engine's Product version, which names its per-major folder.
    pub(crate) version: ProductVersion,
    /// Where the run folders are.
    pub(crate) location: RunStateLocation,
    /// How run files open.
    pub(crate) run_state: RunStateOptions,
    /// The install database `run_state`'s VFS serves the run files from,
    /// in the per-install layout, kept open while the registry lives.
    pub(crate) install: Option<Arc<InstallDatabase>>,
    /// The tables the composition adds to every run file.
    pub(crate) tables: Vec<RunStateTables>,
    /// How the Runs of each kind the composition registers a driver for go.
    pub(crate) driving: BTreeMap<RunKind, Driving>,
    /// The gate in admission the composition passes in, if any.
    pub(crate) gates: Option<Arc<dyn Gates>>,
    /// How the per-user Politeness file opens.
    pub(crate) politeness: PolitenessOptions,
    /// The tables the composition adds to the Politeness file.
    pub(crate) politeness_tables: Vec<PolitenessTables>,
    /// The engine's entropy, from which Run IDs draw.
    pub(crate) entropy: Entropy,
    /// This engine instance's identifier, used to scope Limit client IDs.
    pub(crate) instance: EngineInstance,
    /// The engine's event stream, which each axis change reaches.
    pub(crate) events: Events,
    /// The engine's Product, which a Run must not need more than for the
    /// engine to take its writer role (ADR 0098).
    pub(crate) product: Product,
    /// The engine's full identity (Product, version, and install channel),
    /// threaded into each Run's [`RunPlugins`] for `not_in_product` wording
    /// (ADRs 0087 and 0096).
    pub(crate) engine_identity: crate::product::Identity,
    /// Where other engines reach this one, which the Run index names as
    /// the owner of its live Runs: a Daemon's endpoint, or an Attached
    /// engine's private endpoint; none when it has neither.
    pub(crate) reached_at: Option<RunOwner>,
    /// How a live action reaches the owner the Run index names.
    pub(crate) forwarder: Arc<dyn Forwarder>,
    /// The runtime's metrics, which count the live Runs and their ends.
    pub(crate) metrics: Metrics,
    /// The engine's Resource governor, which each live Run joins.
    pub(crate) governor: Governor,
    /// What the composition's areas add to each Run's report (ADR 0102).
    pub(crate) report_parts: Vec<Arc<dyn ReportPart>>,
    /// What the composition's areas add to `config.explain` for a live Run (ADR 0103).
    pub(crate) explain_parts: Vec<Arc<dyn ExplainPart>>,
    /// What the composition's areas add to each Run's progress from its
    /// committed state (ADR 0102).
    pub(crate) progress_parts: Vec<Arc<dyn ProgressPart>>,
    /// Readers that recover extra [`LimitScope`]s stored in a resumed Run's
    /// run file (ADR 0054 and 0087).
    pub(crate) limit_scope_readers: Arc<[crate::run_state::LimitScopeReader]>,
    /// The composition's Clean-up rules, which choose the version each new
    /// Run holds to (ADR 0047), if it has any.
    pub(crate) clean_up: Option<Arc<dyn CleanUpVersions>>,
    /// The send window the composition passes in, if any (ADR 0106).
    pub(crate) send_window: Option<Arc<dyn SendWindow>>,
    /// The switchable controls the composition registered, which each new
    /// Run reports when its settings switch one off.
    pub(crate) controls: Controls,
    /// Optional Browser-host mirror forwarding Run trace lines to the engine.
    pub(crate) trace_mirror: Option<run_trace::TraceMirror>,
    /// Observers notified once a Run's end is recorded, while its run state is
    /// still open (ADR 0027).
    pub(crate) run_end_observers: Vec<RunEndObserver>,
    /// Extra folders contributed by Product crates for storage metrics
    /// reporting under their own `holds` labels (ADR 0122).
    pub(crate) sampled_folders: Vec<(StorageHolds, SampledFolderResolver)>,
}

/// How long a forwarded call waits for the owner's answer once `hello`
/// succeeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForwardDeadline {
    /// Bound the wait by this engine's `timeout.close`.
    Default,
    /// Wait without a client-side answer deadline (until the owner answers,
    /// closes the Connection, or this engine stops): used for `run.stop`,
    /// where the owner enforces the Run's `timeout.close`, Effect settlement
    /// (#3537), or explicit `StopTimeout`.
    None,
}

/// What forwarding a call to a Run's owner came to.
#[derive(Debug, PartialEq)]
pub(crate) enum ForwardedCall {
    /// The owner answered the call: its result, or the failure it answered.
    Answered(Result<Value, ErrorObject>),
    /// The owner could not be reached or did not accept `hello` before the
    /// call was sent.
    Unreachable,
    /// The owner accepted `hello` and received the call, then did not answer
    /// it (its answer deadline passed or the Connection closed).
    Unanswered,
    /// This engine stopped while waiting for the owner's answer.
    Cancelled,
}

/// How a live action or read reaches the engine that owns a Run (ADRs 0031
/// and 0102).
pub(crate) trait Forwarder: Send + Sync {
    /// Asks the engine at `owner` to abort `run_id` as its owner, for `by`,
    /// its blocking work under `tasks`, and answers the Run report it
    /// answered; `None` when it did not answer, answered `run_not_owned`,
    /// or failed.
    fn abort<'a>(
        &'a self,
        owner: &'a RunOwner,
        run_id: &'a RunId,
        by: &'a Aborter,
        tasks: &'a TaskOwner,
    ) -> Pin<Box<dyn Future<Output = Option<RunReport>> + Send + 'a>>;

    /// Forwards `method` with `params` to the engine at `owner`, as a Client
    /// that needs `needs`, with answer deadline `deadline` and its blocking
    /// work under `tasks`, and answers what the forwarded call came to.
    fn forward<'a>(
        &'a self,
        owner: &'a RunOwner,
        needs: Product,
        method: &'static str,
        params: Value,
        deadline: ForwardDeadline,
        tasks: &'a TaskOwner,
    ) -> ForwardAnswer<'a>;
}

/// What a call forwarded to a Run's owner answers.
pub(crate) type ForwardAnswer<'a> = Pin<Box<dyn Future<Output = ForwardedCall> + Send + 'a>>;

/// Writes a new Run's first rows, beside the engine's own, in the
/// transaction that records the Run.
pub type Initialize = Box<dyn FnOnce(&Connection) -> rusqlite::Result<()> + Send>;

/// Who ends a Run that finishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndedBy {
    /// `run.finish` ends it at once: a Run its program drives.
    Finish,
    /// Its driver ends it once its work is done, and `run.finish` waits for
    /// that: a crawl.
    Driver,
}

/// How the Runs of a kind go, which the contribution that registers the
/// kind's driver says (ADR 0099): the engine names no kind's own settings
/// or habits. A kind no contribution registers goes as [`Driving::default`]
/// says: a Run its program drives.
#[derive(Clone, Copy)]
pub struct Driving {
    /// Who ends a Run of the kind that a resume starts again.
    pub ended_by: EndedBy,
    /// Whether its claims defer their charges (ADR 0138's note of #1926):
    /// its start then declares their bound in its own synced commit rather
    /// than its first claim's (#2117).
    pub defers_charges: bool,
    /// The setting that says whether its Run trace keeps a Provenance log
    /// (ADR 0138); none when it always does.
    pub provenance_log: Option<&'static Setting>,
    /// Whether its driver opens its Run's admission before any of its
    /// tasks waits on the Run's Politeness, and serves
    /// that admission's jobs while the Run goes: a Politeness of the Run's
    /// own is then held by its admission rather than by an actor (#2171).
    pub admits: bool,
    /// What a reopen of its Run that no start under the Run's ID declared
    /// again checks, `run.resume`'s or `run.retry_failed`'s, before the
    /// Run reopens; none when such a reopen needs nothing a start declares.
    pub reopen_check: Option<ReopenCheck>,
}

/// Which persisted Run declarations a start under the Run's ID redeclared
/// before reopening (ADR 0104's notes of #2912 and #3541; Spec #4754 / #4850).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReopenRedeclared {
    /// Whether the start redeclared Hooks (skips `hooks::undeclared`).
    pub hooks: bool,
    /// Whether the start redeclared Labels (skips persisted-Label checks in
    /// `reopen_check`; the start already validated its new Labels).
    pub labels: bool,
}

impl ReopenRedeclared {
    /// Neither Hooks nor Labels were redeclared (e.g. `run.resume`).
    pub const NONE: Self = Self {
        hooks: false,
        labels: false,
    };

    /// Both Hooks and Labels were redeclared.
    pub const ALL: Self = Self {
        hooks: true,
        labels: true,
    };

    /// Sets both `hooks` and `labels` to `redeclared`.
    #[must_use]
    pub const fn all(redeclared: bool) -> Self {
        Self {
            hooks: redeclared,
            labels: redeclared,
        }
    }
}

/// A kind's check of a reopen on the run file or Checkpoint the Run `RunId`
/// would reopen from, given the resumed Run's resolved `settings` (if any) and
/// which declarations a start under its ID `redeclared`: the error it answers
/// refuses the reopen, before anything is done (ADR 0104's note of #2912;
/// Spec #4754 / #4850).
pub type ReopenCheck = fn(
    &Connection,
    &RunId,
    Option<&Resolved>,
    ReopenRedeclared,
) -> rusqlite::Result<Result<(), CallError>>;

impl Default for Driving {
    fn default() -> Self {
        Self {
            ended_by: EndedBy::Finish,
            defers_charges: false,
            provenance_log: None,
            admits: false,
            reopen_check: None,
        }
    }
}

/// What a start asks for.
pub struct Start {
    /// The Run ID the caller chose, or none for a generated one.
    pub run_id: Option<RunId>,
    /// The Run's tags.
    pub tags: Tags,
    /// What kind of Run it is.
    pub kind: RunKind,
    /// The Product the Run needs from its start.
    pub needs: Product,
    /// The inputs a later start under the same Run ID must match, each
    /// named by the input it is.
    pub inputs: BTreeMap<StartInput, Value>,
    /// Who ends it.
    pub ended_by: EndedBy,
    /// Its first rows of the composition's tables.
    pub initialize: Option<Initialize>,
    /// The version of the Operator policy its settings resolved under,
    /// which its Run report names (ADR 0028).
    pub policy_version: Option<String>,
    /// The settings it runs with that weaken a guarantee or switch off a
    /// costly control, which its Run report is marked with (ADR 0028).
    pub weakened: Vec<WeakenedSetting>,
    /// What binds it to a machine or a Browser host (ADR 0056), which a
    /// resume elsewhere checks.
    pub binding: Option<RunBinding>,
    /// The digest of the Clean-up rules it holds to, which a resume keeps
    /// (ADR 0047).
    pub clean_up_digest: Option<String>,
    /// How often it writes a Checkpoint, from `checkpoint.interval`.
    pub checkpoint_interval: Option<Duration>,
    /// Its `timeout.run`, none when unset: once it passes, counted from
    /// this start, the Run stops at its next safe point (ADR 0080).
    pub timeout: Option<Duration>,
    /// Its resolved settings, which its pages and Sessions open under.
    pub settings: Option<RunSettings>,
    /// Whether it outlives the Connection that starts it (ADR 0102): its
    /// start checked that nothing in the program serves it.
    pub detached: bool,
}

/// What a resume asks for.
pub struct Resume {
    /// The Run's ID.
    pub run_id: RunId,
    /// The Checkpoint it resumes from, or none for its run file.
    pub checkpoint: Option<FromCheckpoint>,
    /// How often it writes a Checkpoint from now on.
    pub checkpoint_interval: Option<Duration>,
    /// Its `timeout.run` from now on, none when unset, counted from the
    /// resume on a fresh clock (ADR 0080).
    pub timeout: Option<Duration>,
    /// Its resolved settings, which its pages and Sessions open under.
    pub settings: Option<RunSettings>,
    /// Whether `run.retry_failed` reopens it, the Run's event
    /// `RetryFailed`, which also returns a `finished` Run to `running`,
    /// rather than a resume (ADR 0102).
    pub retry_failed: bool,
    /// Which persisted Run declarations a start under its ID declared again
    /// before reopening: a start's resume, or `run.retry_failed` after one.
    pub redeclared: ReopenRedeclared,
    /// Whether the resumed Run outlives the Connection that resumed it
    /// (ADR 0102): its start checked that nothing in the program serves it.
    pub detached: bool,
    /// Third-party Plugins whose changed digest this resume accepts (ADR 0033).
    pub accept_plugin_change: Vec<String>,
    /// Who asked to accept any third-party Plugin digest change on resume,
    /// as the Audit log records them.
    pub accepted_by: Option<RollbackBy>,
}

/// A third-party Plugin recorded in a Run's state whose installed digest
/// changed before a resume without `--accept-plugin-change` (ADR 0033).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginChanged {
    /// The Run ID.
    pub run_id: RunId,
    /// The third-party Plugin's name.
    pub plugin: String,
    /// The multi-platform image index digest recorded when the Run used it.
    pub recorded_digest: String,
    /// The digest currently installed in the Plugin store, or none.
    pub current_digest: Option<String>,
}

/// The Checkpoint a resume makes the Run's run file here (ADR 0002).
#[derive(Clone, Debug)]
pub struct FromCheckpoint {
    /// Its path on this machine.
    pub path: PathBuf,
    /// Who asked to roll back, as the Audit log records them, when the
    /// Checkpoint may replace a run file here that is past it, or that this
    /// engine cannot read; none refuses it (ADR 0002's note of #2322).
    pub rollback: Option<RollbackBy>,
}

/// A Checkpoint a resume gave, behind the Run's run file here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Behind {
    /// The Run ID.
    pub run_id: RunId,
    /// Where the Checkpoint stands.
    pub checkpoint: RunStatePosition,
    /// Where the run file here stands, past it.
    pub run_file: RunStatePosition,
}

/// Who asks a resume to roll back the Run's run file here.
#[derive(Clone, Debug)]
pub struct RollbackBy {
    /// The person or process asking.
    pub actor: Actor,
    /// The surface they ask through.
    pub surface: Surface,
}

impl Resume {
    /// The Run's event a resume is: `RetryFailed` for `run.retry_failed`'s,
    /// else `Resume`.
    fn event(retry_failed: bool) -> RunEvent {
        if retry_failed {
            RunEvent::RetryFailed
        } else {
            RunEvent::Resume
        }
    }
}

/// What a resume found.
pub enum Resumed {
    /// It took the next run epoch of an interrupted Run, which goes on.
    New {
        /// The Run, boxed as the larger variant.
        run: Box<RunParts>,
        /// Its kind, whose driver drives it.
        kind: RunKind,
        /// The Product it needs.
        needs: Product,
        /// The settings its report listed as weakened before this resume,
        /// which a switch the resume's settings turn off is reported beyond
        /// (ADR 0016).
        listed: Vec<WeakenedSetting>,
    },
    /// This engine runs the Run already: it is not resumed.
    Live {
        /// The Run ID.
        run_id: RunId,
        /// The Run's folder.
        folder: PathBuf,
    },
    /// The Run's table leaves it as it is: a finished Run a resume finds,
    /// or a running one with no live writer a retry finds.
    Unchanged {
        /// The Run ID.
        run_id: RunId,
        /// Where it is.
        lifecycle: Lifecycle,
        /// The Product it needs.
        needs: Product,
    },
}

impl Resumed {
    /// The Run `run_id` as `held` holds it, left as it is.
    fn unchanged(run_id: RunId, held: &checkpoint::Held) -> Self {
        Self::Unchanged {
            run_id,
            lifecycle: held.lifecycle,
            needs: held.needs,
        }
    }
}

/// What a start found.
#[expect(
    clippy::large_enum_variant,
    reason = "a start answers once and its caller takes the Run out at once: boxing it would allocate on every start for no saving"
)]
pub enum Started {
    /// It began a new Run, whose parts its driver now drives.
    New(RunParts),
    /// Its Run ID names an interrupted Run of the same inputs, which the
    /// caller resumes as `run.resume` does (ADR 0102).
    Interrupted(RunId),
    /// Its Run ID names a finished Run of the same inputs, returned as it
    /// ended.
    Ended(RunStarted),
}

/// Why a start failed.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// The Run ID names a Run of other inputs.
    #[error("the Run ID `{run_id}` names a Run of other inputs")]
    Conflict {
        /// The Run ID.
        run_id: RunId,
        /// Each input that differs.
        differences: Vec<StartInput>,
    },
    /// Another engine holds the Run's writer lock.
    #[error("another engine holds the writer lock of `{run_id}`")]
    InUse {
        /// The Run ID.
        run_id: RunId,
        /// The Run's folder.
        folder: PathBuf,
    },
    /// This engine runs the Run already (ADR 0102).
    #[error("this engine runs `{run_id}` already")]
    Live {
        /// The Run ID.
        run_id: RunId,
        /// The Run's folder.
        folder: PathBuf,
    },
    /// The Run's folder is on a filesystem the engine keeps no run state
    /// on (ADR 0049).
    #[error("the folder of `{0}` is on {found}, which the engine keeps no run state on", found = .1.found)]
    FilesystemUnsupported(RunId, UnsupportedFolder),
    /// The Run's state cannot be read, created or written.
    #[error("the state of `{run_id}` is unavailable: {error}")]
    Unavailable {
        /// The Run ID.
        run_id: RunId,
        /// The Run's folder.
        folder: PathBuf,
        /// What failed.
        error: String,
    },
    /// A Limit that covers the Run has nothing left in its period (ADR
    /// 0041).
    #[error("a Limit on {} {} has nothing left", .0.scope.kind, .0.usage_kind)]
    LimitReached(Box<ReachedLimit>),
    /// A Limit flagged *must understand* that this engine cannot evaluate
    /// may cover the Run (ADR 0041).
    #[error("a Limit on {} cannot be evaluated by this engine", .0.scope.kind)]
    LimitNotUnderstood(Box<Limit>),
    /// The Daemon group's Lead Daemon (or local Group member named by a
    /// *group redirect* row) cannot be reached (ADR 0055).
    #[error("the Lead Daemon cannot be reached: {0}")]
    LeadUnreachable(String),
    /// The Run index refuses this engine: its format is of another major,
    /// or its lowest minor is newer than the engine (ADR 0098), so no Run
    /// starts.
    #[error("the Run index is {format} {found}, which this engine cannot use")]
    Format {
        /// The format's name.
        format: &'static str,
        /// The index's format version.
        found: String,
        /// What this engine makes of it.
        compatibility: Compatibility,
        /// The Product version to install, when its lowest minor refused
        /// this engine.
        install: Option<String>,
    },
    /// The engine drains (ADR 0049): it takes no Run.
    #[error("the engine drains and takes no Run")]
    Draining {
        /// The Run ID asked for, when the start named one.
        run_id: Option<RunId>,
    },
    /// This engine is discarding the Run of this Run ID: its discard holds
    /// its writer lock until it ends.
    #[error("the Run `{run_id}` is being discarded")]
    Discarding {
        /// The Run ID.
        run_id: RunId,
        /// Its folder.
        folder: PathBuf,
    },
    /// The Run's transition table refused the start, which only a bug in
    /// Goodfetch causes (ADR 0128).
    #[error("the start of `{run_id}` was refused: {message}")]
    Internal {
        /// The Run ID.
        run_id: RunId,
        /// The refused transition.
        message: String,
    },
    /// The Secret reference a start resolves, its key-encryption key's
    /// (`run_state.key_reference`), gave no value.
    #[error(transparent)]
    Secret(SecretError),
    /// The filesystem its run file would go to is at the `critical`
    /// storage level (ADR 0122).
    #[error("the filesystem of `{}` is at the critical storage level", .0.folder.display())]
    ResourcesExhausted(Box<StorageExhausted>),
    /// The registry has stopped.
    #[error("the engine's Runs have stopped")]
    Stopped,
    /// The composition refused the start's settings, such as a version of
    /// the Clean-up rules it cannot have (ADR 0047).
    #[error("the start was refused: {0}")]
    Refused(Box<CallError>),
    /// A start under the Run's ID changes a key fixed for the Run's life
    /// (ADRs 0102 and 0120).
    #[error("{0}")]
    FixedSetting(FixedSettingChanged),
}

/// A key fixed for a Run's life (`Setting::fixed_for_run`) that a start
/// under its Run ID or a resume gives another value than the Run began
/// with (ADRs 0102 and 0120): only a new Run takes it.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the Run `{run_id}` began with another `{key}`, which is fixed for its life")]
pub struct FixedSettingChanged {
    /// The Run.
    pub run_id: RunId,
    /// The key.
    pub key: &'static str,
    /// The layer that set the other value.
    pub layer: SettingsLayer,
}

/// A filesystem a Run needs at the `critical` storage level (ADR 0122).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageExhausted {
    /// The Run.
    pub run_id: RunId,
    /// The folder on that filesystem.
    pub folder: PathBuf,
    /// What the governor found of it.
    pub filesystem: Filesystem,
}

/// Emits one `storage_low` warning per affected low filesystem in `watched`
/// order, deduplicated by device within `sample` so folders sharing a device
/// emit one warning while separate low devices each keep their own across
/// resumes via `warn_once` (ADR 0122).
fn warn_low_storage_devices(
    warned_low: &mut BTreeSet<String>,
    run: &LiveRun,
    sample: &StorageSample,
    watched: &[&PathBuf],
) {
    let mut warned_devices = Vec::new();
    for folder in watched {
        let Some((index, filesystem)) = sample
            .filesystems
            .iter()
            .enumerate()
            .find(|(_, filesystem)| filesystem.folders.iter().any(|held| held == *folder))
        else {
            continue;
        };
        if filesystem.level < StorageLevel::Low || warned_devices.contains(&index) {
            continue;
        }
        warned_devices.push(index);
        let affected = RunStorage {
            level: filesystem.level,
            folder: folder.display().to_string(),
            free_bytes: filesystem.free,
        };
        if warned_low.insert(affected.folder.clone()) {
            let warning = storage_low(&affected);
            let (warnings, run_id) = (run.shared.warnings.clone(), run.identity.id().clone());
            run.identity.spawn(async move {
                if let Err(error) = warnings.warn_once(warning).await {
                    tracing::warn!(%error, %run_id, "the Run's `storage_low` warning was not kept");
                }
            });
        }
    }
}

/// The worst storage level in `sample` among the filesystems of `folders`,
/// breaking equal-level ties by lowest free space, then `folders` order.
fn worst<'a>(
    sample: &'a StorageSample,
    folders: &[&'a PathBuf],
) -> Option<(&'a PathBuf, &'a Filesystem)> {
    folders
        .iter()
        .copied()
        .filter_map(|folder| sample.of(folder).map(|filesystem| (folder, filesystem)))
        .fold(
            None,
            |worst: Option<(&PathBuf, &Filesystem)>, found| match worst {
                Some((_, kept))
                    if kept.level > found.1.level
                        || (kept.level == found.1.level && kept.free <= found.1.free) =>
                {
                    worst
                }
                _ => Some(found),
            },
        )
}

/// The engine's own folders the governor samples while the registry lives
/// (ADR 0122), and what each holds.
struct EngineFolders {
    /// The folder of the filesystem holding run state: the per-major
    /// folder, which holds the install database, in the per-install
    /// layout, the run folders' otherwise.
    run_state: PathBuf,
    /// The run folders' folder, which holds each Run's lock, its page
    /// bodies and its default Checkpoint in either layout.
    runs: PathBuf,
    /// The Goodfetch home, which holds the Usage ledger and the Politeness
    /// file.
    home: PathBuf,
    /// The temporary folder.
    temporary: PathBuf,
}

impl EngineFolders {
    /// Each folder the runtime's metrics give series of, with what it
    /// holds (ADR 0050).
    fn labelled(&self) -> [(SampledFolder, &PathBuf); 3] {
        [
            (SampledFolder::RunState, &self.run_state),
            (SampledFolder::Home, &self.home),
            (SampledFolder::Temp, &self.temporary),
        ]
    }

    /// Every folder sampled, each once.
    fn sampled(&self) -> Vec<PathBuf> {
        let mut sampled = Vec::new();
        for folder in [&self.run_state, &self.runs, &self.home, &self.temporary] {
            if !sampled.contains(folder) {
                sampled.push(folder.clone());
            }
        }
        sampled
    }

    /// The folders of the engine's essential writes, run state's first: no
    /// Run goes on while one's filesystem is at `critical`, so none starts
    /// and the Daemon is not ready (ADRs 0050 and 0122).
    fn essential(&self) -> Vec<PathBuf> {
        vec![self.run_state.clone(), self.home.clone()]
    }
}

/// The first of `folders` whose filesystem `governor` reads at `critical`
/// now, with it. It blocks: run it under a blocking policy.
pub(crate) fn critical_among(
    governor: &Governor,
    folders: impl IntoIterator<Item = PathBuf>,
) -> Option<(PathBuf, Filesystem)> {
    folders.into_iter().find_map(|folder| {
        let filesystem = governor
            .storage_at(&folder)
            .filter(Filesystem::is_critical)?;
        Some((folder, filesystem))
    })
}

/// Applies the observed `StorageLevel` of a Run's trace filesystem to its
/// [`RunTrace`] (ADRs 0031 and 0122): at `critical`, stops diagnostic tracing
/// with the `"no_trace"` mark and records the warning once without stopping the
/// Run; at `low`, pauses visual frames while keeping DOM snapshots and network
/// logs; at `normal`, resumes visual frames.
fn apply_trace_storage_level(
    run: &LiveRun,
    trace_folder: PathBuf,
    level: StorageLevel,
    clock: Clock,
) {
    if level == StorageLevel::Critical {
        let stopped_at = clock.point_in_time();
        if let Some(stopped_at_iso) = run
            .shared
            .trace
            .mark_stopped_for_storage(&trace_folder, stopped_at)
        {
            let trace = run.shared.trace.clone();
            let warnings = run.shared.warnings.clone();
            let state = run.state.clone();
            let run_id = run.identity.id().clone();
            run.identity.spawn(async move {
                let (info, stop_gap) = trace
                    .finish_stop_for_storage(trace_folder, stopped_at_iso)
                    .await;
                let warning = report::no_trace_warning(&info);
                if let Err(error) = warnings.warn_once(warning).await {
                    tracing::warn!(%error, %run_id, "the Run's `no_trace` warning was not kept");
                }
                let keep = trace.keep();
                let mark = info.to_no_trace_mark();
                if let Err(error) = state
                    .write(move |connection| {
                        run_trace::index::record_no_trace(connection, keep, &mark, stop_gap.as_ref())
                    })
                    .await
                {
                    tracing::warn!(%error, %run_id, "the Run's `no_trace` stop mark was not persisted");
                }
            });
        }
    } else {
        run.shared
            .trace
            .set_frames_stopped_for_low_storage(level == StorageLevel::Low);
    }
}

/// The `storage_low` warning of a Run whose worst filesystem is `storage`
/// (ADR 0122): its folder, its free space and what the Run sheds there.
/// The code of the warning a Run resumed after an unclean end hands over
/// when its reclaimed Slices may have been charged past what it used (ADR
/// 0138's note of #1926).
pub(crate) const LIMIT_MAY_BE_OVER_CHARGED: &str = "limit_may_be_over_charged";

/// Hands over [`LIMIT_MAY_BE_OVER_CHARGED`] once for `run`, resumed after an
/// unclean end, when an earlier run epoch charged a Limit in writes a power
/// cut could have taken: the reclaim then charged their Slices past its
/// journal, so a Limit may be over-charged, never under-charged.
async fn warn_over_charged(run: &LiveRun) {
    let epoch = run.state.epoch();
    let beyond = run
        .state
        .read(move |connection| slices::reclaimed_beyond(connection, epoch))
        .await;
    let message = match beyond {
        Ok(Some(slices::OverCharge::WholeSlices)) => "the Run ended uncleanly and its charges were answered before they were synced, in a Run-state batch or at a `run_state.batch.sync` other than `each`, so the Usage ledger charged the whole of its earlier Slices: its Limits may be over-charged by what it did not use of them".to_owned(),
        Ok(Some(slices::OverCharge::UpTo(requests))) => format!(
            "the Run ended uncleanly, so the Usage ledger charged its earlier Slices up to {requests} past what its journal held, for the requests that may have been in flight: its Limits may be over-charged by as much"
        ),
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, run_id = %run.identity.id(), "whether the Run's Limits may be over-charged could not be read");
            return;
        }
    };
    let warning = RunWarning {
        code: LIMIT_MAY_BE_OVER_CHARGED.to_owned(),
        message,
        sessions: Vec::new(),
        folder: None,
        path: None,
        details: None,
    };
    if let Err(error) = run.shared.warnings.warn_once(warning).await {
        tracing::warn!(%error, run_id = %run.identity.id(), "the Run's possible over-charge could not be handed over");
    }
}

fn storage_low(storage: &RunStorage) -> RunWarning {
    RunWarning {
        code: goodfetch_protocol::run::warning::STORAGE_LOW.to_owned(),
        message: format!(
            "The filesystem of `{}` had {} bytes free, below `storage.low_free`: the Run records no Run trace video, stores no new Response cache entry and skips its periodic Checkpoints there.",
            storage.folder, storage.free_bytes
        ),
        sessions: Vec::new(),
        folder: Some(storage.folder.clone()),
        path: None,
        details: None,
    }
}

/// What a live Run resolves its Secret references through, its data key
/// once unwrapped, and whether a field stored unsealed opens in it.
struct Keys {
    secrets: RunSecrets,
    key: Option<RunKey>,
    /// Whether the Run lists `security.field_encryption` as weakened, so
    /// that its fields may be stored unsealed: in any other Run, one is
    /// refused as a sealed field that does not open is.
    unsealed_open: bool,
}

/// A starting or resuming Run's Secret references and data key, before
/// its settings say whether a field stored unsealed opens in it.
struct Unlocked {
    secrets: RunSecrets,
    key: Option<RunKey>,
}

impl Unlocked {
    /// Its keys in a Run whose report lists `weakened` as weakened.
    fn keys(self, weakened: &[WeakenedSetting]) -> Keys {
        Keys {
            secrets: self.secrets,
            key: self.key,
            unsealed_open: weakened
                .iter()
                .any(|setting| setting.key == SECURITY_FIELD_ENCRYPTION.name),
        }
    }
}

/// The same read supplies the settings, recording and wrapped key. Live
/// state allows a product-aware settings check, never a new writer.
enum ResumeRead {
    Live {
        inputs: String,
        fixed_settings: String,
    },
    Stored(Box<checkpoint::Held>),
}

impl ResumeRead {
    fn decode(self) -> Option<RecordedResume> {
        let (inputs, fixed_settings) = match &self {
            Self::Live {
                inputs,
                fixed_settings,
            } => (inputs, fixed_settings),
            Self::Stored(held) => (&held.inputs, &held.fixed_settings),
        };
        let (recipe, recording) = parse_recorded_inputs(inputs)?;
        let fixed = FixedSettings::read(fixed_settings)?;
        Some(RecordedResume {
            settings: ResumeSettings { recipe, fixed },
            recording,
            source: self,
            ready: Ok(()),
        })
    }
}

/// The Run state selected before checking its fixed settings and recording.
pub struct RecordedResume {
    /// Settings to resolve under the caller's authority.
    pub(crate) settings: ResumeSettings,
    /// The Response recording to verify against those effective settings.
    pub(crate) recording: Option<Value>,
    /// An omitted Mask replacement matters only to a new writer.
    pub(crate) ready: Result<(), CallError>,
    source: ResumeRead,
}

impl RecordedResume {
    /// The start's saved Response recording for the strict replay check.
    pub fn recording(&self) -> Option<&Value> {
        self.recording.as_ref()
    }
}

/// Why a Run has no data key.
#[derive(Debug, thiserror::Error)]
pub enum RunKeyError {
    /// The key-encryption key gave no value.
    #[error(transparent)]
    Secret(#[from] SecretError),
    /// The data key could not be made.
    #[error(transparent)]
    Key(#[from] KeyError),
    /// The wrapped data key could not be written.
    #[error(transparent)]
    State(#[from] RunStateError),
}

/// Why the Run index could not be listed.
#[derive(Debug, thiserror::Error)]
pub enum ListError {
    /// The registry has stopped.
    #[error("the engine's Runs have stopped")]
    Stopped,
    /// The Run index's marker refuses this engine (ADRs 0066 and 0098).
    #[error("the Run index is {format} {found}, which this engine cannot read")]
    Format {
        /// The format's name.
        format: &'static str,
        /// The index's version.
        found: String,
        /// What this engine makes of it.
        compatibility: Compatibility,
        /// The Product version to install, when its lowest minor refused
        /// this engine.
        install: Option<String>,
    },
    /// The Run index cannot be read.
    #[error("the Run index cannot be read: {0}")]
    Unreadable(String),
}

impl From<RunStateError> for ListError {
    fn from(error: RunStateError) -> Self {
        match error {
            RunStateError::Format {
                format,
                found,
                compatibility,
                install,
            } => Self::Format {
                format,
                found,
                compatibility,
                install,
            },
            other => Self::Unreadable(other.to_string()),
        }
    }
}

/// Why a Run could not be finished or aborted.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// No Run has this Run ID.
    #[error("no Run has the Run ID `{0}`")]
    NotFound(RunId),
    /// Another engine held the Run's writer lock through every retry, and
    /// the owner the Run index names did not take the action.
    #[error("another engine holds the writer lock of `{run_id}`")]
    Busy {
        /// The Run ID.
        run_id: RunId,
        /// The Run's folder.
        folder: PathBuf,
    },
    /// The action came forwarded to this engine as the Run's owner, and
    /// this engine does not own it.
    #[error("this engine does not own the Run `{0}`")]
    NotOwned(RunId),
    /// The Run needs a Product this engine is not, so it does not take its
    /// writer role (ADR 0098).
    #[error("the Run `{run_id}` needs {needs:?}")]
    NotInProduct {
        /// The Run ID.
        run_id: RunId,
        /// The Product it needs.
        needs: Product,
    },
    /// The Run's folder is on a filesystem the engine keeps no run state
    /// on (ADR 0049).
    #[error("the folder of `{0}` is on {found}, which the engine keeps no run state on", found = .1.found)]
    FilesystemUnsupported(RunId, UnsupportedFolder),
    /// The Run's state cannot be read or written.
    #[error("the state of `{run_id}` is unavailable: {error}")]
    Unavailable {
        /// The Run ID.
        run_id: RunId,
        /// The Run's folder.
        folder: PathBuf,
        /// What failed.
        error: String,
    },
    /// Another engine holds the Run's writer lock.
    #[error("another engine holds the writer lock of `{run_id}`")]
    InUse {
        /// The Run ID.
        run_id: RunId,
        /// The Run's folder.
        folder: PathBuf,
    },
    /// The Run's state or Checkpoint is of a format version this engine
    /// cannot read (ADR 0066).
    #[error("the state of `{run_id}` is {format} {found}, which this engine cannot read")]
    Format {
        /// The Run ID.
        run_id: RunId,
        /// The format's name.
        format: &'static str,
        /// The file's version.
        found: String,
        /// What this engine makes of it.
        compatibility: Compatibility,
        /// The Product version to install, when a shared store's lowest
        /// minor refused this engine (ADR 0098).
        install: Option<String>,
    },
    /// The Run is bound to another machine (ADR 0056).
    #[error("the Run `{0}` is bound to another machine")]
    BoundToMachine(RunId),
    /// The Checkpoint a resume gave stands behind the Run's run file here,
    /// and the resume did not ask to roll back; nothing changed (ADR 0002's
    /// note of #2322).
    #[error("the Checkpoint of `{}` is behind its run file here", .0.run_id)]
    Behind(Behind),
    /// A third-party Plugin recorded in the Run's state changed digest before
    /// the resume and was not named in `accept_plugin_change` (ADR 0033).
    #[error("the third-party Plugin `{}` of `{}` changed digest", .0.plugin, .0.run_id)]
    PluginChanged(PluginChanged),
    /// An SDK handler recorded in the Run's state is no longer registered on
    /// the resuming Connection (ADR 0104).
    #[error("SDK handler `{handler}` used by Run `{run_id}` is not registered")]
    MissingSdkHandler {
        /// The Run ID being resumed.
        run_id: RunId,
        /// The missing SDK handler's name.
        handler: String,
    },
    /// Its kind's [`Driving::reopen_check`] refused a reopen no start
    /// under the Run's ID declared again, with the error it carries.
    #[error("the reopen was refused: {0}")]
    ReopenRefused(Box<CallError>),
    /// A Checkpoint could not be written (ADR 0116); no file is left.
    #[error("a Checkpoint of `{run_id}` could not be written: {message}")]
    WriteFailed {
        /// The Run ID.
        run_id: RunId,
        /// The Run's folder.
        folder: PathBuf,
        /// Why, as `io::ErrorKind`'s name in `snake_case`.
        reason: &'static str,
        /// The OS's own name for it, when known.
        os_code: Option<&'static str>,
        /// What failed.
        message: String,
    },
    /// A Run trace copy could not be written (ADRs 0116 and 0122); no file is
    /// left.
    #[error("a Run trace copy of `{run_id}` could not be written: {message}")]
    TraceWriteFailed {
        /// The Run ID.
        run_id: RunId,
        /// The destination folder on the failing or `critical` filesystem.
        folder: PathBuf,
        /// Why, as `io::ErrorKind`'s name in `snake_case`.
        reason: &'static str,
        /// The OS's own name for it, when known.
        os_code: Option<&'static str>,
        /// What failed.
        message: String,
    },
    /// The Run's transition table refused what was asked, which only a
    /// bug in Goodfetch causes (ADR 0128).
    #[error("an action on `{run_id}` was refused: {message}")]
    Internal {
        /// The Run ID.
        run_id: RunId,
        /// The refused transition.
        message: String,
    },
    /// The engine drains (ADR 0049): it resumes no Run.
    #[error("the engine drains and resumes no Run")]
    Draining(RunId),
    /// The key-encryption key of a Run's data key gave no value, as a
    /// resume resolved it.
    #[error("the key-encryption key of `{run_id}` gave no value: {error}")]
    Secret {
        /// The Run ID.
        run_id: RunId,
        /// The resolution's failure.
        error: Box<SecretError>,
    },
    /// The key-encryption key `run_state.key_reference` names does not
    /// open the Run's data key.
    #[error("the key-encryption key `{reference}` does not open the data key of `{run_id}`")]
    KeyMismatch {
        /// The Run ID.
        run_id: RunId,
        /// The reference the resume resolved.
        reference: SecretReference,
        /// The reference of the key that wrapped the data key.
        wrapped_by: String,
    },
    /// A filesystem the Run needs is at the `critical` storage level (ADR
    /// 0122).
    #[error("the filesystem of `{}` is at the critical storage level", .0.folder.display())]
    ResourcesExhausted(Box<StorageExhausted>),
    /// This engine still runs the Run, so it is not discarded.
    #[error("the Run `{0}` is live")]
    Live(RunId),
    /// The Run has no live writer and has not ended, so it has no report
    /// (ADR 0102).
    #[error("the Run `{0}` is interrupted")]
    Interrupted(RunId),
    /// This engine is discarding the Run: its discard holds its writer
    /// lock until it ends, and nothing of it is read meanwhile.
    #[error("the Run `{run_id}` is being discarded")]
    Discarding {
        /// The Run ID.
        run_id: RunId,
        /// Its folder.
        folder: PathBuf,
    },
    /// The engine that works the Run answered a read forwarded to it with
    /// this failure (ADR 0102).
    #[error("the Run's owner answered `{}`", .0.data.code)]
    Forwarded(Box<ErrorObject>),
    /// A selected `run.stop` failed atomic continuity verification at the
    /// applying owner (ADR 0081): the Run was replaced or lacks continuity
    /// proof.
    #[error("the Run `{run_id}` no longer matches the selected Run instance")]
    ContinuityMismatch {
        /// The Run ID.
        run_id: RunId,
        /// Why continuity failed.
        reason: RunConflictReason,
    },
    /// The resume's settings change a key fixed for the Run's life (ADRs
    /// 0102 and 0120).
    #[error("{0}")]
    FixedSetting(#[from] FixedSettingChanged),
    /// The registry has stopped.
    #[error("the engine's Runs have stopped")]
    Stopped,
}

impl RunError {
    /// What the Run's table refusing an event to `run_id` in `folder`
    /// answers: `run_in_use` when another writer holds it, an internal
    /// error, logged at `error`, when only a bug causes it.
    fn refused(run_id: &RunId, folder: &Path, refused: InvalidRunTransition) -> Self {
        let refused = refused.logged();
        match refused.refusal {
            transition::Refusal::Program(code) if code == RUN_IN_USE.name => Self::InUse {
                run_id: run_id.clone(),
                folder: folder.to_owned(),
            },
            transition::Refusal::Program(_) | transition::Refusal::Internal => Self::Internal {
                run_id: run_id.clone(),
                message: refused.to_string(),
            },
        }
    }

    /// The failure of a Run's state or Checkpoint as read or written for
    /// `run_id` in `folder`.
    fn of_state(run_id: &RunId, folder: &Path, error: RunStateError) -> Self {
        match error {
            RunStateError::Format {
                format,
                found,
                compatibility,
                install,
            } => Self::Format {
                run_id: run_id.clone(),
                format,
                found,
                compatibility,
                install,
            },
            RunStateError::FilesystemUnsupported(refused) => {
                Self::FilesystemUnsupported(run_id.clone(), refused)
            }
            other => Self::Unavailable {
                run_id: run_id.clone(),
                folder: folder.to_owned(),
                error: other.to_string(),
            },
        }
    }

    /// The failure of a Checkpoint written for `run_id` in `folder`.
    fn of_write(run_id: &RunId, folder: &Path, error: WriteError) -> Self {
        match error {
            WriteError::Storage {
                reason,
                os_code,
                message,
            } => Self::WriteFailed {
                run_id: run_id.clone(),
                folder: folder.to_owned(),
                reason,
                os_code,
                message,
            },
            WriteError::Source(error) => Self::of_state(run_id, folder, error),
        }
    }
}

/// What a progress read follows: a live Run's changes, or none for one
/// this engine does not run, its reader, its composition's parts and the
/// engine's clock.
struct Followed {
    changes: Option<watch::Receiver<Progressing>>,
    reader: RunReader,
    parts: Vec<Arc<dyn ProgressPart>>,
    clock: Clock,
}

/// What a report snapshot of a live or ended Run reads from committed state
/// without taking its writer lock (ADR 0139).
struct ReportSnapshot {
    reader: RunReader,
    parts: Vec<Arc<dyn ReportPart>>,
    charging: Option<RunCharging>,
    checkpoint: Option<Checkpoint>,
    no_trace: Option<run_trace::TraceStopped>,
    masks: Masks,
    clock: Clock,
}

/// Where a forwarded call on a Run this engine does not run looks for the
/// engine that does (ADRs 0031 and 0102).
struct Located {
    folder: PathBuf,
    index: RunIndex,
    reached_at: Option<RunOwner>,
    forwarder: Arc<dyn Forwarder>,
    tasks: Arc<TaskOwner>,
}

/// What an abort waits for: a Run this engine ends, or one whose writer
/// role it takes.
enum Waiting {
    Report(watch::Receiver<Option<Ended>>),
    TakeOver(oneshot::Receiver<Result<RunReport, RunError>>),
}

/// A handle waiting for the ending report of a Run owned or ended by this
/// engine.
pub(crate) struct LocalReport(watch::Receiver<Option<Ended>>);

impl LocalReport {
    /// Waits for the local Run's ending report.
    pub(crate) async fn wait(self) -> Result<RunReport, RunError> {
        wait_for(self.0).await
    }
}

/// What a queued [`Runs::stop_at_safe_point`] waits on once the registry has
/// handled the command.
pub(crate) enum SafeStop {
    /// The Run is live or ended in this engine: default `run.stop` waits under
    /// this Run's resolved `timeout.close` and stop-phase watch (#3537).
    Local {
        /// The local ending report watcher.
        report: LocalReport,
        /// Resolved settings of the local Run, if still running, for
        /// `timeout.close`.
        settings: Option<Resolved>,
        /// Stop-phase watch of the local Run, if still running.
        phase: Option<watch::Receiver<StopPhase>>,
    },
    /// The Run is not live or ended in this engine (forwarded to its live
    /// owner or taken over locally): the owner enforces the Run's own
    /// `timeout.close` and `#3537` Effect settlement.
    Remote(oneshot::Receiver<Result<RunReport, RunError>>),
}

/// A safe-point stop queued synchronously by [`Runs::stop_at_safe_point`]
/// (#1743).
pub struct Stopping {
    answered: oneshot::Receiver<Result<SafeStop, RunError>>,
}

impl Stopping {
    /// Waits for the Run report without applying a default `timeout.close`.
    ///
    /// # Errors
    ///
    /// As [`Runs::stop_at_safe_point`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future ends only the wait; the stop was already queued.
    pub async fn wait(self) -> Result<RunReport, RunError> {
        match self.resolve().await? {
            SafeStop::Local { report, .. } => report.wait().await,
            SafeStop::Remote(taken) => taken.await.map_err(|_| RunError::Stopped)?,
        }
    }

    /// Resolves whether the queued stop is handled locally or remotely.
    ///
    /// # Errors
    ///
    /// `Stopped` when the registry has stopped, or any immediate registry
    /// error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future ends only the wait; the stop was already queued.
    pub(crate) async fn resolve(self) -> Result<SafeStop, RunError> {
        self.answered.await.map_err(|_| RunError::Stopped)?
    }
}

/// How a Run's driver ends it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ending {
    /// Its work is done: `finished`, `complete` unless the driver gives
    /// reasons part of it was not, such as requests a site held unsent
    /// further away than the Run waits (ADR 0118) or URLs a bound or a cap
    /// refused (ADRs 0093 and 0120): the Run then takes the worst
    /// Completeness they give (ADR 0029), each listed in its report.
    Finished(Vec<CompletenessReason>),
    /// An error in the engine ended it: `failed`, the calls that end it
    /// raising `error` (ADR 0102).
    Failed(EndingError),
    /// It reached the safe point a stop asked for: `stopped`, for the
    /// reason [`RunIdentity::stopping`] gave.
    Stopped(StopReason),
}

/// A reason a finished Run's results do not cover its scope (ADRs 0029
/// and 0102): the Completeness it gives the Run, `incomplete` or
/// `unverified`, and the reason its report lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletenessReason {
    /// What it makes the Run.
    pub completeness: Completeness,
    /// Why, as the Run's report states it.
    pub reason: AxisReason,
}

impl CompletenessReason {
    /// `reason`, which leaves the Run `incomplete`.
    pub fn incomplete(reason: AxisReason) -> Self {
        Self {
            completeness: Completeness::Incomplete,
            reason,
        }
    }
}

/// Why a Run ends.
#[derive(Clone, Debug)]
enum End {
    Finished(Vec<CompletenessReason>),
    Failed(EndingError),
    Stopped(StopReason),
    /// Its run file's writer panicked (ADR 0148): its end cannot be written,
    /// so it stops its tasks, drops its lock, and is left interrupted.
    WriterPanicked,
}

/// Sends a live Run's ending to the registry's loop (`end::EndSender`).
struct CommandEndSender(mpsc::Sender<Command>);

impl end::EndSender for CommandEndSender {
    fn send_end<'a>(
        &'a self,
        origin: Arc<end::Origin>,
        ending: Ending,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let end = match ending {
            Ending::Finished(reasons) => End::Finished(reasons),
            Ending::Failed(error) => End::Failed(error),
            Ending::Stopped(reason) => End::Stopped(reason),
        };
        Box::pin(async move {
            let _ = self.0.send(Command::End(origin, end)).await;
        })
    }
}

impl End {
    /// The event of the Run's table it is.
    fn event(&self) -> RunEvent {
        match self {
            Self::Finished(_) => RunEvent::Finish,
            Self::Failed(_) | Self::WriterPanicked => RunEvent::Fail,
            Self::Stopped(reason) => match reason {
                StopReason::Abort { .. } => RunEvent::Abort,
                StopReason::Pause => RunEvent::Pause,
                StopReason::Migrate => RunEvent::Migrate,
                StopReason::Timeout => RunEvent::Timeout,
                StopReason::Limit(_) => RunEvent::Limit,
                StopReason::LimitNotUnderstood(_) => RunEvent::LimitNotUnderstood,
                StopReason::LeadUnreachable => RunEvent::LeadUnreachable,
                StopReason::Drain => RunEvent::Drain,
                StopReason::EngineLost => RunEvent::EngineLost,
                StopReason::EnginePanicked => RunEvent::EnginePanicked,
                StopReason::Resources { .. } => RunEvent::ResourcesExhausted,
                StopReason::Unknown(member) => {
                    tracing::warn!(
                        tag = %member.tag(),
                        "unrecognized stop reason reached Run lifecycle; treating as Abort stop event"
                    );
                    RunEvent::Abort
                }
                other => {
                    tracing::warn!(
                        reason = ?other,
                        "unmapped StopReason variant reached Run lifecycle; treating as Abort stop event"
                    );
                    RunEvent::Abort
                }
            },
        }
    }
}

/// Why the engine stops every live Run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cause {
    /// A drain was asked for, or an Attached engine's program went away.
    Asked,
    /// A part every Run shares panicked (ADR 0148): each Run's report
    /// carries the warning `engine_panicked`.
    Panic,
}

/// Why the engine drains.
#[derive(Clone, Debug)]
enum DrainCause {
    /// A drain was asked for: each Run waits for its declared Effects'
    /// bodies whose owners still hold, never past `effects_by`. Runs in
    /// `exclude` (e.g. emptied Partition Runs finishing naturally after a
    /// fenced domain handoff, ADR 0054) are waited for without sending
    /// `StopReason::Drain`.
    Asked {
        effects_by: Instant,
        exclude: BTreeSet<RunId>,
    },
    /// A part every Run shares panicked (ADR 0148): each Run stops at
    /// once, its report carrying the warning `engine_panicked`.
    Panic,
}

/// What the registry is asked. The channel's blocks hold 32 commands
/// each, of the largest one's size, so the two that carry a Run's whole
/// start or report box it: each is sent once per Run. A command that ends
/// a Run, or waits for its end, carries the raw mark of the raw call that
/// sent it (ADR 0099), none for a generated call's.
/// Payload carried by [`Command::Start`] from [`Runs::start_reported`] to
/// [`Registry::start`].
struct StartRequest {
    start: Start,
    clean_up_published_at: Option<SystemTime>,
    extra_limit_scopes: Vec<LimitScope>,
    secrets: RunSecrets,
    link: Link,
}

/// Client connection context attached to a Run start or resume command.
#[derive(Clone, Copy)]
struct ClientConnection {
    connection: Option<ConnectionId>,
    behind_gateway: bool,
}

/// Payload carried by [`Command::Resume`] from [`Runs::resume_staged`] to
/// [`Registry::resume`].
struct ResumeRequest {
    resume: Resume,
    link: Link,
    unlocked: Unlocked,
    source: ResumeRead,
    ready: Result<(), CallError>,
}

enum Command {
    Start(
        Box<StartRequest>,
        ClientConnection,
        oneshot::Sender<Result<Started, StartError>>,
    ),
    Finish(
        RunId,
        Letting,
        Option<RawMark>,
        oneshot::Sender<Result<watch::Receiver<Option<Ended>>, RunError>>,
    ),
    ProgressMessage(
        RunId,
        ProgressMessage,
        oneshot::Sender<Result<RunProgress, RunError>>,
    ),
    Abort(
        RunId,
        Aborter,
        Forwarded,
        Option<RawMark>,
        oneshot::Sender<Result<Waiting, RunError>>,
    ),
    End(Arc<end::Origin>, End),
    /// One of the Run's own tasks or its run file's writer panicked (ADR 0148).
    Panicked(Arc<end::Origin>),
    Uses(RunId, Product),
    Ended(RunId, Box<Ended>),
    StopAll(Cause, oneshot::Sender<Vec<watch::Receiver<Option<Ended>>>>),
    StopConnection(ConnectionId, oneshot::Sender<ConnectionEnded>),
    Outlive(ConnectionId),
    SetSdkHandlers(Option<ConnectionId>, SdkHandlers),
    SdkHandlers(Option<ConnectionId>, oneshot::Sender<Option<SdkHandlers>>),
    LiveCount(oneshot::Sender<usize>),
    LivePlugins(oneshot::Sender<Vec<(RunId, Arc<RunPlugins>)>>),
    Health(oneshot::Sender<RegistryHealth>),
    Folder(RunId, oneshot::Sender<PathBuf>),
    Governor(oneshot::Sender<Governor>),
    Live(RunId, oneshot::Sender<Result<RunParts, RunError>>),
    Checkpoint(
        RunId,
        Option<PathBuf>,
        oneshot::Sender<Result<Checkpoint, RunError>>,
    ),
    Checkpointed(RunId, Box<Checkpoint>),
    Stop(
        RunId,
        StopReason,
        Option<PathBuf>,
        Option<RawMark>,
        oneshot::Sender<Result<watch::Receiver<Option<Ended>>, RunError>>,
    ),
    Resume(
        Box<ResumeRequest>,
        ClientConnection,
        oneshot::Sender<Result<Resumed, RunError>>,
    ),
    ReadResume(
        RunId,
        Option<PathBuf>,
        oneshot::Sender<Result<ResumeRead, RunError>>,
    ),
    Machine(oneshot::Sender<Result<String, RunError>>),
    GenerateId(oneshot::Sender<RunId>),
    SafeStop(
        RunId,
        StoppedBy,
        StopTimeout,
        Option<RunInstance>,
        Option<RawMark>,
        oneshot::Sender<Result<SafeStop, RunError>>,
    ),
    Reader(RunId, oneshot::Sender<Result<RunReader, RunError>>),
    Progress(RunId, oneshot::Sender<Result<Followed, RunError>>),
    ReportSnapshot(RunId, oneshot::Sender<Result<ReportSnapshot, RunError>>),
    Locate(RunId, oneshot::Sender<Result<Option<Located>, RunError>>),
    Index(oneshot::Sender<RunIndex>),
    Discard(RunId, oneshot::Sender<Result<(), RunError>>),
    Edit(RunId, oneshot::Sender<Result<edit::Editing, RunError>>),
    Discarded(Box<Erased>, oneshot::Sender<Result<(), RunError>>),
    Drain(
        DrainCause,
        oneshot::Sender<Vec<watch::Receiver<Option<Ended>>>>,
    ),
    Storage(Arc<StorageSample>),
    StorageFailed(PathBuf),
    RunStorage(RunId, RunStorageAction),
    LastResort(LastResort),
    /// A browser left `PageHold::Person` (ADR 0040): re-check active memory
    /// last-resort.
    PersonHoldReleased,
    /// The disk work beside the registry of the Run it names, or of none,
    /// ended (`beside`).
    Done(Option<RunId>),
    /// A decision that work beside the registry hands it (`opening`).
    Decide(Box<Decision>),
}

/// Inputs that build a resumed Run's [`LiveRun`] inside the registry loop.
struct NewResumedRun {
    run_id: RunId,
    kind: RunKind,
    state: RunState,
    connection: Option<ConnectionId>,
    behind_gateway: bool,
    settings: Option<RunSettings>,
    tags: Tags,
    recipe: Option<crate::settings::RunRecipe>,
    strict_replay: bool,
    keys: Keys,
    extra_limit_scopes: Vec<LimitScope>,
    run_instance: Option<RunInstance>,
    initial_trace_seq: u64,
    initial_trace_storage: Option<StorageLevel>,
    trace_resume: run_trace::TraceResumeInit,
}

/// Inputs that build a resumed Run's [`Live`] entry inside the registry loop.
struct PrepareResumedLive {
    run_id: RunId,
    run: LiveRun,
    let_finish: watch::Sender<bool>,
    folder: PathBuf,
    recorded: Recorded,
    fixed_settings: String,
    weakened: Vec<WeakenedSetting>,
    progress_message: Option<ProgressMessage>,
    writer: Arc<TaskOwner>,
    lock: File,
    connection: Option<ConnectionId>,
    lifecycle: Lifecycle,
}

/// What a [`Decision::PrepareStarted`] or [`Decision::PrepareResumedLive`] returns.
struct PreparedLive {
    live: Live,
    row: RunIndexRow,
    index: RunIndex,
    events: Events,
}

#[derive(Clone, Copy)]
struct LiveTimers {
    timeout: Option<Duration>,
    interval: Option<Duration>,
}

struct ResumeHostCheck {
    machine: Option<String>,
    critical: Option<(PathBuf, Filesystem)>,
}

struct RunPluginsArgs<'a> {
    secrets: &'a RunSecrets,
    identity: &'a RunIdentity,
    owner: &'a Arc<TaskOwner>,
    charging: &'a RunCharging,
    warnings: &'a ReportWarnings,
    trace: &'a run_trace::RunTrace,
    state: &'a RunState,
    sdk_handlers: Option<SdkHandlers>,
    behind_gateway: bool,
}

/// A typed decision that work beside the registry hands the loop, always
/// handled with [`Reach::Never`] so the busy Run never waits behind itself.
enum Decision {
    WatchConfiguredFolders(Vec<(StorageHolds, PathBuf)>),
    ProgressMessage {
        run_id: RunId,
        message: ProgressMessage,
        answer: oneshot::Sender<Option<(RunIndexRow, Progress)>>,
    },
    TakeCheckpoint {
        run_id: RunId,
        location: Option<PathBuf>,
        lifecycle: Lifecycle,
        answer: oneshot::Sender<Result<Checkpoint, RunError>>,
    },
    MachineRead {
        root: PathBuf,
        read: Result<String, String>,
    },
    Forget {
        run_id: RunId,
        answer: oneshot::Sender<()>,
    },
    CheckFound {
        run_id: RunId,
        declared: Box<opening::Declared>,
        found: Box<Found>,
        answer: oneshot::Sender<Result<opening::FoundRun, StartError>>,
    },
    ReportOf {
        run_id: RunId,
        answer: oneshot::Sender<Reply<Result<watch::Receiver<Option<Ended>>, RunError>>>,
    },
    MayResume {
        request: Box<opening::MayResumeRequest>,
        answer: oneshot::Sender<(Result<Option<Lifecycle>, RunError>, checkpoint::Held)>,
    },
    SdkHandlers {
        connection: Option<ConnectionId>,
        answer: oneshot::Sender<Option<SdkHandlers>>,
    },
    ReopenCheck {
        kind: RunKind,
        answer: oneshot::Sender<Option<ReopenCheck>>,
    },
    ForgetEnded {
        run_id: RunId,
        answer: oneshot::Sender<Option<goodfetch_protocol::run::RedoneReport>>,
    },
    PrepareStarted {
        activation: Box<opening::StartedActivation>,
        answer: oneshot::Sender<PreparedLive>,
    },
    NewResumedRun {
        params: Box<NewResumedRun>,
        answer: oneshot::Sender<(LiveRun, watch::Sender<bool>, Arc<TaskOwner>)>,
    },
    PrepareResumedLive {
        params: Box<PrepareResumedLive>,
        answer: oneshot::Sender<PreparedLive>,
    },
    WentLive {
        live: Box<Live>,
        timeout: Option<Duration>,
        interval: Option<Duration>,
        answer: oneshot::Sender<LiveRun>,
    },
}

/// Per-Run storage action on [`Command::RunStorage`] (ADR 0122).
enum RunStorageAction {
    WatchEssential(PathBuf, StorageHolds, oneshot::Sender<bool>),
    Failed(PathBuf, oneshot::Sender<()>),
}

impl Command {
    /// Which calls it waits behind while a Run's disk work goes beside the
    /// registry (`beside`): a call on a Run behind that Run's, a drain or
    /// a stop of every Run behind every Run's, and a report of what no call
    /// on a Run changes behind none.
    fn reach(&self) -> Reach {
        match self {
            Self::Start(request, ..) => match &request.start.run_id {
                Some(run_id) => Reach::Run(run_id.clone()),
                None => Reach::InOrder,
            },
            Self::Resume(request, ..) => Reach::Run(request.resume.run_id.clone()),
            Self::End(origin, _) | Self::Panicked(origin) => Reach::Run(origin.run_id.clone()),
            Self::Finish(run_id, ..)
            | Self::ProgressMessage(run_id, ..)
            | Self::Abort(run_id, ..)
            | Self::Uses(run_id, _)
            | Self::Live(run_id, _)
            | Self::Checkpoint(run_id, ..)
            | Self::Stop(run_id, ..)
            | Self::ReadResume(run_id, ..)
            | Self::SafeStop(run_id, ..)
            | Self::Reader(run_id, _)
            | Self::Progress(run_id, _)
            | Self::ReportSnapshot(run_id, _)
            | Self::Locate(run_id, _)
            | Self::Discard(run_id, _)
            | Self::Edit(run_id, _)
            | Self::RunStorage(run_id, _) => Reach::Run(run_id.clone()),
            Self::Outlive(_) | Self::SetSdkHandlers(..) | Self::SdkHandlers(..) => Reach::InOrder,
            Self::Drain(..) | Self::StopAll(..) | Self::StopConnection(..) => Reach::Every,
            Self::Ended(..)
            | Self::Checkpointed(..)
            | Self::Discarded(..)
            | Self::LiveCount(_)
            | Self::LivePlugins(_)
            | Self::Health(_)
            | Self::Folder(..)
            | Self::Governor(_)
            | Self::Machine(_)
            | Self::GenerateId(_)
            | Self::Index(_)
            | Self::Storage(_)
            | Self::StorageFailed(_)
            | Self::LastResort(_)
            | Self::PersonHoldReleased
            | Self::Done(_)
            | Self::Decide(_) => Reach::Never,
        }
    }
}

/// What the registry answers about the engine's health (ADR 0050): whether
/// it drains, the folder its run folders go in, and the folders of its
/// essential writes, whose filesystems readiness reads afresh.
pub(crate) struct RegistryHealth {
    /// Whether the engine drains, taking no Run (ADR 0049).
    pub(crate) draining: bool,
    /// The folder of the run folders.
    pub(crate) folder: PathBuf,
    /// Whether the Resource governor is at its last resort (ADR 0040).
    pub(crate) governor_last_resort: bool,
    /// The folders of the essential writes: run state's and the Goodfetch
    /// home (ADR 0122).
    pub(crate) essential: Vec<PathBuf>,
    /// What reads their filesystems now.
    pub(crate) governor: Governor,
}

/// Whether a wait for a Run's end lets it finish (ADR 0102): `run.finish`
/// does, `crawl.serve` only waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Letting {
    /// It lets the Run finish: a Run its program drives ends at once, and
    /// its driver is told, which a keep-alive crawl waits for.
    Finish,
    /// It only waits for the end.
    Wait,
}

/// Whether an abort came forwarded from another engine, which counts on
/// this one to own the Run (ADR 0031).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forwarded {
    /// A Client asked this engine.
    No,
    /// Another engine forwarded it to this one as the Run's owner.
    Yes,
}

/// Who aborts a Run, and whom a person's Client acts for (ADRs 0031 and
/// 0113): the abort's stop reason, which the calls it cancels name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Aborter {
    by: StoppedBy,
    person: Option<String>,
}

impl Aborter {
    /// `by`, naming no person.
    pub fn by(by: StoppedBy) -> Self {
        Self { by, person: None }
    }

    /// A person, through a Client that acts for `person`.
    pub fn person(person: String) -> Self {
        Self {
            by: StoppedBy::Person,
            person: Some(person),
        }
    }

    /// Who aborts.
    pub fn stopped_by(&self) -> StoppedBy {
        self.by
    }

    /// The abort's stop reason.
    pub fn reason(&self) -> StopReason {
        StopReason::Abort {
            by: self.by,
            person: self.person.clone(),
        }
    }
}

/// The Connection of a Daemon a Run belongs to (ADR 0078): its end stops
/// the Runs it started.
pub(crate) type ConnectionId = u64;

/// The engine's Runs: a handle to its registry, which any task may clone.
#[derive(Clone)]
pub struct Runs {
    commands: mpsc::Sender<Command>,
    /// What the engine gives its Runs.
    engine: EngineContext,
    /// The engine's identity (Product, version, and install channel).
    engine_identity: crate::product::Identity,
    connection: Option<ConnectionId>,
    /// Whether this handle's Connection sits behind Goodfetch Cloud's gateway
    /// (ADR 0096).
    behind_gateway: Arc<crate::sync::AtomicBool>,
    /// The Client of the Connection this handle serves, which answers `caller:`
    /// Secret references for Runs started or resumed through it (ADR 0092).
    caller: Option<crate::client::Client>,
    limits: Arc<Limits>,
    /// The Secret-provider driver, which each Run resolves through.
    secrets: Secrets,
    /// The composition's Clean-up rules, which choose the version each new
    /// Run holds to (ADR 0047), if it has any.
    clean_up: Option<Arc<CleanUpRules>>,
    /// The switchable controls each new Run reports.
    controls: Arc<Controls>,
    /// The runtime's metrics.
    metrics: Metrics,
    /// What the composition's areas add to `config.explain` for a live Run.
    explain_parts: Arc<[Arc<dyn ExplainPart>]>,
    /// Readers that recover extra [`LimitScope`]s stored in a Run's run file.
    limit_scope_readers: Arc<[crate::run_state::LimitScopeReader]>,
    /// The gates the composition passes in, if any.
    gates: Option<Arc<dyn Gates>>,
    /// The owner of the registry's own task, whose panic stops the engine
    /// at once (ADR 0148).
    registry: Arc<TaskOwner>,
    /// How many Runs are live, as the registry last said.
    live: watch::Receiver<usize>,
    /// How many live Runs are Collie-named Recipe runs (ADR 0096), checked
    /// lock-free on the E1 JSON-RPC dispatch path so non-Recipe traffic pays
    /// a single atomic load.
    collie_recipes: Arc<crate::sync::AtomicU64>,
    /// The per-user Politeness file/store shared across Runs and read-only operations.
    politeness: Arc<SharedPoliteness>,
    /// Becomes `true` once the registry finishes its startup writes
    /// (`write_managed`) and dead-run Slice reclaim.
    startup_done: watch::Receiver<bool>,
}

/// The composition's Clean-up rules, and the engine's Product version, the
/// release whose code applies them.
struct CleanUpRules {
    versions: Arc<dyn CleanUpVersions>,
    product_version: ProductVersion,
}

impl CleanUpRules {
    /// Those of `setup`, if its composition has any.
    fn of(setup: &RunsSetup) -> Option<Arc<Self>> {
        let versions = setup.clean_up.clone()?;
        Some(Arc::new(Self {
            versions,
            product_version: setup.version.clone(),
        }))
    }
}

impl std::fmt::Debug for Runs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Runs")
            .field("connection", &self.connection)
            .finish_non_exhaustive()
    }
}

/// What the registry keeps of a live Run to end it: no handle (ADR 0145),
/// since its driver and the calls that name it take its [`RunParts`].
#[derive(Clone)]
struct LiveRun {
    identity: RunIdentity,
    state: RunState,
    shared: Arc<Shared>,
    /// Its identity's task owner, which the registry alone stops.
    owner: Arc<TaskOwner>,
    /// Its Run trace writer's task owner, stopped once the Run's end has
    /// drained concurrent raw ending lines (ADR 0099, issue 3183).
    trace_owner: Arc<TaskOwner>,
    engine: EngineContext,
}

/// What every handle of a live Run shares.
struct Shared {
    /// What asks it to stop, which its identity's stop signal reads.
    stop: StopAsker,
    /// First actual essential write failure (run state, Usage ledger,
    /// Politeness file, or WARC output), distinguishing a failed write from a
    /// proactive `critical` storage sample so controlled-Page handback stops
    /// immediately once an essential write fails (ADR 0122).
    essential_write_failed: Arc<watch::Sender<Option<StopReason>>>,
    /// Its end, with whether `run.finish` let it finish (ADR 0145).
    end: RunEnd,
    /// Its charging, the ledger's charging module's (ADR 0145).
    charging: RunCharging,
    /// Its Secrets and its data key (ADR 0145).
    keys: RunKeys,
    /// Its Run report's warnings, and why it did nothing (ADR 0145).
    warnings: ReportWarnings,
    /// Its part of the Resource governor, the governor's module's (ADR
    /// 0145).
    governor: RunGovernor,
    /// Its entropy, the entropy module's (ADR 0145).
    entropy: RunEntropy,
    /// Its progress (ADR 0102).
    progress: Progress,
    /// The Politeness it shares, the Politeness module's (ADR 0145).
    politeness: RunPoliteness,
    /// Its own copies of the robots.txt files its program's navigation
    /// read, one per origin (ADRs 0086 and 0098), the robots.txt module's
    /// (ADR 0145).
    own_robots_txt: OwnCopies,
    /// Its files, the Run files' module's (ADR 0145).
    files: RunFiles,
    /// Its Run trace, whose one writer holds its files (ADR 0140's E5).
    trace: run_trace::RunTrace,
    /// Its send window, which its commands mark before they go out and
    /// its safe point waits for (ADRs 0106 and 0145).
    send_window: RunSendWindow,
    /// Its process Plugins, each started as a call first names it, the
    /// Plugin kinds' module's (ADR 0145).
    plugins: Arc<RunPlugins>,
}

/// A live Run as the registry hands it to its driver and to the calls that
/// name it: its identity and each of its powers, each a value of its owner
/// module (ADR 0145). It has no method: its holder moves the parts it uses
/// into its domain's record of the Run, as the crawl's and the page
/// crate's do.
#[derive(Clone)]
pub struct RunParts {
    /// Which Run it is.
    pub identity: RunIdentity,
    /// Its run state's writer.
    pub state: RunState,
    /// Its charging, the ledger's charging module's.
    pub charging: RunCharging,
    /// Its Secrets and its data key.
    pub keys: RunKeys,
    /// Its Run report's warnings, and why it did nothing.
    pub warnings: ReportWarnings,
    /// Its end, with whether `run.finish` let it finish.
    pub end: RunEnd,
    /// Its part of the Resource governor.
    pub governor: RunGovernor,
    /// Its entropy.
    pub entropy: RunEntropy,
    /// Its progress (ADR 0102).
    pub progress: Progress,
    /// The Politeness it shares.
    pub politeness: RunPoliteness,
    /// Its own copies of the robots.txt files its program's navigation
    /// read, one per origin (ADRs 0086 and 0098).
    pub own_robots_txt: OwnCopies,
    /// Its files, which store a page's body and keep a file.
    pub files: RunFiles,
    /// Its Run trace, whose one writer holds its files (ADR 0140's E5).
    pub trace: run_trace::RunTrace,
    /// Its send window, which its commands mark before they go out (ADR
    /// 0106).
    pub send_window: RunSendWindow,
    /// Its process Plugins, each started as a call first names it.
    pub plugins: Arc<RunPlugins>,
}

impl std::fmt::Debug for RunParts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunParts")
            .field("id", self.identity.id())
            .finish_non_exhaustive()
    }
}

/// The parts of `run` the registry hands out.
fn parts(run: &LiveRun) -> RunParts {
    let shared = &run.shared;
    RunParts {
        identity: run.identity.clone(),
        state: run.state.clone(),
        charging: shared.charging.clone(),
        keys: shared.keys.clone(),
        warnings: shared.warnings.clone(),
        end: shared.end.clone(),
        governor: shared.governor.clone(),
        entropy: shared.entropy.clone(),
        progress: shared.progress.clone(),
        politeness: shared.politeness.clone(),
        own_robots_txt: shared.own_robots_txt.clone(),
        files: shared.files.clone(),
        trace: shared.trace.clone(),
        send_window: shared.send_window.clone(),
        plugins: Arc::clone(&shared.plugins),
    }
}

/// What a Run used so far, as its run `state` counted it, with each Limit
/// its `charging` applies and what is left of it (ADR 0101): a function
/// over the two powers, as ADR 0145's note of 2026-11-10 places it.
///
/// # Errors
///
/// `Refused` when the Usage ledger cannot be read, `State` when the run
/// state cannot.
///
/// # Cancel safety
///
/// Dropping the future loses only the answer.
pub async fn usage(charging: &RunCharging, state: &RunState) -> Result<RunUsage, ChargeError> {
    let limits = charging.applied().await?;
    Ok(state
        .read(move |connection| report::usage(connection, limits))
        .await?)
}

/// Asks `run` to stop at its next safe point for `reason`, such as the
/// resource governor's `resources` (ADRs 0040 and 0122) or its engine's
/// loss; the first reason asked stays.
fn stop_at_safe_point(run: &LiveRun, reason: StopReason) {
    run.shared.stop.at_safe_point(reason);
}

fn verify_expected_instance(
    run_id: &RunId,
    actual: Option<&RunInstance>,
    expected: &RunInstance,
) -> Result<(), RunError> {
    match actual {
        Some(actual) if actual == expected => Ok(()),
        Some(_) => Err(RunError::ContinuityMismatch {
            run_id: run_id.clone(),
            reason: RunConflictReason::RunReplaced,
        }),
        None => Err(RunError::ContinuityMismatch {
            run_id: run_id.clone(),
            reason: RunConflictReason::ContinuityUnproved,
        }),
    }
}

/// Starts the tasks that ask `run` to stop at its next safe point: once
/// its `timeout` passes; and for a Run its program drives, which has
/// nothing in flight in the engine, the one that then stops it.
fn watch_safe_points(run: &LiveRun, timeout: Option<Duration>, ended_by: EndedBy) {
    // A commit its writer could not make stops it from its last
    // acknowledged one, as at `critical` (ADR 0122).
    stop_on_failures(
        &run.identity,
        &run.shared.stop,
        &run.shared.essential_write_failed,
        run.state.storage_failures(),
        Some(run.identity.folder()),
    );
    if let Some(timeout) = timeout {
        let timed = run.clone();
        run.identity.spawn(async move {
            let clock = timed.identity.clock();
            tokio::select! {
                () = timed.owner.cancelled() => {}
                () = timed.shared.progress.sleep_unpaused(&clock, timeout) => {
                    stop_at_safe_point(&timed, StopReason::Timeout);
                }
            }
        });
    }
    // For `EndedBy::Driver` (e.g., Foxhound crawls), the driver itself watches
    // `identity.stopping()`, drains in-flight work, and sends `Command::End`,
    // where `Registry` still lets an actual `essential_write_failed` reason
    // take precedence over a proactive storage sample.
    if ended_by == EndedBy::Finish {
        let stopped = run.clone();
        run.identity.spawn(async move {
            tokio::select! {
                () = stopped.owner.cancelled() => {}
                reason = stopped.identity.stopping() => {
                    let reason = if matches!(
                        reason,
                        StopReason::Resources {
                            resource: goodfetch_protocol::run::Resource::Storage,
                            ..
                        }
                    ) {
                        let failed = wait_for_handback_or_essential_failure(&stopped).await;
                        if stopped.owner.token().is_cancelled() {
                            return;
                        }
                        failed.unwrap_or(reason)
                    } else {
                        reason
                    };
                    stopped.shared.end.end(Ending::Stopped(reason)).await;
                }
            }
        });
    }
}

/// Records the first actual essential write failure on `sender` so a
/// proactive storage safe-point stop waiting for controlled-Page handback
/// ends immediately and records the actual failing essential folder
/// (ADR 0122).
fn record_essential_write_failed(sender: &watch::Sender<Option<StopReason>>, reason: StopReason) {
    sender.send_if_modified(|current| {
        if current.is_some() {
            false
        } else {
            *current = Some(reason);
            true
        }
    });
}

/// Keeps the handback rule on a proactive `critical` storage stop while a
/// person holds a controlled Page (`PageHold::Person`), waiting until release
/// — unless an essential write fails first, which ends the wait immediately
/// and returns its [`StopReason`] so the actual failure takes precedence.
/// An unattended Human pause with nobody controlling a Page does not defer
/// the stop and ends with its Run without inferring approval (ADRs 0040,
/// 0092, and 0122).
async fn wait_for_handback_or_essential_failure(run: &LiveRun) -> Option<StopReason> {
    let mut person_holds = run.shared.governor.share().person_hold_changes();
    let mut essential_failed = run.shared.essential_write_failed.subscribe();
    loop {
        if let Some(failed) = essential_failed.borrow_and_update().clone() {
            return Some(failed);
        }
        // Mark the current generation seen BEFORE reading `weight()` so any
        // handback racing with `weight()` cannot be missed.
        let _ = *person_holds.borrow_and_update();
        let held_by_person = run.shared.governor.share().weight().held_by_person;
        if !held_by_person {
            return None;
        }
        tokio::select! {
            () = run.owner.cancelled() => return None,
            changed = essential_failed.changed() => {
                if changed.is_err() {
                    return essential_failed.borrow().clone();
                }
            }
            changed = person_holds.changed() => {
                if changed.is_err() {
                    return None;
                }
            }
        }
    }
}

impl std::fmt::Debug for LiveRun {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LiveRun")
            .field("id", self.identity.id())
            .finish_non_exhaustive()
    }
}

/// The `timeout.secret` of a Run whose settings resolved as `settings`,
/// its catalog default when none did.
fn secret_timeout(settings: Option<&RunSettings>) -> Duration {
    get_or_default(settings.map(RunSettings::resolved), &TIMEOUT_SECRET)
}

/// The `usage.ledger_read_interval` of a Run whose settings resolved as
/// `settings`, its catalog default when none did.
fn ledger_read_interval(settings: Option<&RunSettings>) -> Duration {
    get_or_default(settings.map(RunSettings::resolved), &LEDGER_READ_INTERVAL)
}

/// The `usage.thresholds` percentages of a Run whose settings resolved as
/// `settings`, `[50, 80, 100]` when none did (ADR 0041).
fn usage_thresholds(settings: Option<&RunSettings>) -> Vec<u64> {
    settings
        .and_then(|settings| settings.resolved().value(&USAGE_THRESHOLDS).as_array())
        .map_or_else(
            || THRESHOLDS_DEFAULT.to_vec(),
            |items| items.iter().filter_map(Value::as_u64).collect(),
        )
}

/// Callback passed to a live Run's charging to deliver Limit threshold
/// crossings and mark each sent in the Usage ledger (ADR 0041).
fn notify_crossings(engine: EngineContext, product: Product) -> CrossingsNotifier {
    Arc::new(move |crossings| {
        let engine = engine.clone();
        Box::pin(async move {
            crate::notification::dispatch_threshold_crossings(&engine, product, crossings).await;
        })
    })
}

/// What a Run whose settings resolved as `settings` resolves its Secret
/// references through: each provider the composition builds for each Run
/// built from them, bounded by its `timeout.secret` and masked by its
/// `security.redaction`.
fn run_secrets(secrets: &Secrets, settings: Option<&RunSettings>) -> RunSecrets {
    let (timeout, redaction) = (secret_timeout(settings), redaction(settings));
    match settings {
        Some(settings) => secrets.for_run_under(settings.resolved(), timeout, redaction),
        None => secrets.for_run_with(timeout, redaction),
    }
}

/// Whether a Run whose settings resolved as `settings` masks its values in
/// its kept outputs: its `security.redaction`, the catalog default, on,
/// when none resolved.
fn redaction(settings: Option<&RunSettings>) -> Redaction {
    if get_or_default(settings.map(RunSettings::resolved), &SECURITY_REDACTION) {
        Redaction::On
    } else {
        Redaction::Off
    }
}

/// What a check of the Run's writer lock and index found for a Run this
/// engine does not run.
enum RemoteWriter {
    /// Another engine holds the writer lock, and the Run index names it as
    /// `owner` (not this engine).
    Owned(RunOwner),
    /// Another engine holds the writer lock, but the Run index names no other
    /// owner.
    HeldUnowned,
    /// No engine holds the writer lock.
    Free,
}

/// What [`Runs::forward_to_owner`] does when another engine holds the Run's
/// writer lock and its owner did not answer.
#[derive(Clone, Copy)]
enum OnLiveUnanswered {
    /// Return `Ok(None)` so a read continues from committed state, or a
    /// lock-taking fallback (such as `run.checkpoint`) checks the lock locally.
    Fallback,
    /// Return `Err(RunError::Busy)` while the writer lock stays held instead
    /// of falling through to a local path that would answer `run_not_found`
    /// for a live Run (such as `run.pause`).
    Busy,
}

/// Checks whether another engine holds the writer lock of `run_id` in
/// `folder` and, when it does, reads the owner the Run index names (excluding
/// `reached_at`, this engine's own endpoint).
async fn remote_writer(
    folder: PathBuf,
    run_id: &RunId,
    index: &RunIndex,
    reached_at: Option<&RunOwner>,
    tasks: &TaskOwner,
) -> RemoteWriter {
    let live = tasks
        .blocking(move || test_writer(&folder).ok() == Some(Writer::Live))
        .await;
    if !live {
        return RemoteWriter::Free;
    }
    let owner = index
        .read(run_id.clone())
        .await
        .ok()
        .flatten()
        .and_then(|row| row.owner)
        .filter(|owner| Some(owner) != reached_at);
    match owner {
        Some(owner) => RemoteWriter::Owned(owner),
        None => RemoteWriter::HeldUnowned,
    }
}

/// The explicit `timeout` argument on `run.stop`, forwarded to the Run's owner
/// when another engine writes it (#1656).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopTimeout {
    /// Absent: use the Run's `timeout.close`.
    Default,
    /// `null`: wait with no deadline.
    None,
    /// Explicit wait bound in milliseconds.
    Millis(u64),
}

impl Runs {
    /// Starts the registry as the task of an owner of its own under
    /// `owner`, which `owner`'s stop waits for, each Run's tasks under a
    /// child of `owner`, once `startup`, what the engine writes as it
    /// starts, ends: it answers no command before.
    pub(crate) fn start_registry(
        mut setup: RunsSetup,
        startup: Pin<Box<dyn Future<Output = ()> + Send>>,
        owner: &TaskOwner,
    ) -> Self {
        let (commands, mailbox) = mpsc::channel(COMMANDS);
        let (live_count, live) = watch::channel(0);
        let collie_recipes = Arc::new(crate::sync::AtomicU64::new(0));
        let (startup_done_tx, startup_done) = watch::channel(false);
        let readers = Arc::clone(setup.engine.owner());
        let limits = Limits {
            owner: Arc::clone(&readers),
            ledger: setup.engine.ledger().clone(),
            work: setup.metrics.counted_work().clone(),
            clock: setup.engine.clock(),
            product: setup.product,
            instance: setup.instance.as_str().to_owned(),
            daemon: matches!(setup.reached_at, Some(RunOwner::Daemon(_)))
                .then(|| setup.version.line().to_string()),
        };
        let mut politeness_options = setup.politeness.clone();
        if politeness_options.metrics.is_none() {
            politeness_options.metrics = Some(setup.metrics.clone());
        }
        let politeness = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
            path: setup.engine.home().politeness_file(),
            options: politeness_options,
            tables: setup.politeness_tables.clone(),
            holder_gone,
            engine: format!("{:016x}", setup.entropy.next_u64()),
            clock: setup.engine.clock(),
            secrets: setup.secrets.clone(),
            owner: owner.part("Politeness store"),
        }));
        let runs = Self {
            commands,
            engine: setup.engine.clone(),
            engine_identity: setup.engine_identity.clone(),
            connection: None,
            behind_gateway: Arc::new(crate::sync::AtomicBool::new(false)),
            caller: None,
            limits: Arc::new(limits),
            secrets: setup.secrets.clone(),
            clean_up: CleanUpRules::of(&setup),
            controls: Arc::new(setup.controls.clone()),
            metrics: setup.metrics.clone(),
            explain_parts: Arc::from(setup.explain_parts.clone()),
            limit_scope_readers: Arc::clone(&setup.limit_scope_readers),
            gates: setup.gates.clone(),
            registry: Arc::new(owner.part("Run registry")),
            live,
            collie_recipes: Arc::clone(&collie_recipes),
            politeness: Arc::clone(&politeness),
            startup_done,
        };
        let for_one_run = owner.child_for(OwnerKind::Run);
        let registry = Registry {
            setup,
            politeness,
            owner: owner.part("Run registry's shared work"),
            disk: Arc::new(for_one_run.child()),
            for_one_run,
            ending_owner: owner.child_for(OwnerKind::Run),
            readers,
            live: BTreeMap::new(),
            live_count,
            collie_recipes,
            ended: EndedRuns::new(),
            runs: runs.downgrade(),
            limits: Arc::clone(&runs.limits),
            machine: Machine::Unread,
            turned_busy: Vec::new(),
            draining: false,
            outliving: std::collections::BTreeSet::new(),
            sdk_handlers: BTreeMap::new(),
            found_ended: std::collections::BTreeSet::new(),
            sampled: Vec::new(),
            configured_folders: Vec::new(),
            discarding: std::collections::BTreeSet::new(),
            unrecorded: BTreeMap::new(),
            unrecorded_redone: BTreeMap::new(),
            memory_stop: MemoryStop::Idle,
            last_resort_latest: LastResort::default(),
        };
        runs.registry
            .spawn(registry.run(mailbox, startup, startup_done_tx));
        // `owner`'s stop waits for the registry, as for one of its tasks,
        // while the registry's panic is told on an owner of its own.
        let registry = Arc::clone(&runs.registry);
        owner.spawn(async move { registry.wait().await });
        runs
    }

    fn downgrade(&self) -> mpsc::WeakSender<Command> {
        self.commands.downgrade()
    }

    /// Waits until the engine's startup writes (managed Operator policy
    /// install Limits and dead-run Slice reclaim) have finished, or until the
    /// registry stops before completing them.
    pub(crate) async fn wait_startup(&self) {
        let mut done = self.startup_done.clone();
        let _ = done.wait_for(|&ready| ready).await;
    }

    /// The runtime's counted-work tracker, which what a start does before its
    /// Run exists records in (ADR 0050).
    pub fn counted_work(&self) -> goodfetch_counted_work::CountedWork {
        self.metrics.counted_work().clone()
    }

    /// The engine's shared Politeness file/store handle, reused by read-only
    /// operations (such as `crawl.map`) that share cached `robots.txt` state.
    pub fn shared_politeness(&self) -> &Arc<SharedPoliteness> {
        &self.politeness
    }

    /// Lets each area that registered an [`ExplainPart`] annotate a live Run's
    /// `config.explain` result from its run state.
    pub(crate) async fn fill_explanation(
        &self,
        state: &RunState,
        mut explanation: goodfetch_protocol::settings::SettingsExplanation,
    ) -> goodfetch_protocol::settings::SettingsExplanation {
        if self.explain_parts.is_empty() {
            return explanation;
        }
        let parts = Arc::clone(&self.explain_parts);
        let fallback = explanation.clone();
        match state
            .read(move |connection| {
                for part in parts.iter() {
                    if let Err(error) = part.fill(connection, &mut explanation) {
                        tracing::warn!(%error, "an area's settings explanation part failed");
                    }
                }
                Ok(explanation)
            })
            .await
        {
            Ok(updated) => updated,
            Err(error) => {
                tracing::warn!(%error, "reading live Run state for settings explanation failed");
                fallback
            }
        }
    }

    /// The Secret-provider driver, and what a call outside any Run resolves
    /// through: the engine's providers, each bounded by `timeout.secret`'s
    /// default, its values masked. `signing_key.*` makes and reads keys
    /// through them (ADR 0045), and `sink.probe` resolves a Sink's
    /// destination through them (ADR 0026).
    pub fn outside_a_run(&self) -> (&Secrets, RunSecrets) {
        (&self.secrets, run_secrets(&self.secrets, None))
    }

    /// A scoped [`RunPlugins`] for an on-demand operation outside a live Run
    /// (such as `sink.probe` or `sink.deliver` against a past Run), using
    /// `owner` so stopping `owner` stops any Plugin process it started.
    #[must_use]
    pub fn outside_a_run_plugins(
        &self,
        owner: &Arc<TaskOwner>,
        run_id: RunId,
        sdk_handlers: Option<SdkHandlers>,
    ) -> Arc<RunPlugins> {
        Arc::new(
            RunPlugins::new(
                self.engine.home(),
                self.engine.places().cloned(),
                self.limits.product,
                run_id,
                (Arc::clone(owner), self.engine.clock()),
            )
            .with_engine_identity(
                self.engine_identity.clone(),
                self.behind_gateway.load(crate::sync::Ordering::Acquire),
            )
            .with_audit(self.engine.audit().clone())
            .with_shim(self.engine.plugin_shim().clone())
            .with_sdk_handlers(sdk_handlers)
            .with_sandbox_probe(self.engine.sandbox_probe().clone()),
        )
    }

    /// What a call outside any Run (such as `identity.import` or
    /// `identity.export`) resolves Secret references through.
    pub fn outside_a_run_secrets(&self) -> RunSecrets {
        run_secrets(&self.secrets, None)
    }

    /// Configured `saved_identity.max_unused_age` duration from the machine's
    /// resolved settings (default 30 days; `None` when cleared to `null`).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub async fn saved_identity_max_unused_age(&self) -> Option<Duration> {
        self.engine
            .settings()
            .snapshot()
            .await
            .saved_identity_max_unused_age()
    }

    /// Resolves the key-encryption key for writing to the Saved identity store
    /// (ADR 0035): reads `run_state.key_reference` from the machine's settings
    /// (falling back to the host default `keychain:` or `secretfile:`) and
    /// creates the engine's own default item if missing.
    ///
    /// # Errors
    ///
    /// [`SecretError`] when the Secret provider cannot supply or create the key.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the engine's default key item created.
    pub async fn saved_identity_save_kek(
        &self,
        run_id: Option<&RunId>,
    ) -> Result<
        (
            goodfetch_protocol::secret_reference::SecretReference,
            secrecy::SecretString,
        ),
        crate::secrets::SecretError,
    > {
        use crate::secrets::{Purpose, is_engine_key};
        use goodfetch_protocol::secrets::{RUN_STATE_KEY_REFERENCE, SecretFailure};

        let (reference, layer) = self.saved_identity_key_reference().await;
        let resolving = self.outside_a_run_secrets();
        let purpose = Purpose {
            placeholder: RUN_STATE_KEY_REFERENCE.name,
            domain: None,
            domains: &[],
            layer: Some(layer),
            run_id,
        };
        let kek = match resolving.resolve(&reference, &purpose).await {
            Err(crate::secrets::SecretError::Unavailable {
                failure: SecretFailure::Missing | SecretFailure::NotConfigured,
                ..
            }) if is_engine_key(&reference) => {
                self.secrets.make_key(&reference).await?;
                resolving.resolve(&reference, &purpose).await?
            }
            other => other?,
        };
        Ok((reference, kek))
    }

    /// Resolves the key-encryption key for decrypting a Saved identity that
    /// was wrapped under `wrapped_by` (never creates a new key).
    ///
    /// # Errors
    ///
    /// [`SecretError`] when the Secret provider cannot supply the key.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub async fn saved_identity_open_kek(
        &self,
        wrapped_by: &str,
        run_id: Option<&RunId>,
    ) -> Result<secrecy::SecretString, crate::secrets::SecretError> {
        use crate::secrets::Purpose;
        use goodfetch_protocol::secret_reference::SecretReference;
        use goodfetch_protocol::secrets::RUN_STATE_KEY_REFERENCE;

        let (reference, layer) = match SecretReference::parse(wrapped_by) {
            Ok(reference) => (
                reference,
                goodfetch_protocol::settings::SettingsLayer::Default,
            ),
            Err(_) => self.saved_identity_key_reference().await,
        };
        let resolving = self.outside_a_run_secrets();
        let purpose = Purpose {
            placeholder: RUN_STATE_KEY_REFERENCE.name,
            domain: None,
            domains: &[],
            layer: Some(layer),
            run_id,
        };
        resolving.resolve(&reference, &purpose).await
    }

    async fn saved_identity_key_reference(
        &self,
    ) -> (
        goodfetch_protocol::secret_reference::SecretReference,
        goodfetch_protocol::settings::SettingsLayer,
    ) {
        use goodfetch_protocol::secret_reference::SecretReference;
        use goodfetch_protocol::secrets::{KEY_REFERENCE_IN_KEYCHAIN, RUN_STATE_KEY_REFERENCE};
        use goodfetch_protocol::settings::SettingsLayer;

        let snapshot = self.engine.settings().snapshot().await;
        if let Ok(resolved) = snapshot.resolved()
            && let Some(effective) = resolved.effective(&RUN_STATE_KEY_REFERENCE)
            && effective.layer != SettingsLayer::Default
            && let Some(reference) =
                resolved.get::<Option<SecretReference>>(&RUN_STATE_KEY_REFERENCE)
        {
            return (reference, effective.layer);
        }
        let default = self
            .engine
            .settings()
            .host_defaults()
            .await
            .of(&RUN_STATE_KEY_REFERENCE);
        let reference = default
            .as_str()
            .and_then(|text| SecretReference::parse(text).ok())
            .unwrap_or_else(|| {
                SecretReference::parse(KEY_REFERENCE_IN_KEYCHAIN)
                    .expect("invariant: the keychain's default is a Secret reference")
            });
        (reference, SettingsLayer::Default)
    }

    /// How the gate in admission of a Run with the settings `settings`
    /// keys a request's URL, before the Run exists: a start keys the work
    /// items it adds as its gate will. `None` when the composition passes
    /// in no gate.
    pub fn keys(&self, settings: &Resolved) -> Option<admission::Keys> {
        self.gates.as_ref().map(|gates| gates.keys(settings))
    }

    /// Opens a Run's admission through the composition's gate, if any
    /// ([`admission::of_run`]).
    ///
    /// # Errors
    ///
    /// As [`admission::of_run`].
    ///
    /// # Cancel safety
    ///
    /// As [`admission::of_run`]'s.
    pub async fn open_admission(
        &self,
        state_clock: (&RunState, Clock),
        entropy: &RunEntropy,
        politeness: &RunPoliteness,
        settings: &Resolved,
        replaying: bool,
    ) -> Result<Option<Admission>, AdmissionError> {
        admission::of_run(
            self.gates.as_ref(),
            state_clock,
            entropy,
            politeness,
            settings,
            replaying,
        )
        .await
    }

    /// The scope of the Client connection these Runs stand in, as the
    /// Usage ledger names it.
    pub(crate) fn connection_scope(&self) -> LimitScope {
        self.limits.connection(self.connection)
    }

    /// Readers that recover extra [`LimitScope`]s stored in a Run's run file.
    pub(crate) fn limit_scope_readers(&self) -> Arc<[crate::run_state::LimitScopeReader]> {
        Arc::clone(&self.limit_scope_readers)
    }

    /// The parts of the live Run `run_id`, as its driver holds them.
    ///
    /// # Errors
    ///
    /// `NotFound` when no live Run has this Run ID, such as one that ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub async fn live(&self, run_id: RunId) -> Result<RunParts, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Live(run_id, answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        answered.await.map_err(|_| RunError::Stopped)?
    }

    /// Checks that no rotating credential listed in
    /// `secrets.resolve_each_use` uses a local-only provider (`keychain:` or
    /// `secretfile:`) when this engine belongs to a Daemon group (ADR 0055).
    ///
    /// # Errors
    ///
    /// [`SecretError::ProviderNotShared`] naming the first local-only
    /// rotating reference and a shared Secret provider as the fix.
    pub fn check_rotating_providers(&self, settings: &Resolved) -> Result<(), SecretError> {
        self.secrets.check_rotating_providers(settings)
    }

    /// Begins a Run, or returns the one its Run ID names. A new Run's span
    /// is a root linked to the current span, the starting request's.
    ///
    /// # Errors
    ///
    /// As [`StartError`] says.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the start was sent still starts the Run.
    pub async fn start(&self, start: Start) -> Result<Started, StartError> {
        self.start_with_scopes(start, Vec::new()).await
    }

    /// Begins a Run, or returns the one its Run ID names, charging its Usage
    /// against `extra_limit_scopes` in addition to the standard scopes (ADRs
    /// 0041 and 0054).
    ///
    /// # Errors
    ///
    /// As [`StartError`] says.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the start was sent still starts the Run.
    pub async fn start_with_scopes(
        &self,
        mut start: Start,
        extra_limit_scopes: Vec<LimitScope>,
    ) -> Result<Started, StartError> {
        // A binding is never ignored (ADR 0044): local addresses that give
        // no Session an address refuse the Run before it begins.
        if let Some(rotation) = start
            .settings
            .as_ref()
            .and_then(|settings| Rotation::of(settings.resolved()))
        {
            self.limits
                .owner
                .blocking(move || rotation.check(&local_addresses::System))
                .await
                .map_err(|unavailable| StartError::Refused(Box::new(unavailable.into())))?;
        }
        let mut fallback = None;
        let mut clean_up_published_at = None;
        if start.clean_up_digest.is_none()
            && let Some(rules) = &self.clean_up
        {
            let chosen = rules
                .versions
                .choose(self.rules_context(rules, start.settings.as_ref(), start.kind))
                .await
                .map_err(|refused| StartError::Refused(Box::new(refused)))?;
            start.clean_up_digest = Some(chosen.digest);
            clean_up_published_at = chosen.published_at;
            fallback = chosen.fallback;
        }
        let (settings, kind) = (start.settings.clone(), start.kind);
        let started = self
            .start_chosen(start, clean_up_published_at, extra_limit_scopes)
            .await;
        if matches!(started, Ok(Started::New(_))) && self.limits.daemon.is_none() {
            crate::notification::warn_attached_cookie_expiries(&self.engine).await;
        }
        if let (Ok(Started::New(run)), Some(rules)) = (&started, &self.clean_up) {
            rules
                .versions
                .held(
                    run,
                    Holding::Started { fallback },
                    self.rules_context(rules, settings.as_ref(), kind),
                )
                .await;
        }
        started
    }

    /// What the Clean-up rules `rules` are told of a Run of the kind `kind`
    /// whose start resolved `settings`.
    fn rules_context<'a>(
        &'a self,
        rules: &'a CleanUpRules,
        settings: Option<&'a RunSettings>,
        kind: RunKind,
    ) -> RulesContext<'a> {
        RulesContext {
            settings,
            kind,
            home: self.engine.home(),
            clock: self.engine.clock(),
            product: self.limits.product,
            product_version: &rules.product_version,
            owner: &self.limits.owner,
            secrets: self.engine.secret_driver(),
        }
    }

    /// A handle for `run` (of `kind`) to adopt newly published Clean-up rules
    /// versions at Safe points under `clean_up.follow_latest`, when this
    /// composition carries Clean-up rules (ADRs 0047 and 0139).
    #[must_use]
    pub fn clean_up_refresher(&self, run: &RunParts, kind: RunKind) -> Option<CleanUpRefresher> {
        let rules = self.clean_up.as_ref()?;
        let versions = Arc::clone(&rules.versions);
        let run = run.clone();
        let home = self.engine.home().clone();
        let clock = self.engine.clock();
        let product = self.limits.product;
        let product_version = rules.product_version.clone();
        let owner = Arc::clone(&self.limits.owner);
        let secrets = self.engine.secret_driver().clone();
        Some(CleanUpRefresher::new(move || {
            let versions = Arc::clone(&versions);
            let run = run.clone();
            let home = home.clone();
            let product_version = product_version.clone();
            let owner = Arc::clone(&owner);
            let secrets = secrets.clone();
            Box::pin(async move {
                let context = RulesContext {
                    settings: run.identity.settings(),
                    kind,
                    home: &home,
                    clock,
                    product,
                    product_version: &product_version,
                    owner: &owner,
                    secrets: &secrets,
                };
                versions.refresh(&run, context).await
            })
        }))
    }

    /// [`Runs::start`] once its Clean-up rules are chosen: a new Run whose
    /// settings switch a control off reports each switch once (ADR 0016),
    /// and with `security.audit_chain` off its entries, from its key's use
    /// on, are written unchained, a start with no Run ID of its own taking
    /// its generated one first so that its key's use names it; a start that
    /// answers an existing Run, or fails, reports nothing.
    async fn start_chosen(
        &self,
        mut start: Start,
        clean_up_published_at: Option<SystemTime>,
        extra_limit_scopes: Vec<LimitScope>,
    ) -> Result<Started, StartError> {
        let switched = start
            .settings
            .as_ref()
            .map(|settings| self.controls.switched_off(settings.resolved()))
            .unwrap_or_default();
        let needs_caller_id = self.caller.is_some()
            && keys::layer_set_key_reference(start.settings.as_ref()).is_some_and(
                |(reference, _)| {
                    reference.provider() == goodfetch_protocol::secret_reference::Provider::Caller
                },
            );
        if start.run_id.is_none() && (switched.unchains() || needs_caller_id) {
            let (answer, answered) = oneshot::channel();
            self.commands
                .send(Command::GenerateId(answer))
                .await
                .map_err(|_| StartError::Stopped)?;
            start.run_id = Some(answered.await.map_err(|_| StartError::Stopped)?);
        }
        let audit = self.engine.audit().clone();
        let chosen = start.run_id.clone().filter(|_| switched.unchains());
        let newly_unchained = chosen.clone().is_some_and(|run_id| audit.unchain(run_id));
        let started = self
            .start_reported(start, clean_up_published_at, extra_limit_scopes)
            .await;
        match &started {
            Ok(Started::New(run)) => {
                let run_id = run.identity.id().clone();
                if switched.unchains() {
                    audit.unchain(run_id.clone());
                }
                let now = self.limits.clock.timestamp();
                let reported = switched.report(&audit, &run_id, now).await;
                if let Err(error) = reported {
                    tracing::error!(
                        %run_id,
                        %error,
                        "a security control the Run switched off could not be recorded in the Audit log"
                    );
                }
            }
            _ => {
                if let Some(run_id) = chosen.filter(|_| newly_unchained) {
                    audit.rechain(&run_id);
                }
            }
        }
        started
    }

    /// [`Runs::start_chosen`] before its switched-off controls are reported.
    async fn start_reported(
        &self,
        start: Start,
        clean_up_published_at: Option<SystemTime>,
        extra_limit_scopes: Vec<LimitScope>,
    ) -> Result<Started, StartError> {
        let secrets = run_secrets(&self.secrets, start.settings.as_ref());
        secrets
            .check_rotating_providers()
            .map_err(StartError::Secret)?;
        if let (Some(run_id), Some(client)) = (&start.run_id, &self.caller) {
            secrets.answered_by(run_id.clone(), client.clone());
        }
        // Only a reference a layer set resolves here: the default's item,
        // in the OS keychain or the encrypted local file, is the engine's
        // own, made when run state first wraps a data key with it (#617).
        if let Some((reference, layer)) = keys::layer_set_key_reference(start.settings.as_ref()) {
            // The key-encryption key is used as the Run starts, to wrap its
            // data key (ADR 0015), so it resolves now, before the Run exists.
            secrets
                .resolve(
                    &reference,
                    &Purpose {
                        placeholder: RUN_STATE_KEY_REFERENCE.name,
                        domain: None,
                        domains: &[],
                        layer: Some(layer),
                        run_id: start.run_id.as_ref(),
                    },
                )
                .await
                .map_err(StartError::Secret)?;
        }
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Start(
                Box::new(StartRequest {
                    start,
                    clean_up_published_at,
                    extra_limit_scopes,
                    secrets,
                    link: Link::to_current(),
                }),
                ClientConnection {
                    connection: self.connection,
                    behind_gateway: self.behind_gateway.load(crate::sync::Ordering::Acquire),
                },
                answer,
            ))
            .await
            .map_err(|_| StartError::Stopped)?;
        let started = match answered.await.map_err(|_| StartError::Stopped)? {
            Ok(started) => started,
            Err(error) => {
                if matches!(error, StartError::Unavailable { .. }) {
                    self.engine.invalidate_run_state_writability();
                }
                return Err(error);
            }
        };
        if let (Started::New(run), Some(client)) = (&started, &self.caller) {
            run.keys
                .secrets()
                .answered_by(run.identity.id().clone(), client.clone());
        }
        Ok(started)
    }

    /// Lets the Run `run_id` finish, and answers its Run report once it
    /// ended: a Run its program drives ends at once, `finished` and
    /// `complete`; one its driver ends ends when its driver says.
    ///
    /// # Errors
    ///
    /// `NotFound` when no Run has this Run ID.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future ends only the wait.
    pub async fn finish(&self, run_id: RunId) -> Result<RunReport, RunError> {
        self.finish_or_wait(run_id, Letting::Finish).await
    }

    /// Answers the Run report of `run_id` once it ended, without letting it
    /// finish: a keep-alive crawl goes on waiting for new work.
    ///
    /// # Errors
    ///
    /// `NotFound` when no Run has this Run ID.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future ends only the wait.
    pub async fn ended(&self, run_id: RunId) -> Result<RunReport, RunError> {
        self.finish_or_wait(run_id, Letting::Wait).await
    }

    /// Records that the live Run `run_id` uses an entry of `product`'s, so
    /// that from now on it needs the larger of its Product and `product`
    /// (ADR 0098). A Run that is not live records nothing.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after it was sent still records it.
    pub async fn uses(&self, run_id: RunId, product: Product) {
        let _ = self.commands.send(Command::Uses(run_id, product)).await;
    }

    async fn finish_or_wait(&self, run_id: RunId, letting: Letting) -> Result<RunReport, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Finish(run_id, letting, trace::raw_mark(), answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        let report = answered.await.map_err(|_| RunError::Stopped)??;
        wait_for(report).await
    }

    /// Sets the program's own status line about the live Run `run_id`
    /// (RT-15): kept in its run state, written into its Run index row and
    /// published as `run.progress`; answers its progress.
    ///
    /// # Errors
    ///
    /// `NotFound` when this engine runs no Run of this Run ID,
    /// `Unavailable` when its run state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after it was sent still sets the message.
    pub async fn set_progress_message(
        &self,
        run_id: RunId,
        message: ProgressMessage,
    ) -> Result<RunProgress, RunError> {
        let message = match self.secrets.masks().apply(message.as_str(), Scope::Kept) {
            Cow::Borrowed(_) => message,
            Cow::Owned(masked) => ProgressMessage::parse(
                &masked
                    .chars()
                    .take(MAX_PROGRESS_MESSAGE_CHARACTERS)
                    .collect::<String>(),
            )
            .expect("invariant: a message cut to the most characters it holds parses"),
        };
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::ProgressMessage(run_id, message, answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        answered.await.map_err(|_| RunError::Stopped)?
    }

    /// Stops the Run `run_id` at its next safe point, `stopped` and
    /// `incomplete`, and answers its Run report; an ended Run's report is
    /// answered as it is. A Run whose engine died is stopped by this one,
    /// which takes its writer role; a Run another engine writes is stopped
    /// by that engine, the owner the Run index names. A `forwarded` abort
    /// stops only a Run this engine owns.
    ///
    /// # Errors
    ///
    /// `NotFound` when no Run has this Run ID, `Busy` when another engine
    /// keeps its writer lock and its owner did not stop it, `NotOwned` for a
    /// forwarded abort of a Run this engine does not own, `NotInProduct`
    /// when the Run needs a Product this engine is not, `Unavailable` when
    /// its state cannot be read or written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the abort was sent still stops the Run.
    pub async fn abort(
        &self,
        run_id: RunId,
        by: Aborter,
        forwarded: Forwarded,
    ) -> Result<RunReport, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Abort(
                run_id,
                by,
                forwarded,
                trace::raw_mark(),
                answer,
            ))
            .await
            .map_err(|_| RunError::Stopped)?;
        match answered.await.map_err(|_| RunError::Stopped)?? {
            Waiting::Report(report) => wait_for(report).await,
            Waiting::TakeOver(taken) => taken.await.map_err(|_| RunError::Stopped)?,
        }
    }

    /// Writes a Checkpoint of the Run `run_id` to `location`, or where the
    /// engine keeps its Checkpoints, its own folder, through SQLite's
    /// online backup, and answers it once its file is complete (ADRs 0002,
    /// 0102 and 0116). A live Run's is announced as `run.checkpointing`; an
    /// interrupted Run's is written under its writer lock.
    ///
    /// # Errors
    ///
    /// `NotFound` when no Run has this Run ID, `Busy` when another engine
    /// writes an interrupted one, `WriteFailed` when the file cannot be
    /// written, `Unavailable` when its state cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the checkpoint was sent still writes it.
    pub async fn checkpoint(
        &self,
        run_id: RunId,
        location: Option<PathBuf>,
    ) -> Result<Checkpoint, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Checkpoint(run_id, location, answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        let result = answered.await.map_err(|_| RunError::Stopped)?;
        if matches!(result, Err(RunError::Unavailable { .. })) {
            self.engine.invalidate_run_state_writability();
        }
        result
    }

    /// Stops the live Run `run_id` at its next safe point for `reason`, a
    /// pause or a migration, `stopped` and resumable, with a Checkpoint at
    /// `location` or where the engine keeps them, and answers its Run
    /// report, which names that Checkpoint; an ended Run's report is
    /// answered as it is.
    ///
    /// # Errors
    ///
    /// `NotFound` when this engine runs no Run of this Run ID and none
    /// ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the stop was sent still stops the Run.
    pub async fn stop(
        &self,
        run_id: RunId,
        reason: StopReason,
        location: Option<PathBuf>,
    ) -> Result<RunReport, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Stop(
                run_id,
                reason,
                location,
                trace::raw_mark(),
                answer,
            ))
            .await
            .map_err(|_| RunError::Stopped)?;
        wait_for(answered.await.map_err(|_| RunError::Stopped)??).await
    }

    /// Stops the Run `run_id` at its next safe point with a Checkpoint,
    /// `stopped` and `incomplete` as an abort by `by`, resumable by its Run
    /// ID, and answers its Run report once it ended (ADR 0102); an ended
    /// Run's report is answered as it is. A live Run another engine writes is
    /// forwarded as `run.stop` with `timeout` to the owner the Run index
    /// names (#1656); a Run with no reachable live owner falls back to local
    /// takeover without forwarding `run.abort`.
    ///
    /// # Errors
    ///
    /// As [`Runs::abort`], plus `Forwarded` with any failure the live owner
    /// answered (such as `deadline_exceeded`).
    ///
    /// # Cancel safety
    ///
    /// The stop is asked when this is called, before its handle is first
    /// awaited: dropping the future ends only the wait (#1743).
    pub fn stop_at_safe_point(
        &self,
        run_id: RunId,
        by: StoppedBy,
        timeout: StopTimeout,
    ) -> Stopping {
        self.stop_at_safe_point_matching(run_id, by, timeout, None)
    }

    /// As [`Self::stop_at_safe_point`], additionally enforcing an atomic
    /// `expected_instance` continuity check at the applying owner (ADR 0081).
    pub fn stop_at_safe_point_matching(
        &self,
        run_id: RunId,
        by: StoppedBy,
        timeout: StopTimeout,
        expected_instance: Option<RunInstance>,
    ) -> Stopping {
        let (answer, answered) = oneshot::channel();
        self.send_now(Command::SafeStop(
            run_id,
            by,
            timeout,
            expected_instance,
            trace::raw_mark(),
            answer,
        ));
        Stopping { answered }
    }

    /// Registers `folder` as an additional essential folder for `run_id`
    /// (such as a crawl's WARC output folder, ADR 0122): the governor samples
    /// its filesystem while the Run lives, checks its current level before
    /// returning, and stops the Run resumably if it is already `critical`.
    /// Returns `true` when the filesystem is already at `critical`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; once queued, the folder stays
    /// watched for the Run's lifetime.
    pub async fn watch_essential_folder(
        &self,
        run_id: RunId,
        folder: PathBuf,
        holds: StorageHolds,
    ) -> bool {
        let (done, rx) = oneshot::channel();
        self.send_now(Command::RunStorage(
            run_id,
            RunStorageAction::WatchEssential(folder, holds, done),
        ));
        rx.await.unwrap_or(false)
    }

    /// Stops `run_id` resumably at its next safe point after an essential
    /// write in `folder` (such as a WARC write, ADR 0122) failed, waiting
    /// until the stop signal has been posted to the Run.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; once queued, the Run still stops.
    pub async fn run_storage_failed(&self, run_id: RunId, folder: PathBuf) {
        self.engine.invalidate_run_state_writability();
        let (done, rx) = oneshot::channel();
        self.send_now(Command::RunStorage(
            run_id,
            RunStorageAction::Failed(folder, done),
        ));
        let _ = rx.await;
    }

    /// Hands `command` to the registry now, whatever becomes of the caller:
    /// while the registry's mailbox is full, a task of the engine's own
    /// sends it. A registry that stopped drops it, and with it its answer.
    fn send_now(&self, command: Command) {
        match self.commands.try_send(command) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(command)) => {
                let commands = self.commands.clone();
                self.limits.owner.spawn(async move {
                    let _ = commands.send(command).await;
                });
            }
        }
    }

    /// What the Run `run_id` used, as [`usage`] gives it; an ended
    /// Run's report's.
    ///
    /// # Errors
    ///
    /// `NotFound` when no Run has this Run ID, `Unavailable` when its state
    /// or the Usage ledger cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub async fn usage(&self, run_id: RunId) -> Result<RunUsage, RunError> {
        match self.live(run_id.clone()).await {
            Ok(run) => {
                usage(&run.charging, &run.state)
                    .await
                    .map_err(|error| RunError::Unavailable {
                        folder: run.identity.folder().to_owned(),
                        run_id,
                        error: error.to_string(),
                    })
            }
            Err(RunError::NotFound(_)) => self.ended(run_id).await.map(|report| report.usage),
            Err(error) => Err(error),
        }
    }

    /// Resumes an interrupted Run from its run file, or from the
    /// Checkpoint `resume` names, which becomes its run file here: takes its
    /// writer lock and the next run epoch, so an earlier writer commits
    /// nothing more, and keeps what its state recorded, its Clean-up rules
    /// digest included (ADRs 0002, 0003, 0047 and 0102). A Run live in this
    /// engine, or finished, is answered as it is. The Run belongs to the
    /// resuming Connection, whose driver of its kind the caller starts.
    ///
    /// # Errors
    ///
    /// `NotFound` when no Run has this Run ID here and no Checkpoint is
    /// given, `InUse` when another engine writes it, `Format` for a state
    /// of a version this engine cannot read, `BoundToMachine` for a Run
    /// bound to another machine, `NotInProduct` for a Run that needs a
    /// Product this engine is not, `Behind` for a Checkpoint behind the
    /// Run's run file here when the resume does not roll back,
    /// `WriteFailed` when the Checkpoint cannot be made its run file,
    /// `Unavailable` when its state cannot be read or a roll-back cannot
    /// be recorded in the Audit log.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the resume was sent still resumes the Run.
    pub async fn resume(&self, resume: Resume) -> Result<Resumed, RunError> {
        self.resume_checked(resume, None).await
    }

    /// As [`Self::resume`], using the same state that supplied the settings
    /// and recording when the caller has already checked them.
    ///
    /// # Errors
    ///
    /// As [`Self::resume`], including `Unavailable` if that state changed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the resume was sent still resumes the Run.
    pub(crate) async fn resume_checked(
        &self,
        resume: Resume,
        recorded: Option<RecordedResume>,
    ) -> Result<Resumed, RunError> {
        // With `security.audit_chain` off, the resumed Run's entries, from
        // its key's use on, are written unchained (ADR 0016); a resume
        // that takes no epoch chains them again.
        let switched = resume
            .settings
            .as_ref()
            .map(|settings| self.controls.switched_off(settings.resolved()))
            .unwrap_or_default();
        let (audit, run_id) = (self.engine.audit().clone(), resume.run_id.clone());
        let newly_unchained = switched.unchains() && audit.unchain(run_id.clone());
        let resumed = self.resume_unchained(resume, recorded).await;
        match &resumed {
            // Each control it switches off that its report did not list
            // yet is reported as a start's are (ADR 0016).
            Ok(Resumed::New { listed, .. }) => {
                let switched = switched.beyond(listed);
                let now = self.limits.clock.timestamp();
                let reported = switched.report(&audit, &run_id, now).await;
                if let Err(error) = reported {
                    tracing::error!(
                        run_id = %run_id,
                        %error,
                        "a security control the resume switched off could not be recorded in the Audit log"
                    );
                }
            }
            _ if newly_unchained => {
                audit.rechain(&run_id);
            }
            _ => {}
        }
        resumed
    }

    /// [`Runs::resume`] once its entries' chaining is set.
    async fn resume_unchained(
        &self,
        mut resume: Resume,
        recorded: Option<RecordedResume>,
    ) -> Result<Resumed, RunError> {
        let secrets = run_secrets(&self.secrets, resume.settings.as_ref());
        secrets
            .check_rotating_providers()
            .map_err(|error| RunError::Secret {
                run_id: resume.run_id.clone(),
                error: Box::new(error),
            })?;
        if let Some(client) = &self.caller {
            secrets.answered_by(resume.run_id.clone(), client.clone());
        }
        let mut staged_checkpoint = None;
        if let Some(from) = &mut resume.checkpoint
            && let Some(raw) = from.path.to_str()
        {
            match crate::checkpoint_storage::Location::parse(raw) {
                Ok(crate::checkpoint_storage::Location::Local(_)) => {}
                Err(error) => {
                    let folder = self.folder(resume.run_id.clone()).await?;
                    return Err(RunError::Unavailable {
                        run_id: resume.run_id.clone(),
                        folder,
                        error: error.to_string(),
                    });
                }
                Ok(crate::checkpoint_storage::Location::Object(object)) => {
                    let staged = Box::pin(self.stage_remote_checkpoint_with_secrets(
                        &resume.run_id,
                        &object,
                        resume.settings.as_ref(),
                        &secrets,
                    ))
                    .await?;
                    from.path = staged.path().to_path_buf();
                    staged_checkpoint = Some(staged);
                }
            }
        }
        let result = self.resume_staged(resume, secrets, recorded).await;
        if let Some(staged) = staged_checkpoint {
            staged.remove(&self.engine.blocking_threads()).await;
        }
        if matches!(result, Err(RunError::Unavailable { .. })) {
            self.engine.invalidate_run_state_writability();
        }
        result
    }

    async fn resume_staged(
        &self,
        resume: Resume,
        secrets: RunSecrets,
        recorded: Option<RecordedResume>,
    ) -> Result<Resumed, RunError> {
        let RecordedResume { source, ready, .. } = match recorded {
            Some(recorded) => recorded,
            None => {
                self.recorded_for_resume(
                    &resume.run_id,
                    resume.checkpoint.as_ref().map(|from| from.path.as_path()),
                )
                .await?
            }
        };
        let key = match &source {
            ResumeRead::Stored(held) => {
                self.unwrapped_key(&resume, &secrets, held.key.as_ref())
                    .await?
            }
            ResumeRead::Live { .. } => None,
        };
        let settings = resume.settings.clone();
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Resume(
                Box::new(ResumeRequest {
                    resume,
                    link: Link::to_current(),
                    unlocked: Unlocked { secrets, key },
                    source,
                    ready,
                }),
                ClientConnection {
                    connection: self.connection,
                    behind_gateway: self.behind_gateway.load(crate::sync::Ordering::Acquire),
                },
                answer,
            ))
            .await
            .map_err(|_| RunError::Stopped)?;
        let resumed = answered.await.map_err(|_| RunError::Stopped)?;
        if let (Ok(Resumed::New { run, kind, .. }), Some(rules)) = (&resumed, &self.clean_up) {
            rules
                .versions
                .held(
                    run,
                    Holding::Resumed,
                    self.rules_context(rules, settings.as_ref(), *kind),
                )
                .await;
        }
        resumed
    }

    /// The data key of the Run `resume` resumes, unwrapped by the
    /// key-encryption key its settings name, resolved through `secrets`,
    /// when its run file or Checkpoint holds one: the key comes from the
    /// caller's reference, never from the file (ADR 0015). It resolves
    /// before the registry takes the resume, so a slow provider holds no
    /// other Run back.
    async fn unwrapped_key(
        &self,
        resume: &Resume,
        secrets: &RunSecrets,
        stored: Option<&StoredKey>,
    ) -> Result<Option<RunKey>, RunError> {
        let Some(stored) = stored else {
            return Ok(None);
        };
        let run_id = &resume.run_id;
        let (reference, layer) =
            keys::key_reference(self.engine.settings(), resume.settings.as_ref()).await;
        let kek = keys::key_encryption_key(
            &self.secrets,
            secrets,
            &reference,
            layer,
            run_id,
            keys::Making::No,
        )
        .await
        .map_err(|error| RunError::Secret {
            run_id: run_id.clone(),
            error: Box::new(error),
        })?;
        let key = RunKey::unwrap(run_id.clone(), &stored.wrapped, &kek).map_err(|_| {
            RunError::KeyMismatch {
                run_id: run_id.clone(),
                reference,
                wrapped_by: stored.key_reference.clone(),
            }
        })?;
        Ok(Some(key))
    }

    /// The identity of the machine this engine's Goodfetch home is on,
    /// which a Run bound to its machine records (ADR 0056): drawn once and
    /// kept in the home.
    ///
    /// # Errors
    ///
    /// `Unavailable` when the home cannot keep it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub async fn machine(&self) -> Result<String, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Machine(answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        answered.await.map_err(|_| RunError::Stopped)?
    }

    /// The folder of the Run `run_id`, whether or not it exists.
    ///
    /// # Errors
    ///
    /// `Stopped` when the registry has stopped.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub async fn folder(&self, run_id: RunId) -> Result<PathBuf, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Folder(run_id, answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        answered.await.map_err(|_| RunError::Stopped)
    }

    /// Keeps what `source` reads as an Export of the Run `run_id`, written
    /// from its state under the run epoch `run_epoch` (ADRs 0003, 0103,
    /// 0116 and 0122): written whole into its folder's
    /// `exports/<run_epoch>/`, named by its SHA-256, through a hidden
    /// temporary file, synced, then
    /// renamed, so a failed write leaves no unfinished file. No run state
    /// records it, so a Run that ended keeps one too. While the Run
    /// folder's filesystem is at the `critical` storage level, as read now,
    /// it fails at once, writing nothing.
    ///
    /// # Errors
    ///
    /// `Storage` when the folder cannot take the file or is at `critical`,
    /// or when `source` fails; `State` never.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave a hidden temporary file beside the
    /// Exports, never a partial one.
    pub async fn keep_export<R>(
        &self,
        run_id: RunId,
        run_epoch: u64,
        source: R,
    ) -> Result<KeptExport, KeepError>
    where
        R: std::io::Read + Send + 'static,
    {
        let stopped = || KeepError::Storage {
            reason: "other",
            os_code: None,
            message: "the engine's Runs have stopped".to_owned(),
        };
        let folder = self.folder(run_id).await.map_err(|_| stopped())?;
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Governor(answer))
            .await
            .map_err(|_| stopped())?;
        let governor = answered.await.map_err(|_| stopped())?;
        let (sampled, owner) = (folder.clone(), Arc::clone(&self.limits.owner));
        let critical = owner
            .blocking(move || governor.storage_at(&sampled))
            .await
            .is_some_and(|filesystem| filesystem.is_critical());
        if critical {
            return Err(KeepError::Storage {
                reason: "storage_full",
                os_code: None,
                message: format!(
                    "the filesystem of `{}` is at the critical storage level",
                    folder.display()
                ),
            });
        }
        let mut source = source;
        let (sha256, size) = owner
            .blocking(move || run_files::store_export(&folder, run_epoch, &mut source))
            .await
            .map_err(|error| KeepError::io(&error, "write the Export in the Run's folder"))?;
        Ok(KeptExport { sha256, size })
    }

    /// Packages the Run `run_id`'s `trace/` folder into a whole registered
    /// `run-trace` ZIP archive in the Run's folder (`trace-copies/<sha256>`),
    /// or answers `None` when the Run keeps no trace files yet (ADRs 0031,
    /// 0066, 0102, 0116 and 0122). Fails closed before packaging or writing
    /// anything when durable capture-time masking cannot be verified or the
    /// Run folder's filesystem is at the `critical` storage level.
    ///
    /// # Errors
    ///
    /// `Keep` when the folder cannot take the file or is at `critical`;
    /// `Archive` when capture-time masking cannot be verified or archive
    /// encoding fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave a hidden temporary file beside the trace
    /// copies, never a partial copy.
    pub async fn keep_trace_copy(
        &self,
        run_id: RunId,
    ) -> Result<Option<goodfetch_protocol::run_trace::RunTrace>, TraceCopyError> {
        let stopped = || {
            TraceCopyError::Keep(KeepError::Storage {
                reason: "other",
                os_code: None,
                message: "the engine's Runs have stopped".to_owned(),
            })
        };
        let (plan_only, max_size, gaps, ended, no_trace, masking_state) = if let Ok(live) =
            self.live(run_id.clone()).await
        {
            let max_size = live.trace.max_size();
            let no_trace = live.trace.no_trace_mark();
            let masking_state = run_trace::RunTraceMaskingState {
                live_redaction: Some(live.trace.redaction()),
                lifecycle_ended: false,
                meta: None,
                mask_map: Vec::new(),
            };
            if live.trace.keep() == TraceKeep::Never {
                (true, max_size, Vec::new(), false, no_trace, masking_state)
            } else {
                let _ = live.trace.flush_segments_snapshot().await;
                let mut gaps = live
                    .state
                    .read(run_trace::index::read_gaps)
                    .await
                    .unwrap_or_default();
                gaps.extend(live.trace.gaps_snapshot());
                (
                    false,
                    max_size,
                    run_trace::normalize_gaps(gaps),
                    false,
                    no_trace,
                    masking_state,
                )
            }
        } else {
            let mut reader = self.reader(run_id.clone()).await.map_err(|error| {
                TraceCopyError::Archive(run_trace::TraceArchiveError::MaskingUnverified {
                    reason: format!("could not open run state to verify trace masking: {error}"),
                })
            })?;
            let (lifecycle_ended, meta, mask_map, gaps, report_max_size) = reader
                .read(|connection| {
                    use rusqlite::OptionalExtension as _;
                    let lifecycle: Option<String> = connection
                        .prepare_cached("SELECT lifecycle FROM run")?
                        .query_row([], |row| row.get(0))
                        .optional()?;
                    let lifecycle_ended = lifecycle
                        .as_deref()
                        .is_some_and(|l| l != Lifecycle::Running.as_str());
                    let meta = run_trace::index::read_meta(connection)?;
                    let mask_map = run_trace::index::read_mask_map(connection)?;
                    let gaps = run_trace::index::read_gaps(connection)?;
                    let report_max_size = read_report_trace_max_size(connection);
                    Ok((lifecycle_ended, meta, mask_map, gaps, report_max_size))
                })
                .await
                .map_err(|error| {
                    TraceCopyError::Archive(run_trace::TraceArchiveError::MaskingUnverified {
                        reason: format!(
                            "could not read run state to verify trace masking: {error}"
                        ),
                    })
                })?;
            let plan_only = meta
                .as_ref()
                .is_some_and(|record| !record.retained || record.keep == TraceKeep::Never);
            let no_trace = meta
                .as_ref()
                .and_then(|record| record.no_trace.clone())
                .or_else(|| {
                    meta.as_ref()
                        .is_some_and(|record| !record.retained)
                        .then(|| NoTraceMark {
                            mark: "no_trace".to_owned(),
                            reason: "not_needed".to_owned(),
                            folder: None,
                            stopped_at: None,
                        })
                });
            let masking_state = run_trace::RunTraceMaskingState {
                live_redaction: None,
                lifecycle_ended,
                meta,
                mask_map,
            };
            (
                plan_only,
                report_max_size.unwrap_or(DEFAULT_TRACE_MAX_SIZE),
                if plan_only { Vec::new() } else { gaps },
                lifecycle_ended,
                no_trace,
                masking_state,
            )
        };
        let folder = self.folder(run_id.clone()).await.map_err(|_| stopped())?;
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Governor(answer))
            .await
            .map_err(|_| stopped())?;
        let governor = answered.await.map_err(|_| stopped())?;
        let owner = Arc::clone(&self.limits.owner);
        owner
            .blocking(move || {
                build_trace_copy(TraceCopyArgs {
                    folder: &folder,
                    run_id: &run_id,
                    governor: &governor,
                    plan_only,
                    max_size,
                    gaps: &gaps,
                    ended,
                    no_trace,
                    masking_state: &masking_state,
                })
            })
            .await
    }

    /// A reader of the committed state of the Run `run_id`, which never
    /// takes its writer lock: it follows the Run while this engine's writer
    /// works it, and reads what is committed otherwise.
    ///
    /// # Errors
    ///
    /// `Stopped` when the registry has stopped; whether the Run exists is
    /// the reader's first read's to say.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub async fn reader(&self, run_id: RunId) -> Result<RunReader, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Reader(run_id, answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        answered.await.map_err(|_| RunError::Stopped)?
    }

    /// The progress of the Run `run_id` (ADR 0102): without `after`, as it
    /// is now; given `after`, the position of the value a reader last read,
    /// the latest value after it, once a change comes, so the values in
    /// between are coalesced. A live Run of this engine's is read as its
    /// registry and driver hold it, with the parts its composition reads
    /// from its committed state; any other from its run file, the last
    /// value from here, `writer` as a reader's test of its writer lock
    /// finds it, which never takes the lock.
    ///
    /// # Errors
    ///
    /// `NotFound` when no Run has this Run ID here, `Unavailable` when its
    /// state cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub async fn progress(
        &self,
        run_id: RunId,
        after: Option<u64>,
    ) -> Result<RunProgress, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Progress(run_id.clone(), answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        let Followed {
            changes,
            mut reader,
            parts,
            clock,
        } = answered.await.map_err(|_| RunError::Stopped)??;
        let Some(mut changes) = changes else {
            let folder = reader.folder().to_owned();
            let at = clock.point_in_time();
            return reader
                .read(move |connection| {
                    let writer = match test_writer(&folder) {
                        Ok(Writer::Live) => RunWriter::Live,
                        Ok(Writer::None) | Err(_) => RunWriter::Absent,
                    };
                    let mut progress = progress::committed(connection, writer, at)?;
                    if let Some(progress) = &mut progress {
                        progress::fill(&parts, connection, &TypedParts::default(), progress);
                    }
                    Ok(progress)
                })
                .await?
                .ok_or(RunError::NotFound(run_id));
        };
        let value = loop {
            let ready = {
                let current = changes.borrow_and_update();
                current
                    .ready_after(after)
                    .then(|| current.unencoded(&run_id, clock.point_in_time()))
            };
            if let Some(value) = ready {
                break value;
            }
            if changes.changed().await.is_err() {
                // The registry stopped with the Run live: nothing more
                // comes from here.
                break changes
                    .borrow()
                    .unencoded(&run_id, clock.point_in_time())
                    .last();
            }
        };
        let unfilled = value.clone();
        match reader
            .read(move |connection| Ok(value.filled(&parts, connection)))
            .await
        {
            Ok(value) => Ok(value),
            Err(error) => {
                tracing::warn!(%error, %run_id, "the Run's committed parts of its progress could not be read");
                Ok(unfilled.encoded())
            }
        }
    }

    /// The report of the Run `run_id` (ADR 0102): at once for one that
    /// ended, and at its end for a live one, which the read never ends; a
    /// Run another engine still writes is read again from its run file
    /// every [`REPORT_POLL`] until it ended.
    ///
    /// # Errors
    ///
    /// `NotFound` when no Run has this Run ID here, `Interrupted` when it
    /// has no live writer and has not ended, `Unavailable` when its state
    /// cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub async fn report(&self, run_id: RunId) -> Result<RunReport, RunError> {
        loop {
            match self.ended(run_id.clone()).await {
                Err(RunError::NotFound(_)) => {}
                ended => return ended,
            }
            let mut reader = self.reader(run_id.clone()).await?;
            let folder = reader.folder().to_owned();
            let (recorded, writer) = reader
                .read(move |connection| {
                    let recorded: i64 = connection
                        .prepare_cached("SELECT count(*) FROM run")?
                        .query_row([], |row| row.get(0))?;
                    Ok((recorded > 0, test_writer(&folder).ok()))
                })
                .await?;
            match (recorded, writer) {
                (false, _) => return Err(RunError::NotFound(run_id)),
                (true, Some(Writer::Live)) => {
                    let poll = self.engine.waits().await.run_poll;
                    self.engine.clock().sleep(poll).await;
                }
                (true, _) => return Err(RunError::Interrupted(run_id)),
            }
        }
    }

    /// Assembles a snapshot of the Run's report from its committed state while
    /// it runs, without ending it or taking its writer lock, or returns its
    /// stored report if it already ended (ADR 0139).
    ///
    /// # Errors
    ///
    /// `NotFound` when no Run has this Run ID here, `Unavailable` when its
    /// state cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub async fn report_snapshot(&self, run_id: RunId) -> Result<RunReport, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::ReportSnapshot(run_id.clone(), answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        let ReportSnapshot {
            mut reader,
            parts,
            charging,
            checkpoint,
            no_trace,
            masks,
            clock,
        } = answered.await.map_err(|_| RunError::Stopped)??;
        let limits = match charging {
            Some(charging) => charging.applied().await.unwrap_or_default(),
            None => Vec::new(),
        };
        let id = run_id.clone();
        reader
            .read(move |connection| {
                report::snapshot(
                    connection,
                    report::SnapshotParams {
                        run_id: id,
                        now: clock.point_in_time(),
                        checkpoint,
                        limits,
                        no_trace,
                    },
                    &parts,
                    &masks,
                )
            })
            .await?
            .ok_or(RunError::NotFound(run_id))
    }

    /// Forwards `method` with `params` of the Run `run_id` through the engine
    /// that works it (ADRs 0031 and 0102), when that is another engine, the
    /// owner the Run index names while a reader's test finds its writer lock
    /// held, reached as a Client that needs `needs`: its answer, or `None`
    /// when this engine runs the Run, no engine does, or the owner did not
    /// answer, so the caller can continue locally (from committed state for
    /// reads, or lock-checked local handling for actions like `run.checkpoint`).
    ///
    /// # Errors
    ///
    /// `Forwarded` with the failure the owner answered, `Stopped` when the
    /// registry has stopped.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; when `method` is a live action
    /// (such as `run.checkpoint`), the owner may still carry it out.
    pub async fn through_owner(
        &self,
        run_id: &RunId,
        needs: Product,
        method: &'static str,
        params: Value,
    ) -> Result<Option<Value>, RunError> {
        self.forward_to_owner(run_id, needs, method, params, OnLiveUnanswered::Fallback)
            .await
    }

    /// As [`Self::through_owner`], for a live action (such as `run.pause`)
    /// whose local fallback cannot distinguish a live Run owned elsewhere from
    /// a missing Run: returns `RunError::Busy` when another engine keeps the
    /// Run's writer lock and the owner did not answer.
    ///
    /// # Errors
    ///
    /// `Forwarded` with the failure the owner answered, `Busy` when another
    /// engine holds the writer lock and did not answer, `Stopped` when the
    /// registry has stopped.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting; the owner may still carry out the
    /// forwarded action.
    pub async fn through_owner_or_busy(
        &self,
        run_id: &RunId,
        needs: Product,
        method: &'static str,
        params: Value,
    ) -> Result<Option<Value>, RunError> {
        self.forward_to_owner(run_id, needs, method, params, OnLiveUnanswered::Busy)
            .await
    }

    async fn forward_to_owner(
        &self,
        run_id: &RunId,
        needs: Product,
        method: &'static str,
        params: Value,
        on_unanswered: OnLiveUnanswered,
    ) -> Result<Option<Value>, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Locate(run_id.clone(), answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        let Some(located) = answered.await.map_err(|_| RunError::Stopped)?? else {
            return Ok(None);
        };
        let Located {
            folder,
            index,
            reached_at,
            forwarder,
            tasks,
        } = located;
        let owner = match remote_writer(folder.clone(), run_id, &index, reached_at.as_ref(), &tasks)
            .await
        {
            RemoteWriter::Owned(owner) => owner,
            RemoteWriter::HeldUnowned => {
                return match on_unanswered {
                    OnLiveUnanswered::Fallback => Ok(None),
                    OnLiveUnanswered::Busy => Err(RunError::Busy {
                        run_id: run_id.clone(),
                        folder,
                    }),
                };
            }
            RemoteWriter::Free => return Ok(None),
        };
        match forwarder
            .forward(
                &owner,
                needs,
                method,
                params,
                ForwardDeadline::Default,
                &tasks,
            )
            .await
        {
            ForwardedCall::Answered(Ok(answer)) => Ok(Some(answer)),
            ForwardedCall::Answered(Err(failure)) => Err(RunError::Forwarded(Box::new(failure))),
            ForwardedCall::Cancelled => Err(RunError::Stopped),
            ForwardedCall::Unanswered => match on_unanswered {
                OnLiveUnanswered::Fallback => Ok(None),
                OnLiveUnanswered::Busy => Err(RunError::Busy {
                    run_id: run_id.clone(),
                    folder,
                }),
            },
            ForwardedCall::Unreachable => match on_unanswered {
                OnLiveUnanswered::Fallback => Ok(None),
                OnLiveUnanswered::Busy => {
                    // Re-check whether the writer lock is still held: if the
                    // owner ended the Run meanwhile, fall back so the caller
                    // can answer the ended Run's report.
                    let check_folder = folder.clone();
                    let still_live = tasks
                        .blocking(move || test_writer(&check_folder).ok() == Some(Writer::Live))
                        .await;
                    if still_live {
                        Err(RunError::Busy {
                            run_id: run_id.clone(),
                            folder,
                        })
                    } else {
                        Ok(None)
                    }
                }
            },
        }
    }

    /// The rows of the Run index that `params` names, in its order (ADRs
    /// 0031, 0036 and 0117), each presence kept, Watch runs left out unless
    /// it asks for them. The index is read off the registry.
    ///
    /// # Errors
    ///
    /// `Stopped` when the registry has stopped, and the index's own when it
    /// cannot be read or its marker refuses this engine.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub async fn list(&self, params: RunListParams) -> Result<Vec<RunIndexRow>, ListError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Index(answer))
            .await
            .map_err(|_| ListError::Stopped)?;
        let index = answered.await.map_err(|_| ListError::Stopped)?;
        let rows = index.rows().await?;
        Ok(list::select(rows, &params))
    }

    /// Discards the Run `run_id` for good, so that nothing of it is left
    /// behind (ADRs 0001, 0002, 0015 and 0036): its wrapped data key is
    /// overwritten and its run folder removed, in the per-install layout
    /// its files deleted from the install database, and its Run index row
    /// marked *erased*. A Run already discarded is answered as discarded.
    ///
    /// # Errors
    ///
    /// `Live` when this engine runs it, `InUse` when another engine holds
    /// its writer lock, `NotFound` when no Run has this Run ID, and
    /// `Unavailable` when its state cannot be erased.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after it was sent still discards the Run.
    pub async fn discard(&self, run_id: RunId) -> Result<(), RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Discard(run_id, answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        let result = answered.await.map_err(|_| RunError::Stopped)?;
        if matches!(result, Err(RunError::Unavailable { .. })) {
            self.engine.invalidate_run_state_writability();
        }
        result
    }

    /// Runs `work`, a person's change, in one transaction of the state of
    /// the Run `run_id`, which no engine runs (ADR 0031), and answers what
    /// it answers, as erasing one of its Datasets does: under the Run's
    /// writer lock and a run epoch of its own, with `secure_delete` on, the
    /// run file's WAL truncated after, and every Export kept of the Run
    /// deleted, since one may hold what `work` erased.
    ///
    /// # Errors
    ///
    /// `Live` when this engine runs it, `Discarding` while it is being
    /// discarded, `InUse` when another engine holds its writer lock through
    /// every retry, `NotFound` when no Run has this Run ID, and
    /// `Unavailable` when its state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave `work` committed and the Exports
    /// still kept.
    fn invalidate_if_unavailable<T>(&self, result: &Result<T, RunError>) {
        if matches!(result, Err(RunError::Unavailable { .. })) {
            self.engine.invalidate_run_state_writability();
        }
    }

    async fn begin_edit(&self, run_id: RunId) -> Result<edit::Editing, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Edit(run_id, answer))
            .await
            .map_err(|_| RunError::Stopped)?;
        let result = answered.await.map_err(|_| RunError::Stopped)?;
        self.invalidate_if_unavailable(&result);
        result
    }

    pub async fn edit<T, F>(&self, run_id: RunId, work: F) -> Result<T, RunError>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let editing = self.begin_edit(run_id).await?;
        let result = editing.edit(work).await;
        self.invalidate_if_unavailable(&result);
        result
    }

    /// Runs `work` on the state of the Run `run_id`, `checkpoint_work` on its
    /// kept Checkpoint (`checkpoint.sqlite`, if present), and `folder_work` on
    /// the Run's folder, all under the Run's writer lock with `secure_delete`
    /// on, `VACUUM`, and verified WAL truncation, deleting kept Exports
    /// (ADR 0016).
    ///
    /// # Errors
    ///
    /// As [`Runs::edit`].
    ///
    /// # Cancel safety
    ///
    /// As [`Runs::edit`].
    pub async fn edit_with_checkpoint<T, F, C, D>(
        &self,
        run_id: RunId,
        work: F,
        checkpoint_work: C,
        folder_work: D,
    ) -> Result<(T, u64), RunError>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
        C: FnOnce(&rusqlite::Connection, &mut T) -> rusqlite::Result<u64> + Send + 'static,
        D: FnOnce(&std::path::Path, &mut T) -> std::io::Result<()> + Send + 'static,
    {
        let editing = self.begin_edit(run_id).await?;
        let result = editing
            .edit_with_checkpoint(work, checkpoint_work, folder_work)
            .await;
        self.invalidate_if_unavailable(&result);
        result
    }

    /// Runs `work` in one transaction of the ended Run `run_id`'s state,
    /// under its writer lock and a new run epoch, keeping its kept Exports
    /// intact: for post-Run delivery bookkeeping such as removing retried
    /// dead letters (ADR 0026).
    ///
    /// # Errors
    ///
    /// As [`Runs::edit`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave `work` committed.
    pub async fn update_ended<T, F>(&self, run_id: RunId, work: F) -> Result<T, RunError>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let editing = self.begin_edit(run_id).await?;
        let result = editing.update(work).await;
        self.invalidate_if_unavailable(&result);
        result
    }

    /// Appends `warning` to an ended Run's persisted `warnings` table and
    /// stored `report` JSON idempotently (ADRs 0105, 0116, and 0148).
    ///
    /// Masks `warning`'s `message`, `path`, and `details` against `masks` at
    /// `Scope::Kept` before persisting. Returns `Ok(false)` without writing
    /// when `masks` were interrupted by an earlier panic (ADR 0148).
    ///
    /// # Errors
    ///
    /// As [`Runs::update_ended`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the warning committed.
    pub async fn append_ended_warning(
        &self,
        run_id: RunId,
        warning: RunWarning,
        masks: &Masks,
    ) -> Result<bool, RunError> {
        if masks.is_interrupted() {
            return Ok(false);
        }
        let masks = masks.clone();
        self.update_ended(run_id, move |connection| {
            report::append_ended_warning(connection, &warning, &masks)
        })
        .await
    }

    /// Like [`Runs::update_ended`], but first checks `current` on a fresh
    /// read-only connection under the writer lock. A false answer skips
    /// both the new epoch and `work`, returning `None`.
    ///
    /// # Errors
    ///
    /// As [`Runs::update_ended`], including `Unavailable` if the check fails.
    ///
    /// # Cancel safety
    ///
    /// As [`Runs::update_ended`].
    pub async fn update_ended_if<T, F, P>(
        &self,
        run_id: RunId,
        current: P,
        work: F,
    ) -> Result<Option<T>, RunError>
    where
        T: Send + 'static,
        P: FnOnce(&rusqlite::Connection) -> rusqlite::Result<bool> + Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let editing = self.begin_edit(run_id).await?;
        let result = editing.update_if(current, work).await;
        self.invalidate_if_unavailable(&result);
        result
    }

    /// The same Runs, each Run started through them belonging to the
    /// Daemon's Connection `connection`.
    pub(crate) fn on_connection(&self, connection: ConnectionId) -> Self {
        Self {
            connection: Some(connection),
            behind_gateway: Arc::new(crate::sync::AtomicBool::new(false)),
            ..self.clone()
        }
    }

    /// The same Runs, each Run started or resumed through them resolving
    /// `caller:` Secret references through `client` (ADR 0092).
    pub(crate) fn for_client(&self, client: crate::client::Client) -> Self {
        Self {
            caller: Some(client),
            behind_gateway: Arc::new(crate::sync::AtomicBool::new(false)),
            ..self.clone()
        }
    }

    /// Records whether this handle's Connection sits behind Goodfetch Cloud's
    /// gateway (ADR 0096).
    pub(crate) fn set_behind_gateway(&self, behind_gateway: bool) {
        self.behind_gateway
            .store(behind_gateway, crate::sync::Ordering::Release);
    }

    /// The same Runs, with an independent `behind_gateway` flag set to
    /// `behind_gateway` (ADR 0096).
    pub(crate) fn with_behind_gateway(&self, behind_gateway: bool) -> Self {
        Self {
            behind_gateway: Arc::new(crate::sync::AtomicBool::new(behind_gateway)),
            ..self.clone()
        }
    }

    /// Stops every live Run the Connection `connection` started, as aborted
    /// by its Client (ADR 0078), and waits for their ends; the other
    /// Connections' Runs go on. Answers the ends of the live Runs it
    /// started that outlive it instead, as a CLI command's do, which the
    /// Daemon waits for before it may stop idle.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after it was sent still stops them.
    pub(crate) async fn stop_connection(&self, connection: ConnectionId) -> Outliving {
        let (answer, answered) = oneshot::channel();
        if self
            .commands
            .send(Command::StopConnection(connection, answer))
            .await
            .is_err()
        {
            return Outliving::default();
        }
        let ConnectionEnded {
            stopping,
            outliving,
        } = answered.await.unwrap_or_default();
        for report in stopping {
            let _ = wait_for(report).await;
        }
        outliving
    }

    /// Lets every Run the Daemon's Connection of these Runs starts or
    /// resumes go on once that Connection ends, as a CLI command's does:
    /// each command is a Connection of its own, and a Run outlives the
    /// command that started it (ADRs 0024 and 0088). Nothing on an
    /// Attached engine, whose Runs end with it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the Connection's Runs to stop with it.
    pub(crate) async fn outlive_connection(&self) {
        if let Some(connection) = self.connection {
            let _ = self.commands.send(Command::Outlive(connection)).await;
        }
    }

    /// Binds `handlers` to the Runs started or resumed by this Connection
    /// (ADR 0104), so only this Connection's Runs route calls to its SDK
    /// handlers.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the binding unset.
    pub(crate) async fn set_sdk_handlers(&self, handlers: SdkHandlers) {
        let _ = self
            .commands
            .send(Command::SetSdkHandlers(self.connection, handlers))
            .await;
    }

    /// Returns the SDK handlers registered on this Connection, if any
    /// (ADR 0104).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer and leaves no state changed.
    pub async fn sdk_handlers(&self) -> Option<SdkHandlers> {
        let (answer, answered) = oneshot::channel();
        if self
            .commands
            .send(Command::SdkHandlers(self.connection, answer))
            .await
            .is_err()
        {
            return None;
        }
        answered.await.ok().flatten()
    }

    /// Live Runs currently using the Plugin `name` (ADR 0033, issue 928).
    pub(crate) async fn runs_using_plugin(&self, name: &str) -> Vec<RunId> {
        let (answer, answered) = oneshot::channel();
        if self
            .commands
            .send(Command::LivePlugins(answer))
            .await
            .is_err()
        {
            return Vec::new();
        }
        let Ok(live) = answered.await else {
            return Vec::new();
        };
        let mut using = Vec::new();
        for (run_id, plugins) in live {
            if plugins.is_using(name).await {
                using.push(run_id);
            }
        }
        using
    }

    /// Enforces Plugin revocations from `index` across every live Run, stopping
    /// any running instance whose digest or signer is revoked and auditing each
    /// stop (ADR 0033, issue 911).
    pub(crate) async fn enforce_plugin_revocations(
        &self,
        index: &goodfetch_protocol::plugin::index::PluginIndex,
    ) -> Vec<(RunId, Vec<String>)> {
        let (answer, answered) = oneshot::channel();
        if self
            .commands
            .send(Command::LivePlugins(answer))
            .await
            .is_err()
        {
            return Vec::new();
        }
        let Ok(live) = answered.await else {
            return Vec::new();
        };
        let mut stopped = Vec::new();
        for (run_id, plugins) in live {
            let names = plugins.enforce_revocations(index).await;
            if !names.is_empty() {
                stopped.push((run_id, names));
            }
        }
        stopped
    }

    /// How many Runs are live; none once the registry has stopped.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub(crate) async fn live_count(&self) -> usize {
        let (answer, answered) = oneshot::channel();
        if self
            .commands
            .send(Command::LiveCount(answer))
            .await
            .is_err()
        {
            return 0;
        }
        answered.await.unwrap_or(0)
    }

    /// How many Runs are live, told each time the registry answered a
    /// command that changed it.
    pub(crate) fn live_changes(&self) -> watch::Receiver<usize> {
        self.live.clone()
    }

    /// Whether any live Run is a Collie-named Recipe run (ADR 0096).
    pub(crate) fn has_collie_recipe_runs(&self) -> bool {
        self.collie_recipes.load(crate::sync::Ordering::Acquire) > 0
    }

    /// Downloads a remote object-storage Checkpoint (`s3://`, `gs://`, `az://`)
    /// into a temporary staging file in `run_id`'s folder using `settings` (or
    /// the machine's settings snapshot when `None`). Returns `Ok(None)` when
    /// `raw` is not a valid object-storage URL.
    ///
    /// # Errors
    ///
    /// [`RunError::Secret`] when rotating secret providers fail to validate, or
    /// [`RunError::Unavailable`] on driver configuration or download failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight HTTP download; once the atomic
    /// write starts on a blocking thread, its [`StagedCheckpointFile`] guard is
    /// constructed inside the blocking closure and removes the temporary file
    /// on post-`persist` error or when a cancelled future's result is dropped.
    pub(crate) async fn stage_remote_checkpoint(
        &self,
        run_id: &RunId,
        raw: &str,
        settings: Option<&RunSettings>,
    ) -> Result<Option<StagedCheckpointFile>, RunError> {
        let Ok(crate::checkpoint_storage::Location::Object(object)) =
            crate::checkpoint_storage::Location::parse(raw)
        else {
            return Ok(None);
        };
        let secrets = run_secrets(&self.secrets, settings);
        secrets
            .check_rotating_providers()
            .map_err(|error| RunError::Secret {
                run_id: run_id.clone(),
                error: Box::new(error),
            })?;
        if let Some(client) = &self.caller {
            secrets.answered_by(run_id.clone(), client.clone());
        }
        self.stage_remote_checkpoint_with_secrets(run_id, &object, settings, &secrets)
            .await
            .map(Some)
    }

    /// Shared staging path for [`Runs::stage_remote_checkpoint`] and
    /// [`Runs::resume_unchained`].
    async fn stage_remote_checkpoint_with_secrets(
        &self,
        run_id: &RunId,
        object: &crate::checkpoint_storage::ObjectLocation,
        settings: Option<&RunSettings>,
        secrets: &RunSecrets,
    ) -> Result<StagedCheckpointFile, RunError> {
        let folder = self.folder(run_id.clone()).await?;
        let machine_snapshot;
        let resolved = if let Some(s) = settings {
            s.resolved()
        } else {
            machine_snapshot = self.engine.settings().snapshot().await;
            machine_snapshot
                .resolved()
                .map_err(|error| RunError::Unavailable {
                    run_id: run_id.clone(),
                    folder: folder.clone(),
                    error: error.to_string(),
                })?
        };
        let driver = crate::checkpoint_storage::Driver::from_settings(
            object.scheme,
            resolved,
            secrets,
            Some(run_id),
            self.engine.clock(),
            self.engine.blocking_threads(),
        )
        .await
        .map_err(|error| RunError::Unavailable {
            run_id: run_id.clone(),
            folder: folder.clone(),
            error: error.to_string(),
        })?;
        let bytes = driver
            .download_bytes(object)
            .await
            .map_err(|error| RunError::Unavailable {
                run_id: run_id.clone(),
                folder: folder.clone(),
                error: error.to_string(),
            })?;
        let nonce = self.engine.draw_u64();
        let staged = folder.join(format!(".resume-checkpoint-{nonce}.sqlite"));
        StagedCheckpointFile::write(&self.engine.blocking_threads(), staged, bytes)
            .await
            .map_err(|error| RunError::Unavailable {
                run_id: run_id.clone(),
                folder: folder.clone(),
                error: crate::checkpoint_storage::StoreError::LocalIo(error.to_string())
                    .to_string(),
            })
    }

    /// The fixed settings, Recipe identity and Response recording to check
    /// before reopening the Run, all from the same Run file or Checkpoint.
    ///
    /// # Errors
    ///
    /// `NotFound` for a missing Run, `Format` for an unsupported version,
    /// `Unavailable` for unreadable state or a different Run.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub(crate) async fn recorded_for_resume(
        &self,
        run_id: &RunId,
        checkpoint: Option<&Path>,
    ) -> Result<RecordedResume, RunError> {
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::ReadResume(
                run_id.clone(),
                checkpoint.map(Path::to_owned),
                answer,
            ))
            .await
            .map_err(|_| RunError::Stopped)?;
        let source = answered.await.map_err(|_| RunError::Stopped)??;
        let Some(recorded) = source.decode() else {
            return Err(RunError::Unavailable {
                run_id: run_id.clone(),
                folder: self.folder(run_id.clone()).await?,
                error: "the Run's start inputs or fixed settings are malformed".to_owned(),
            });
        };
        Ok(recorded)
    }

    /// Read the state available locally to check a start's recording
    /// (#4868). A remote Checkpoint has yet to be staged. When checking
    /// the local Run before staging, it may not exist on this machine.
    ///
    /// # Errors
    ///
    /// A failed read or an unsupported Checkpoint cannot rule out strict replay.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub async fn recorded_start(
        &self,
        run_id: &RunId,
        checkpoint: Option<&Path>,
    ) -> Result<Option<RecordedResume>, RunError> {
        if checkpoint
            .and_then(Path::to_str)
            .is_some_and(is_remote_checkpoint)
        {
            return Ok(None);
        }
        match self.recorded_for_resume(run_id, checkpoint).await {
            Ok(recorded) => Ok(Some(recorded)),
            Err(RunError::NotFound(_)) if checkpoint.is_none() => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Whether `raw` names a remote object-storage Checkpoint (`s3://`, `gs://`,
/// `az://`).
pub(crate) fn is_remote_checkpoint(raw: &str) -> bool {
    matches!(
        crate::checkpoint_storage::Location::parse(raw),
        Ok(crate::checkpoint_storage::Location::Object(_))
    )
}

/// The Recipe identity and Response recording kept in canonical `run.inputs`.
fn parse_recorded_inputs(
    inputs_json: &str,
) -> Option<(Option<crate::settings::RunRecipe>, Option<Value>)> {
    let mut inputs = serde_json::from_str::<BTreeMap<StartInput, Value>>(inputs_json).ok()?;
    let recipe = inputs
        .remove(&StartInput::Recipe)
        .map(serde_json::from_value)
        .transpose()
        .ok()?;
    let recording = inputs.remove(&StartInput::Recording);
    // Strict recordings include pinned digests. Their verifier checks
    // those extra fields and gives the recording-specific refusal.
    if let Some(value) = &recording
        && !is_strict_replay(Some(value))
    {
        serde_json::from_value::<goodfetch_protocol::run::Recording>(value.clone()).ok()?;
    }
    Some((recipe, recording))
}

fn is_strict_replay(recording: Option<&Value>) -> bool {
    recording
        .and_then(|value| value.get("mode"))
        .and_then(Value::as_str)
        == Some("strict_replay")
}

impl Runs {
    /// Whether the engine found the Run index's lowest minor raised past
    /// itself (ADR 0098), told once it does.
    pub(crate) fn locked_out_of_the_index(&self) -> watch::Receiver<bool> {
        self.engine.run_index().locked_out()
    }

    /// Whether the engine drains and where its run folders go, answered by
    /// the registry itself: `None` once it stopped or stopped answering.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub(crate) async fn health(&self) -> Option<RegistryHealth> {
        let (answer, answered) = oneshot::channel();
        self.commands.send(Command::Health(answer)).await.ok()?;
        answered.await.ok()
    }

    /// Drains the engine (ADR 0049): from now on it takes no Run, starting
    /// or resuming, and each live Run stops at its next safe point with a
    /// Checkpoint, `stopped` and resumable by its Run ID; answers once the
    /// engine takes no Run, with the [`Draining`] Runs, whose ends
    /// [`Draining::ended`] waits for. Each Run first waits for its declared
    /// Effects' bodies whose owners still hold, at most its `timeout.close`
    /// and never past `effects_by` (ADR 0106), on a task of its own, so the
    /// registry answers meanwhile.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after it was sent still drains: the Runs stop,
    /// and only the answer is lost.
    pub(crate) async fn drain(&self, effects_by: Instant) -> Draining {
        self.drain_excluding(effects_by, BTreeSet::new()).await
    }

    /// Drains the engine as [`Runs::drain`] does, except that Runs in
    /// `exclude` are awaited until they end naturally without receiving
    /// `StopReason::Drain` (used on removal drain after a Partitioned crawl
    /// hands off all its domains so the emptied Partition reaches
    /// `Lifecycle::Finished`, ADR 0054).
    ///
    /// # Cancel safety
    ///
    /// As [`Runs::drain`]'s.
    pub(crate) async fn drain_excluding(
        &self,
        effects_by: Instant,
        exclude: BTreeSet<RunId>,
    ) -> Draining {
        self.drain_for(DrainCause::Asked {
            effects_by,
            exclude,
        })
        .await
    }

    /// Drains the engine as [`Runs::drain`] does, because a part every Run
    /// shares panicked (ADR 0148): each Run's report carries the warning
    /// `engine_panicked`, and each Run stops at once, its declared
    /// Effects' bodies still running cut short.
    ///
    /// # Cancel safety
    ///
    /// As [`Runs::drain`]'s.
    pub(crate) async fn drain_on_panic(&self) -> Draining {
        self.drain_for(DrainCause::Panic).await
    }

    async fn drain_for(&self, cause: DrainCause) -> Draining {
        let (answer, answered) = oneshot::channel();
        if self
            .commands
            .send(Command::Drain(cause, answer))
            .await
            .is_err()
        {
            return Draining(Vec::new());
        }
        Draining(answered.await.unwrap_or_default())
    }

    /// Stops every live Run as aborted by its Client, as an Attached engine
    /// does when its Connection ends (ADR 0078), and waits for their ends.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after it was sent still stops them.
    pub(crate) async fn stop_all(&self) {
        self.stop_all_for(Cause::Asked).await.ended().await;
    }

    /// Stops every live Run as [`Runs::stop_all`] does, because a part
    /// every Run shares panicked on an Attached engine (ADR 0148): each is
    /// `stopped` for the engine's panic, never as aborted by its Client,
    /// and its report carries the warning `engine_panicked`. It waits for
    /// their ends only until `grace` resolves, as the part that panicked
    /// may be what a Run's end, or the registry, waits on: a Run not ended
    /// by then stays as it is, resumable from its run file.
    ///
    /// # Cancel safety
    ///
    /// As [`Runs::stop_all`]'s.
    pub(crate) async fn stop_all_on_panic(&self, grace: impl Future<Output = ()>) -> PanicStop {
        let mut grace = std::pin::pin!(grace);
        let stopping = tokio::select! {
            stopping = self.stop_all_for(Cause::Panic) => stopping,
            () = &mut grace => return PanicStop::Unanswered,
        };
        tokio::select! {
            () = stopping.ended() => PanicStop::Ended,
            () = grace => PanicStop::NotEnded(stopping.not_ended()),
        }
    }

    async fn stop_all_for(&self, cause: Cause) -> Draining {
        let (answer, answered) = oneshot::channel();
        if self
            .commands
            .send(Command::StopAll(cause, answer))
            .await
            .is_err()
        {
            return Draining(Vec::new());
        }
        Draining(answered.await.unwrap_or_default())
    }

    /// Whether the registry's own task panicked (ADR 0148).
    pub(crate) fn registry_panicked(&self) -> bool {
        self.registry.has_panicked()
    }
}

/// How an Attached engine's stop on a panic left its Runs
/// ([`Runs::stop_all_on_panic`]).
#[derive(Debug)]
pub(crate) enum PanicStop {
    /// Each Run it stopped ended in time.
    Ended,
    /// This many Runs it stopped had not ended when the grace passed.
    NotEnded(usize),
    /// The registry had not answered the stop when the grace passed.
    Unanswered,
}

/// The Runs a drain (ADR 0049), or a stop of every live Run, stops.
pub(crate) struct Draining(Vec<watch::Receiver<Option<Ended>>>);

impl Draining {
    /// How many Runs it stops.
    pub(crate) fn count(&self) -> usize {
        self.0.len()
    }

    /// How many of them have not ended yet.
    pub(crate) fn not_ended(&self) -> usize {
        self.0
            .iter()
            .filter(|report| report.borrow().is_none())
            .count()
    }

    /// Answers once every one ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the wait.
    pub(crate) async fn ended(&self) {
        for report in self.0.iter().cloned() {
            let _ = wait_for(report).await;
        }
    }
}

/// A Run's folder as the Run index records it: relative to the per-major
/// folder `per_major` when inside it, absolute otherwise.
fn location(per_major: &Path, folder: &Path) -> String {
    folder
        .strip_prefix(per_major)
        .unwrap_or(folder)
        .to_string_lossy()
        .replace('\\', "/")
}

/// What the end of a Daemon's Connection leaves: the ends of the Runs that
/// stop with it and of those that outlive it.
#[derive(Default)]
struct ConnectionEnded {
    stopping: Vec<watch::Receiver<Option<Ended>>>,
    outliving: Outliving,
}

/// The live Runs that outlived the Daemon's Connection that started them.
#[derive(Default)]
pub(crate) struct Outliving(Vec<watch::Receiver<Option<Ended>>>);

impl Outliving {
    /// Whether no Run outlived it.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Resolves once each of them has ended, or the registry stopped.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: it only waits.
    pub(crate) async fn ended(self) {
        for mut report in self.0 {
            let _ = report.wait_for(Option::is_some).await;
        }
    }
}

async fn wait_for(mut report: watch::Receiver<Option<Ended>>) -> Result<RunReport, RunError> {
    let ended = report
        .wait_for(Option::is_some)
        .await
        .map_err(|_| RunError::Stopped)?;
    match ended.clone().expect("invariant: the wait ends on an end") {
        Ended::Report(report) | Ended::Unwritten(report) => Ok(*report),
        Ended::Unrecorded(exhausted, _) => Err(RunError::ResourcesExhausted(exhausted)),
        Ended::Interrupted(run_id) => Err(RunError::Interrupted(run_id)),
    }
}

/// How a Run's end went: its report, a stop its run file could not record
/// (ADR 0122), or a writer panic that left the Run interrupted (ADR 0148).
#[derive(Clone, Debug)]
enum Ended {
    /// Its end and its report are in its run file.
    Report(Box<RunReport>),
    /// Its end could not be written to its run file for another reason
    /// than its storage: this report, with nothing read from its state, is
    /// the only one there is.
    Unwritten(Box<RunReport>),
    /// The commit recording its stop met a full disk or an I/O error,
    /// carrying how much uncommitted work was rolled back so a later resume's
    /// report states it (ADRs 0122 and 0142).
    Unrecorded(Box<StorageExhausted>, goodfetch_protocol::run::RedoneReport),
    /// Its run file's writer panicked, so its end could not be written and it
    /// is left interrupted with no live writer (ADR 0148).
    Interrupted(RunId),
}

impl Ended {
    /// Its report, unless its end went unrecorded or interrupted.
    fn report(&self) -> Option<&RunReport> {
        match self {
            Self::Report(report) | Self::Unwritten(report) => Some(report),
            Self::Unrecorded(..) | Self::Interrupted(_) => None,
        }
    }
}

/// What the registry keeps of a live Run; its [`LiveRun`] goes to its end
/// once it ends, so the end is the last to hold its writer.
struct Live {
    id: RunId,
    run_instance: Option<RunInstance>,
    run: Option<LiveRun>,
    /// Lets it finish, once `run.finish` does, for its end to read: set
    /// only here (ADR 0145).
    let_finish: watch::Sender<bool>,
    folder: PathBuf,
    kind: RunKind,
    needs: Product,
    tags: Tags,
    inputs: String,
    /// The settings fixed for its life, as its run file keeps them.
    fixed_settings: String,
    ended_by: EndedBy,
    started_at: SystemTime,
    policy_version: Option<String>,
    weakened: Vec<WeakenedSetting>,
    report: watch::Sender<Option<Ended>>,
    writer: Arc<TaskOwner>,
    lock: Arc<File>,
    connection: Option<ConnectionId>,
    /// The last Checkpoint written of it.
    checkpoint: Option<Checkpoint>,
    /// The program's own status line, once it set one.
    progress_message: Option<ProgressMessage>,
    /// Its Lifecycle, which only the Run's table changes: `running` until
    /// its end is decided, then the Lifecycle it ends in.
    lifecycle: Lifecycle,
    /// The worst storage level among the filesystems it writes to, as its
    /// progress last carried it; none while all are `normal`.
    storage: Option<RunStorage>,
    /// The folders whose `low` level its report carries a warning for.
    warned_low: std::collections::BTreeSet<String>,
    /// How many storage samples the governor had begun when it went live.
    /// Its start or resume read its filesystems afresh before then (ADR
    /// 0122), so a sample numbered up to it, read before that, says
    /// nothing of it: such a sample, read at `critical` and handed over
    /// after space was freed, would stop the Run its resume let go on.
    sampled_after: u64,
    /// Its progress, which its readers follow (ADR 0102).
    progress: Progress,
    /// The lines of the raw calls that asked for its end or wait for it,
    /// each written, if its call has not written it, once its end is
    /// decided, before that end closes its Run trace (ADR 0099).
    raw_endings: Vec<Arc<RawCallLine>>,
    /// Keeps the Run's `trace/` folder sampled by the governor while the Run
    /// lives (ADR 0122), deduplicated when on the same filesystem as `folder`.
    _trace_sampled: Held,
    /// Additional essential folder (such as a crawl's WARC folder) sampled by
    /// the governor while the Run lives; `critical` stops the Run resumably
    /// (ADR 0122).
    essential_folder: Option<WatchedFolder>,
    /// Channel feeding raw ending entries that arrive after the Run's end is
    /// decided into `Closing::end` before the trace writer stops (issue 3183).
    closing_endings: Option<mpsc::Sender<ClosingEnding>>,
    /// Whether this Run was counted in `Registry::collie_recipes` when it
    /// went live, stored here so `ended` decrements even after `run.take()`.
    collie_recipe_run: bool,
}

/// A raw ending call queued for a Run whose end is already decided: either its
/// `RawCallLine` (when it found the Run live before `live.run.take()`) or its
/// `RawCallMeta` (when it arrived after `live.run.take()` while `Closing::end`
/// is still running; ADR 0099, issue 3183).
enum ClosingEnding {
    Line(Arc<RawCallLine>),
    Meta(RawCallMeta),
}

/// A folder sampled by the governor and reported in the storage metrics under
/// its `holds` label (ADR 0122).
struct WatchedFolder {
    folder: PathBuf,
    holds: StorageHolds,
    _held: Held,
}

/// What a discard, which runs beside the registry, needs of it.
struct Erasing {
    /// Under whose blocking policy it runs.
    owner: TaskOwner,
    /// What its retries wait on.
    clock: Clock,
    lock_retry_total: std::time::Duration,
    entropy: Entropy,
    /// The VFS run files open through.
    vfs: Option<String>,
    /// The install database, in the per-install layout.
    install: Option<Arc<InstallDatabase>>,
    /// The Run index, as this engine opened it.
    index: RunIndex,
    /// The Response cache, whose entries for the discarded Run are cleared
    /// before `Discarded` releases the Run ID (ADRs 0001 and 0046).
    response_cache: ResponseCache,
}

/// Why the run file a crash left at `off` of the Run `run_id` was not
/// discarded.
struct UncleanDiscard {
    run_id: RunId,
    folder: PathBuf,
    error: discard::DiscardError,
}

/// The error a start of the Run answers.
impl From<UncleanDiscard> for StartError {
    fn from(unclean: UncleanDiscard) -> Self {
        let UncleanDiscard {
            run_id,
            folder,
            error,
        } = unclean;
        match error {
            discard::DiscardError::Held => StartError::InUse { run_id, folder },
            discard::DiscardError::State(error) => StartError::Unavailable {
                run_id,
                folder,
                error: error.to_string(),
            },
            discard::DiscardError::Io(error) => StartError::Unavailable {
                run_id,
                folder,
                error,
            },
        }
    }
}

/// The error a resume of the Run answers.
impl From<UncleanDiscard> for RunError {
    fn from(unclean: UncleanDiscard) -> Self {
        let UncleanDiscard {
            run_id,
            folder,
            error,
        } = unclean;
        match error {
            discard::DiscardError::Held => RunError::InUse { run_id, folder },
            discard::DiscardError::State(error) => RunError::of_state(&run_id, &folder, error),
            discard::DiscardError::Io(error) => RunError::Unavailable {
                run_id,
                folder,
                error,
            },
        }
    }
}

/// How a discard went.
struct Erased {
    run_id: RunId,
    /// Whether the Run's state is gone, so that the registry forgets its
    /// end.
    state_gone: bool,
    /// What its caller is answered.
    answered: Result<(), RunError>,
}

impl Erasing {
    /// Erases the Run `run_id` in `folder` (ADRs 0001, 0036 and 0046): its
    /// state under its writer lock, then its Run index row (marked *erased*),
    /// and finally its Response cache entries via
    /// [`ResponseCache::forget_run`].
    async fn erase(mut self, run_id: RunId, folder: PathBuf) -> Erased {
        let discarding = discard::Discarding {
            owner: &self.owner,
            clock: &self.clock,
            entropy: &mut self.entropy,
            lock_retry_total: self.lock_retry_total,
        };
        let discarded = discard::discard(
            discarding,
            run_id.as_str(),
            &folder,
            self.vfs.as_deref(),
            self.install.as_ref(),
        )
        .await
        .map_err(|error| match error {
            discard::DiscardError::Held => RunError::InUse {
                run_id: run_id.clone(),
                folder: folder.clone(),
            },
            discard::DiscardError::State(error) => RunError::of_state(&run_id, &folder, error),
            discard::DiscardError::Io(error) => RunError::Unavailable {
                run_id: run_id.clone(),
                folder: folder.clone(),
                error,
            },
        });
        let discarded = match discarded {
            Ok(discarded) => discarded,
            Err(error) => {
                return Erased {
                    run_id,
                    state_gone: false,
                    answered: Err(error),
                };
            }
        };
        let listed = self
            .index
            .erase(run_id.clone())
            .await
            .map_err(|error| RunError::of_state(&run_id, &folder, error));
        let answered = match listed {
            Ok(false) if discarded == discard::Discarded::Absent => {
                Err(RunError::NotFound(run_id.clone()))
            }
            Ok(_) => self
                .response_cache
                .forget_run(&run_id)
                .await
                .map_err(|error| RunError::Internal {
                    run_id: run_id.clone(),
                    message: format!(
                        "the Run `{run_id}` was discarded, but the Response cache keeps what it fetched: {error}; `cache clear --run-id {run_id}` deletes it"
                    ),
                }),
            Err(error) => Err(error),
        };
        Erased {
            run_id,
            state_gone: true,
            answered,
        }
    }
}

struct Registry {
    setup: RunsSetup,
    /// The Politeness file the engine's Runs share.
    politeness: Arc<SharedPoliteness>,
    /// The owner of the work it does for every Run, such as following the
    /// governor's samples, whose panic stops the engine (ADR 0148).
    owner: TaskOwner,
    /// The owner of the work it does for one Run, such as publishing its
    /// progress or erasing its state, whose panic ends no other Run and
    /// not the engine (ADR 0148).
    for_one_run: TaskOwner,
    /// The owner of each Run's end: recording it, its takeover and its
    /// last Checkpoint, of one Run too.
    ending_owner: TaskOwner,
    /// Where readers of run state run their blocking reads.
    readers: Arc<TaskOwner>,
    live: BTreeMap<RunId, Live>,
    /// How many Runs `live` holds, told once each command is answered.
    live_count: watch::Sender<usize>,
    /// Shared lock-free count of live Collie-named Recipe runs (ADR 0096).
    collie_recipes: Arc<crate::sync::AtomicU64>,
    /// What it keeps of the Runs this engine ended: nothing of most
    /// (`runs::ended`).
    ended: EndedRuns,
    runs: mpsc::WeakSender<Command>,
    /// What its Runs charge against.
    limits: Arc<Limits>,
    /// The machine's identity, read once.
    machine: Machine,
    /// The Runs whose disk work the last command sent beside the loop,
    /// which the loop marks busy before it takes the next one; it keeps
    /// the commands that wait meanwhile itself, since they are not `Sync`.
    turned_busy: Vec<RunId>,
    /// The owner of that disk work, of one Run: its blocking reads and
    /// writes, a start's and a resume's.
    disk: Arc<TaskOwner>,
    /// Whether the engine drains, taking no Run (ADR 0049).
    draining: bool,
    /// The Daemon's Connections whose Runs go on once they end: the CLI's,
    /// one per command.
    outliving: std::collections::BTreeSet<ConnectionId>,
    /// The SDK handlers declared by each Connection (ADR 0104): keyed by
    /// `Option<ConnectionId>` (`None` on an Attached engine, `Some(id)` per
    /// Daemon Connection) so each Client's Runs route only to its own Client.
    sdk_handlers: BTreeMap<Option<ConnectionId>, SdkHandlers>,
    /// The Runs a start found finished: a later call that ends one did
    /// nothing, which its report says (ADR 0102).
    found_ended: std::collections::BTreeSet<RunId>,
    /// The engine's folders the governor samples while the registry lives:
    /// the run folders', the Goodfetch home and the temporary folder (ADR
    /// 0122).
    sampled: Vec<Held>,
    /// Extra folders contributed by Product crates (such as Foxhound's
    /// configured `warc.folder`) sampled while the registry lives and reported
    /// under their `holds` label (ADR 0122).
    configured_folders: Vec<WatchedFolder>,
    /// The Runs whose stop their run file could not record, left
    /// interrupted until a start with their ID resumes them (ADR 0122).
    unrecorded: BTreeMap<RunId, Box<StorageExhausted>>,
    /// Rolled-back work from unrecorded storage stops, carried into the
    /// resumed Run's report once space is freed (ADRs 0122 and 0142).
    unrecorded_redone: BTreeMap<RunId, goodfetch_protocol::run::RedoneReport>,
    /// Where the governor's last resort stands: it stops one Run at a time.
    memory_stop: MemoryStop,
    /// Most recent `LastResort` sample received, re-checked immediately when a
    /// person releases Live view control (ADR 0040).
    last_resort_latest: LastResort,
    /// The Runs being discarded, beside the registry: no start, resume or
    /// read of one is taken until its discard ends.
    discarding: std::collections::BTreeSet<RunId>,
}

/// Where the read of the machine's identity stands (ADR 0056): read once,
/// beside the registry, by the first resume of a Run bound to its machine.
enum Machine {
    /// Not read yet.
    Unread,
    /// Being read, for these.
    Reading(Vec<oneshot::Sender<Result<String, RunError>>>),
    /// Read.
    Read(String),
}

/// Where the governor's last resort stands (ADR 0040): it stops one Run at
/// a time, and measures again before it stops another.
#[derive(Clone, Debug, PartialEq, Eq)]
enum MemoryStop {
    /// No Run is being stopped for it.
    Idle,
    /// This Run is being stopped for it.
    Stopping(RunId),
    /// The Run it stopped ended: only a sample past this number, read
    /// wholly after that end, may stop another.
    After(u64),
}

/// What a resumed Run's report lists as weakened: `listed`, what it listed,
/// joined by the settings the resume's own `settings` weaken, recorded in
/// `state` when they add any, so that the report says what ran (ADR 0016).
async fn joined_weakened(
    listed: &[WeakenedSetting],
    settings: Option<&RunSettings>,
    state: &RunState,
) -> Result<Vec<WeakenedSetting>, RunStateError> {
    let mut weakened = listed.to_vec();
    for setting in settings
        .map(|settings| settings.resolved().weakened())
        .unwrap_or_default()
    {
        if !weakened.iter().any(|kept| kept.key == setting.key) {
            weakened.push(setting);
        }
    }
    if weakened.len() > listed.len() {
        let recording = weakened.clone();
        state
            .write(move |connection| folder::record_weakened(connection, &recording))
            .await?;
    }
    Ok(weakened)
}

/// What a resume's `settings` change of the Run whose run file `recorded`
/// was read and whose state is `state`: what its report lists as
/// weakened, as [`joined_weakened`] says, and the settings that differ
/// from those it ran with, recorded in `state` as those it runs with from
/// the resume on when any differs (ADR 0102).
async fn applied(
    recorded: &folder::Recorded,
    settings: Option<&RunSettings>,
    state: &RunState,
    run_folder: &Path,
) -> Result<(Vec<WeakenedSetting>, Vec<ChangedSetting>), RunStateError> {
    let weakened = joined_weakened(&recorded.weakened, settings, state).await?;
    let resumed = ChangeableSettings::of(settings);
    let changed = resumed.changed(&recorded.setting_digests, state.epoch());
    if !changed.is_empty() {
        let kept = resumed.kept();
        let trace_keep_changed = changed.iter().any(|change| change.key == TRACE_KEEP.name);
        let redaction_changed = changed
            .iter()
            .any(|change| change.key == SECURITY_REDACTION.name);
        let new_trace_keep = settings
            .and_then(|s| TraceKeep::parse(s.resolved().get::<&str>(&TRACE_KEEP)))
            .unwrap_or(TraceKeep::WhenNeeded);
        let new_redaction_enabled =
            settings.is_none_or(|s| s.resolved().get::<bool>(&SECURITY_REDACTION));
        let trace_folder = run_folder.join("trace");
        state
            .write(move |connection| {
                folder::record_setting_digests(connection, &kept)?;
                if trace_keep_changed || redaction_changed {
                    let no_trace = (new_trace_keep == TraceKeep::Never).then(|| {
                        run_trace::TraceStopped::kept_never(&trace_folder).to_no_trace_mark()
                    });
                    run_trace::index::record_initial_meta(
                        connection,
                        new_trace_keep,
                        no_trace.as_ref(),
                        new_redaction_enabled,
                    )?;
                }
                Ok(())
            })
            .await?;
    }
    Ok((weakened, changed))
}

/// Records each of `changed`, the settings a resume changed, in `run`'s
/// Run trace (ADR 0102). A line that cannot be written is logged and the
/// resume goes on: the run file already runs the Run under the changes.
async fn trace_changes(run: &LiveRun, changed: &[ChangedSetting]) {
    for change in changed {
        if let Err(error) = run.shared.trace.setting_changed(change).await {
            tracing::warn!(
                %error,
                key = change.key,
                "a changed setting cannot be written to the Run trace"
            );
        }
    }
}

impl Registry {
    async fn run(
        mut self,
        mut mailbox: mpsc::Receiver<Command>,
        startup: Pin<Box<dyn Future<Output = ()> + Send>>,
        startup_done: watch::Sender<bool>,
    ) {
        // No command is answered before the reclaim ends, so a Run starts
        // on a ledger holding its major's managed Limits and rid of dead
        // runs' Slices, and an answered Run call says the engine's startup
        // writes are done.
        startup.await;
        self.reclaim().await;
        let _ = startup_done.send(true);
        self.rebuild_orphaned_rows().await;
        self.follow_governor();
        let mut queues = Queues::new();
        loop {
            // The calls a Run's disk work kept waiting go before the
            // mailbox, in the order they came (`beside`).
            let (command, order) = match queues.next() {
                Some(next) => next,
                None => match mailbox.recv().await {
                    Some(command) => (command, Order::Arrived),
                    None => break,
                },
            };
            if let Command::Done(run_id) = &command {
                if let Some(run_id) = run_id {
                    queues.done(run_id);
                }
                continue;
            }
            let reach = command.reach();
            let Some(command) = queues.unless_waiting(command, reach, order) else {
                continue;
            };
            if let Some(command) = self.unless_discarding(command) {
                self.ending_line(&command);
                self.answer(command).await;
                let live = self.live.len();
                self.live_count
                    .send_if_modified(|count| std::mem::replace(count, live) != live);
            }
            for run_id in self.turned_busy.drain(..) {
                queues.busy(&run_id);
            }
        }
        self.readers.wait().await;
        self.ending_owner.wait().await;
        self.for_one_run.wait().await;
        self.disk.wait().await;
        self.owner.wait().await;
    }

    /// Does `work`, the disk work of the Run `run_id` or of none, beside
    /// the loop, which keeps the calls on that Run waiting until it ends
    /// and answers every other meanwhile (`beside`). A panic in it ends it
    /// too, then goes on to its owner, of one Run.
    fn beside(&mut self, run_id: Option<RunId>, work: impl Future<Output = ()> + Send + 'static) {
        use futures_util::FutureExt as _;
        if let Some(run_id) = &run_id {
            self.turned_busy.push(run_id.clone());
        }
        let registry = self.runs.clone();
        self.for_one_run.spawn(async move {
            let ended = std::panic::AssertUnwindSafe(work).catch_unwind().await;
            if let Some(registry) = registry.upgrade() {
                let _ = registry.send(Command::Done(run_id)).await;
            }
            if let Err(panic) = ended {
                std::panic::resume_unwind(panic);
            }
        });
    }

    /// Sends `answer` what `reply` answers for the Run `run_id`: now, or
    /// once its disk work beside the loop is done.
    fn reply<T: Send + 'static>(
        &mut self,
        run_id: &RunId,
        reply: Reply<T>,
        answer: oneshot::Sender<T>,
    ) {
        match reply {
            Reply::Now(answered) => _ = answer.send(answered),
            Reply::Later(work) => self.beside(Some(run_id.clone()), async move {
                let _ = answer.send(work.await);
            }),
        }
    }

    /// Handles `command`, one of a Run the engine is not discarding.
    async fn answer(&mut self, command: Command) {
        match command {
            Command::Start(request, _, answer) if self.draining => {
                let _ = answer.send(Err(StartError::Draining {
                    run_id: request.start.run_id,
                }));
            }
            Command::Resume(request, _, answer) if self.draining => {
                let _ = answer.send(Err(RunError::Draining(request.resume.run_id)));
            }
            Command::Drain(cause, answer) => _ = answer.send(self.drain(cause).await),
            Command::Start(start, client, answer) => {
                self.start(start, client, answer);
            }
            Command::Finish(run_id, letting, _, answer) => {
                let finished = self.finish(&run_id, letting).await;
                self.reply(&run_id, finished, answer);
            }
            Command::ProgressMessage(run_id, message, answer) => {
                self.progress_message(run_id, message, answer);
            }
            Command::Abort(run_id, by, forwarded, raw, answer) => {
                let aborted = self.abort(&run_id, by, forwarded, raw).await;
                self.reply(&run_id, aborted, answer);
            }
            Command::End(origin, end) => self.end_origin(&origin, end).await,
            Command::Panicked(origin) => self.panicked(&origin).await,
            Command::Uses(run_id, product) => self.uses(&run_id, product),
            Command::Ended(run_id, ended) => self.ended(run_id, *ended),
            Command::StopAll(cause, answer) => _ = answer.send(self.stop_all(cause).await),
            Command::StopConnection(connection, answer) => {
                _ = answer.send(self.connection_ended(connection).await);
            }
            Command::Outlive(connection) => _ = self.outliving.insert(connection),
            Command::SetSdkHandlers(connection, handlers) => {
                _ = self.sdk_handlers.insert(connection, handlers);
            }
            Command::SdkHandlers(connection, answer) => {
                _ = answer.send(self.sdk_handlers.get(&connection).cloned());
            }
            Command::LiveCount(answer) => _ = answer.send(self.live.len()),
            Command::LivePlugins(answer) => _ = answer.send(self.live_plugins()),
            Command::Health(answer) => _ = answer.send(self.health()),
            Command::Folder(run_id, answer) => _ = answer.send(self.folder(&run_id)),
            Command::Governor(answer) => _ = answer.send(self.setup.governor.clone()),
            Command::Live(run_id, answer) => _ = answer.send(self.live_run(run_id)),
            Command::Checkpoint(run_id, location, answer) => {
                self.checkpoint(run_id, location, answer);
            }
            Command::Checkpointed(run_id, checkpoint) => self.checkpointed(&run_id, *checkpoint),
            Command::Stop(run_id, reason, location, _, answer) => {
                let stopped = self.stop(&run_id, reason, location).await;
                self.reply(&run_id, stopped, answer);
            }
            Command::GenerateId(answer) => _ = answer.send(self.generated_id()),
            Command::ReadResume(run_id, checkpoint, answer) => {
                self.read_resume(run_id, checkpoint, answer);
            }
            Command::Resume(request, client, answer) => {
                self.resume(request, client, answer);
            }
            Command::Machine(answer) => self.machine(answer),
            Command::SafeStop(run_id, by, timeout, expected_instance, raw, answer) => {
                let stopped = self.safe_stop(&run_id, by, timeout, expected_instance, raw);
                self.reply(&run_id, stopped, answer);
            }
            Command::Reader(run_id, answer) => _ = answer.send(Ok(self.reader(&run_id))),
            Command::Progress(run_id, answer) => _ = answer.send(Ok(self.followed(&run_id))),
            Command::ReportSnapshot(run_id, answer) => {
                _ = answer.send(Ok(self.report_snapshot(&run_id)));
            }
            Command::Locate(run_id, answer) => _ = answer.send(Ok(self.locate(&run_id))),
            Command::Index(answer) => _ = answer.send(self.setup.engine.run_index().clone()),
            Command::Discard(run_id, answer) => self.discard(run_id, answer),
            Command::Edit(run_id, answer) => self.edit(run_id, answer),
            Command::Discarded(erased, answer) => self.discarded(*erased, answer),
            Command::Storage(sample) => self.storage(&sample),
            Command::StorageFailed(folder) => self.storage_failed(&folder),
            Command::RunStorage(id, action) => self.run_storage(&id, action),
            Command::LastResort(last_resort) => self.last_resort(last_resort),
            Command::PersonHoldReleased => self.person_hold_released(),
            // The loop takes it before any command waits.
            Command::Done(_) => {}
            Command::Decide(decision) => self.decide(*decision),
        }
    }

    /// Ends the live Run matching `origin`, upgrading a generic storage stop
    /// reason when the Run already recorded an essential write failure.
    async fn end_origin(&mut self, origin: &Arc<end::Origin>, mut end: End) {
        let Some(live) = self.live_origin(origin) else {
            return;
        };
        if let End::Stopped(
            reason @ StopReason::Resources {
                resource: goodfetch_protocol::run::Resource::Storage,
                ..
            },
        ) = &mut end
            && let Some(failed) = live
                .run
                .as_ref()
                .and_then(|run| run.shared.essential_write_failed.borrow().clone())
        {
            *reason = failed;
        }
        let _ = self.end_or_report(&origin.run_id, end).await;
    }

    /// Stops every live Run for `cause` and answers the waits for their reports.
    async fn stop_all(&mut self, cause: Cause) -> Vec<watch::Receiver<Option<Ended>>> {
        let ids: Vec<RunId> = self.live.keys().cloned().collect();
        match cause {
            Cause::Asked => self.stop_by_client(ids).await,
            Cause::Panic => self.stop_on_panic(ids).await,
        }
    }

    /// Records the latest completed `checkpoint` on the live Run `run_id`.
    fn checkpointed(&mut self, run_id: &RunId, checkpoint: Checkpoint) {
        if let Some(live) = self.live.get_mut(run_id) {
            live.progress.record_checkpoint(checkpoint.time);
            live.checkpoint = Some(checkpoint);
        }
    }

    /// Has the governor sample the engine's own folders, and hands each of
    /// its storage samples to the registry (ADR 0122).
    fn sample_storage(&mut self) {
        self.sampled = self
            .setup
            .governor
            .sample_together(self.engine_folders().sampled());
        let mut samples = self.setup.governor.storage();
        let registry = self.runs.clone();
        let token = self.owner.token().clone();
        let resolvers = self.setup.sampled_folders.clone();
        let settings = self.setup.engine.settings().clone();
        self.owner.spawn(async move {
            let mut last_configured: Vec<(StorageHolds, PathBuf)> = Vec::new();
            let mut unread = None;
            let mut first = true;
            loop {
                if !resolvers.is_empty() {
                    let snapshot = settings.snapshot().await;
                    match snapshot.resolved() {
                        Ok(resolved) => {
                            if let Some(configured) = resolve_configured_folders(
                                resolved,
                                &resolvers,
                                &mut last_configured,
                            ) {
                                let Some(registry) = registry.upgrade() else {
                                    return;
                                };
                                if registry
                                    .send(Command::Decide(Box::new(
                                        Decision::WatchConfiguredFolders(configured),
                                    )))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                        Err(error) => {
                            if !unread
                                .as_ref()
                                .is_some_and(|warned| Arc::ptr_eq(warned, &snapshot))
                            {
                                tracing::warn!(
                                    %error,
                                    "storage sampling settings cannot be read: keeping previous configured folders"
                                );
                                unread = Some(Arc::clone(&snapshot));
                            }
                        }
                    }
                }
                if first {
                    first = false;
                } else {
                    let sample = Arc::clone(&samples.borrow_and_update());
                    let Some(registry) = registry.upgrade() else {
                        return;
                    };
                    if registry.send(Command::Storage(sample)).await.is_err() {
                        return;
                    }
                }
                tokio::select! {
                    () = token.cancelled() => return,
                    changed = samples.changed() => if changed.is_err() { return },
                }
            }
        });
    }

    /// Registers extra folders contributed by Product crates (such as
    /// Foxhound's configured `warc.folder`) with the governor so their
    /// filesystems appear in the storage metrics (ADR 0122).
    fn watch_configured_folders(&mut self, folders: Vec<(StorageHolds, PathBuf)>) {
        let held = self
            .setup
            .governor
            .sample_together(folders.iter().map(|(_, folder)| folder.clone()));
        self.configured_folders = folders
            .into_iter()
            .zip(held)
            .map(|((holds, folder), held)| WatchedFolder {
                folder,
                holds,
                _held: held,
            })
            .collect();
    }

    /// Hands the governor's storage samples (ADR 0122) and whether each
    /// sample found it at its last resort (ADR 0040) to the registry.
    fn follow_governor(&mut self) {
        self.sample_storage();
        self.follow_last_resort();
        self.follow_person_release();
    }

    /// Wakes the registry whenever any browser leaves `PageHold::Person` so
    /// active memory last-resort acts immediately once a person hands back or
    /// leaves (ADR 0040).
    fn follow_person_release(&self) {
        let mut released = self.setup.governor.person_hold_released();
        let registry = self.runs.clone();
        let token = self.owner.token().clone();
        self.owner.spawn(async move {
            loop {
                tokio::select! {
                    () = token.cancelled() => return,
                    changed = released.changed() => if changed.is_err() { return },
                }
                let _ = *released.borrow_and_update();
                let Some(registry) = registry.upgrade() else {
                    return;
                };
                if registry.send(Command::PersonHoldReleased).await.is_err() {
                    return;
                }
            }
        });
    }

    /// Hands each of the governor's samples, whether it found it at its
    /// last resort, to the registry (ADR 0040).
    fn follow_last_resort(&self) {
        let mut samples = self.setup.governor.last_resort();
        let registry = self.runs.clone();
        let token = self.owner.token().clone();
        self.owner.spawn(async move {
            loop {
                tokio::select! {
                    () = token.cancelled() => return,
                    changed = samples.changed() => if changed.is_err() { return },
                }
                let last_resort = *samples.borrow_and_update();
                let Some(registry) = registry.upgrade() else {
                    return;
                };
                if registry
                    .send(Command::LastResort(last_resort))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
    }

    /// Acts on a sample at the governor's last resort (ADR 0040): the live
    /// Run with the largest footprint, never one a person holds a page of,
    /// checkpoints and stops at its next safe point with
    /// `resource: "memory"`; while it stops, and until a sample read wholly
    /// after its end, no other Run is stopped.
    fn last_resort(&mut self, last_resort: LastResort) {
        self.last_resort_latest = last_resort;
        match self.memory_stop {
            MemoryStop::Stopping(_) => return,
            MemoryStop::After(after) if last_resort.sample <= after => return,
            MemoryStop::After(_) | MemoryStop::Idle => self.memory_stop = MemoryStop::Idle,
        }
        if !last_resort.reached {
            return;
        }
        let candidates = self.live.values().filter_map(|live| {
            let run = live
                .run
                .as_ref()
                .filter(|run| !run.identity.is_stopping())?;
            Some(((live.id.clone(), run), run.shared.governor.share().weight()))
        });
        let Some((run_id, run)) = last_resort_run(candidates) else {
            return;
        };
        tracing::warn!(
            run_id = %run_id,
            "memory stayed critical at the governor's floor: the Run with the largest footprint stops"
        );
        stop_at_safe_point(
            run,
            StopReason::Resources {
                resource: goodfetch_protocol::run::Resource::Memory,
                folder: None,
            },
        );
        self.memory_stop = MemoryStop::Stopping(run_id);
    }

    /// Re-checks active memory last-resort once a person releases Live view
    /// control (ADR 0040); critical-storage handback waits live in
    /// `wait_for_handback_or_essential_failure`.
    fn person_hold_released(&mut self) {
        if self.last_resort_latest.reached {
            self.last_resort(self.last_resort_latest);
        }
    }

    /// Records the storage metrics for the engine's own folders plus any
    /// configured or live-Run extra folders, picking the worst filesystem per
    /// `holds` label (ADR 0122).
    fn record_storage_metrics(&self, folders: &EngineFolders, sample: &StorageSample) {
        let extra = self
            .configured_folders
            .iter()
            .chain(
                self.live
                    .values()
                    .filter_map(|live| live.essential_folder.as_ref()),
            )
            .map(|watched| (watched.holds, watched.folder.as_path()));
        self.setup
            .metrics
            .storage(collect_storage_metrics(folders, extra, sample));
    }

    /// Acts on a storage sample (ADR 0122): each live Run with an essential
    /// write on a filesystem at `critical` (its run file, or the Usage
    /// ledger and the Politeness file in the Goodfetch home) stops at its
    /// next safe point; each Run's progress carries the worst level among
    /// its filesystems when it changes, and its report a `storage_low`
    /// warning for each folder found at `low` or worse; a Run ignores a
    /// sample begun before it went live, which its start or resume's fresh
    /// read supersedes. The runtime's metrics record the filesystem of run
    /// state (the install database's in the per-install layout, the run
    /// folders' otherwise), of the Goodfetch home and of the temporary
    /// folder, each labelled by what it holds, so one filesystem holding
    /// several gives each its series.
    fn storage(&mut self, sample: &StorageSample) {
        let folders = self.engine_folders();
        self.record_storage_metrics(&folders, sample);
        let (home, temporary) = (&folders.home, &folders.temporary);
        let install = self
            .setup
            .install
            .as_ref()
            .map(|install| install.folder().to_owned());
        for live in self.live.values_mut() {
            let Some(run) = &live.run else {
                continue;
            };
            if sample.number <= live.sampled_after {
                continue;
            }
            let run_state = install.as_ref().unwrap_or(&live.folder);
            let trace_folder = live.folder.join("trace");
            let trace_fs = sample.of(&trace_folder).or_else(|| sample.of(&live.folder));
            if let Some(fs) = trace_fs {
                apply_trace_storage_level(
                    run,
                    trace_folder.clone(),
                    fs.level,
                    self.setup.engine.clock(),
                );
            }
            let extra_essential = live
                .essential_folder
                .as_ref()
                .map(|watched| &watched.folder);
            let essential = [Some(run_state), Some(home), extra_essential];
            if let Some(folder) = essential
                .into_iter()
                .flatten()
                .find(|folder| sample.of(folder).is_some_and(Filesystem::is_critical))
            {
                // ADR 0122: block new admissions immediately and request the
                // safe-point stop; `watch_safe_points` keeps the handback rule
                // while a person holds a page in the Live view and stops once
                // the person hands back or leaves (or an essential write fails).
                run.shared.governor.share().set_admissions_blocked(true);
                stop_at_safe_point(
                    run,
                    StopReason::Resources {
                        resource: goodfetch_protocol::run::Resource::Storage,
                        folder: Some(folder.display().to_string()),
                    },
                );
            }
            let mut watched: Vec<&PathBuf> =
                vec![&live.folder, &trace_folder, run_state, home, temporary];
            if let Some(folder) = extra_essential {
                watched.push(folder);
            }
            let Some((folder, filesystem)) = worst(sample, &watched) else {
                continue;
            };
            let storage = RunStorage {
                level: filesystem.level,
                folder: folder.display().to_string(),
                free_bytes: filesystem.free,
            };
            let was = live
                .storage
                .as_ref()
                .map_or(StorageLevel::Normal, |storage| storage.level);
            let refresh = (storage.level != StorageLevel::Normal
                && live.storage.as_ref() != Some(&storage))
                || (storage.level == StorageLevel::Normal && was != StorageLevel::Normal);
            if refresh {
                live.storage = Some(storage.clone());
                live.progress.set_storage(storage);
            }
            warn_low_storage_devices(&mut live.warned_low, run, sample, &watched);
        }
    }

    /// Stops every live Run at its next safe point, as at `critical`, after
    /// a write of a file they all depend on, in `folder`, met a full disk or
    /// an I/O error (ADR 0122).
    fn storage_failed(&self, folder: &Path) {
        for run in self.live.values().filter_map(|live| live.run.as_ref()) {
            let reason = StopReason::Resources {
                resource: goodfetch_protocol::run::Resource::Storage,
                folder: Some(folder.display().to_string()),
            };
            run.shared.governor.share().set_admissions_blocked(true);
            record_essential_write_failed(&run.shared.essential_write_failed, reason.clone());
            stop_at_safe_point(run, reason);
        }
    }

    /// Dispatches a per-Run storage action (ADR 0122).
    fn run_storage(&mut self, run_id: &RunId, action: RunStorageAction) {
        match action {
            RunStorageAction::WatchEssential(folder, holds, done) => {
                self.watch_essential_folder(run_id, folder, holds, done);
            }
            RunStorageAction::Failed(folder, done) => {
                self.run_storage_failed(run_id, &folder);
                let _ = done.send(());
            }
        }
    }

    /// Registers an additional essential folder (such as a crawl's WARC
    /// folder) on a live Run so the governor samples its filesystem, checks
    /// its current level immediately on the Run's blocking pool, stops the Run
    /// if already `critical`, and reports whether it was `critical` on `done`
    /// (ADR 0122).
    fn watch_essential_folder(
        &mut self,
        run_id: &RunId,
        folder: PathBuf,
        holds: StorageHolds,
        done: oneshot::Sender<bool>,
    ) {
        let Some(live) = self.live.get_mut(run_id) else {
            let _ = done.send(false);
            return;
        };
        let held = self.setup.governor.sample(folder.clone());
        live.essential_folder = Some(WatchedFolder {
            folder: folder.clone(),
            holds,
            _held: held,
        });
        let Some(run) = live.run.clone() else {
            let _ = done.send(false);
            return;
        };
        let governor = self.setup.governor.clone();
        let owner = run.identity.owner().clone();
        owner.clone().spawn(async move {
            let check_folder = folder.clone();
            let critical = owner
                .blocking(move || {
                    governor
                        .storage_at(&check_folder)
                        .is_some_and(|fs| fs.is_critical())
                })
                .await;
            if critical {
                run.shared.governor.share().set_admissions_blocked(true);
                stop_at_safe_point(
                    &run,
                    StopReason::Resources {
                        resource: goodfetch_protocol::run::Resource::Storage,
                        folder: Some(folder.display().to_string()),
                    },
                );
            }
            let _ = done.send(critical);
        });
    }

    /// Stops one live Run at its next safe point, as at `critical`, after one
    /// of its own essential writes (such as WARC output) met a full disk or an
    /// I/O error (ADR 0122).
    fn run_storage_failed(&self, run_id: &RunId, folder: &Path) {
        let Some(run) = self.live.get(run_id).and_then(|live| live.run.as_ref()) else {
            return;
        };
        let reason = StopReason::Resources {
            resource: goodfetch_protocol::run::Resource::Storage,
            folder: Some(folder.display().to_string()),
        };
        run.shared.governor.share().set_admissions_blocked(true);
        record_essential_write_failed(&run.shared.essential_write_failed, reason.clone());
        stop_at_safe_point(run, reason);
    }

    /// Takes no Run from now on, stops each live Run for the drain with a
    /// Checkpoint, warned first when `cause` is a panic, and answers the
    /// waits for their reports. Asked to drain, each Run is first asked to
    /// stop at its next safe point, so it admits nothing new, and waits on
    /// a task of its own for its declared Effects' bodies whose owners
    /// still hold, never past `effects_by`, then asks its end.
    async fn drain(&mut self, cause: DrainCause) -> Vec<watch::Receiver<Option<Ended>>> {
        self.draining = true;
        let ids: Vec<RunId> = self.live.keys().cloned().collect();
        let mut reports = Vec::new();
        for run_id in ids {
            let effects_by = match &cause {
                DrainCause::Asked {
                    effects_by,
                    exclude,
                } => {
                    if exclude.contains(&run_id) {
                        if let Some(live) = self.live.get(&run_id) {
                            reports.push(live.report.subscribe());
                        }
                        continue;
                    }
                    Some(*effects_by)
                }
                DrainCause::Panic => {
                    self.warn_engine_panicked(&run_id).await;
                    None
                }
            };
            let waiting = effects_by.and_then(|by| {
                let live = self.live.get(&run_id)?;
                Some((live.run.clone()?, live.report.subscribe(), by))
            });
            if let Some((run, report, by)) = waiting {
                let registry = self.runs.clone();
                stop_at_safe_point(&run, StopReason::Drain);
                self.for_one_run.spawn(async move {
                    run.shared.send_window.settle(Some(by)).await;
                    if let Some(registry) = registry.upgrade() {
                        let end = End::Stopped(StopReason::Drain);
                        let origin = Arc::clone(&run.shared.end.origin);
                        let _ = registry.send(Command::End(origin, end)).await;
                    }
                });
                reports.push(report);
                continue;
            }
            // A live Run's end is decided here, with no disk work beside.
            let stopped = self.stop(&run_id, StopReason::Drain, None).await;
            if let Ok(report) = stopped.resolve().await {
                reports.push(report);
            }
        }
        reports
    }

    /// Stops each of `ids` as aborted by its Client, and answers the waits
    /// for their reports.
    async fn stop_by_client(&mut self, ids: Vec<RunId>) -> Vec<watch::Receiver<Option<Ended>>> {
        let mut reports = Vec::new();
        for run_id in ids {
            let end = End::Stopped(Aborter::by(StoppedBy::Client).reason());
            if let Ok(report) = self.end_or_report(&run_id, end).await.resolve().await {
                reports.push(report);
            }
        }
        reports
    }

    /// Takes no Run from now on, stops each of `ids` for its Attached
    /// engine's panic (ADR 0148), its report warned first, and answers the
    /// waits for their reports.
    async fn stop_on_panic(&mut self, ids: Vec<RunId>) -> Vec<watch::Receiver<Option<Ended>>> {
        self.draining = true;
        let mut reports = Vec::new();
        for run_id in ids {
            self.warn_engine_panicked(&run_id).await;
            let end = End::Stopped(StopReason::EnginePanicked);
            if let Ok(report) = self.end_or_report(&run_id, end).await.resolve().await {
                reports.push(report);
            }
        }
        reports
    }

    /// Hands the warning `engine_panicked` over to the report of the live
    /// Run `run_id`, which the engine stops as it stops on a panic in a
    /// part every Run shares (ADR 0148).
    async fn warn_engine_panicked(&self, run_id: &RunId) {
        let Some(run) = self.live.get(run_id).and_then(|live| live.run.as_ref()) else {
            return;
        };
        let warning = RunWarning {
            code: goodfetch_protocol::run::warning::ENGINE_PANICKED.to_owned(),
            message: "The engine stopped the Run as it stopped on a bug in a part every Run shares; a start with its Run ID resumes it.".to_owned(),
            sessions: Vec::new(),
            folder: None,
            path: None,
            details: None,
        };
        if let Err(error) = run.shared.warnings.warn_once_if_masks_live(warning).await {
            tracing::warn!(%error, %run_id, "the Run's `engine_panicked` warning was not kept");
        }
    }

    /// Reclaims the Slices of every run whose engine is gone, as each engine
    /// that opens the Usage ledger does, and sends any threshold Notification
    /// a dead engine recorded but never marked sent (ADR 0041).
    async fn reclaim(&self) {
        let ledger = self.limits.ledger.clone();
        let vfs = self.setup.run_state.vfs.clone();
        let reclaimed = self
            .owner
            .blocking(move || {
                ledger.reclaim(&|holder| slices::probe(holder, RUN_FILE, vfs.as_deref()))
            })
            .await;
        match reclaimed {
            Ok(reclaimed) => {
                crate::notification::dispatch_threshold_crossings(
                    &self.setup.engine,
                    self.setup.product,
                    reclaimed.unsent_thresholds,
                )
                .await;
            }
            Err(error) => {
                tracing::warn!(%error, "the Usage ledger could not be opened to reclaim the Slices of dead runs");
            }
        }
    }

    /// Rebuilds, as a Daemon starts, the Run index rows that an engine
    /// left owned with no writer holding their Runs, such as those a
    /// Daemon locked out of the index ended (ADRs 0031 and 0098).
    async fn rebuild_orphaned_rows(&self) {
        if !matches!(self.setup.reached_at, Some(RunOwner::Daemon(_))) {
            return;
        }
        let home = self.setup.engine.home().clone();
        let version = self.setup.version.clone();
        let rebuilt = self
            .owner
            .blocking(move || reindex::orphaned(&home, &version))
            .await;
        match rebuilt {
            Ok(0) => {}
            Ok(rebuilt) => tracing::info!(
                rebuilt,
                "the Run index rows no live engine owns were rebuilt"
            ),
            Err(error) => {
                tracing::warn!(%error, "the Run index rows no live engine owns were not rebuilt; `runs reindex` rebuilds them");
            }
        }
    }

    /// Records that the Run `run_id` ended as `ended` says, and wakes the
    /// waits for its report. A stop its run file could not record leaves
    /// the Run interrupted, with no live writer, as after a crash, and a
    /// start with its ID resumes it (ADR 0122).
    fn ended(&mut self, run_id: RunId, ended: Ended) {
        if self.memory_stop == MemoryStop::Stopping(run_id.clone()) {
            // The sample after the latest may have been read before this
            // end: the governor measures again from the one after it.
            let latest = self.setup.governor.last_resort().borrow().sample;
            self.memory_stop = MemoryStop::After(latest + 1);
        }
        if let Some(live) = self.live.remove(&run_id) {
            if live.collie_recipe_run {
                self.collie_recipes
                    .fetch_sub(1, crate::sync::Ordering::Release);
            }
            self.setup.engine.blocking_off().clear_run(&run_id);
            // The lock goes before the report, so whoever the report wakes
            // finds the Run's writer gone.
            let Live {
                report: waiters,
                lock,
                kind,
                progress,
                ..
            } = live;
            drop(lock);
            progress.mark_ended(ended.report());
            self.setup.metrics.run_ended(kind, ended.report());
            waiters.send_replace(Some(ended.clone()));
        }
        match ended {
            Ended::Report(report) => self.ended.in_run_file(run_id, report.checkpoint),
            Ended::Unwritten(report) => self.ended.unwritten(run_id, report),
            Ended::Unrecorded(exhausted, rolled_back) => {
                if !rolled_back.is_empty() {
                    self.unrecorded_redone.insert(run_id.clone(), rolled_back);
                }
                self.unrecorded.insert(run_id, exhausted);
            }
            Ended::Interrupted(_) => {}
        }
    }

    /// A driver or watcher can wake after discard and reuse. Check its
    /// decision marker in the same registry step that acts on the Run.
    fn live_origin(&self, origin: &Arc<end::Origin>) -> Option<&Live> {
        self.live.get(&origin.run_id).filter(|live| {
            live.run
                .as_ref()
                .is_some_and(|run| Arc::ptr_eq(&run.shared.end.origin, origin))
        })
    }

    /// Watches `run`'s task owner and `live`'s run-file writer owner, telling
    /// the registry once either panics so the registry ends the Run from
    /// outside (ADR 0148). Exits once the Run ends or the registry stops.
    fn watch_panics(&self, live: &Live, run: &LiveRun) {
        let origin = Arc::clone(&run.shared.end.origin);
        let registry = self.runs.clone();
        let run_panicked = run.owner.panicked();
        let writer_panicked = live.writer.panicked();
        let mut ended = live.report.subscribe();
        let stopping = self.for_one_run.token().clone();
        self.for_one_run.spawn(async move {
            let panicked = tokio::select! {
                biased;
                () = writer_panicked => true,
                () = run_panicked => true,
                _ = ended.wait_for(Option::is_some) => false,
                () = stopping.cancelled() => false,
            };
            if panicked && let Some(registry) = registry.upgrade() {
                let _ = registry.send(Command::Panicked(origin)).await;
            }
        });
    }

    /// Ends the live Run when one of its own tasks or its run file's
    /// writer panicked (ADR 0148): `failed` with `engine_panicked` (`ended:
    /// run`) for a task of the Run, or left interrupted when its writer
    /// panicked. A Run whose end was already decided is left to that end.
    async fn panicked(&mut self, origin: &Arc<end::Origin>) {
        let Some(live) = self.live_origin(origin) else {
            return;
        };
        let run_id = &origin.run_id;
        if live.lifecycle != Lifecycle::Running {
            return;
        }
        let writer_panicked = live.writer.has_panicked();
        let crash_report = if writer_panicked {
            None
        } else {
            let Some(run) = live.run.as_ref() else {
                return;
            };
            if !run.owner.has_panicked() {
                return;
            }
            run.owner.panicked_crash_report().map(str::to_owned)
        };
        self.setup.metrics.panicked(PanicEnded::Run);
        let end = if writer_panicked {
            End::WriterPanicked
        } else {
            End::Failed(run_panicked_error(run_id, crash_report))
        };
        let _ = self.end_or_report(run_id, end).await;
    }

    /// The live Runs that stop as the Daemon's Connection `connection`
    /// ends: those its Client started or resumed, unless they outlive it,
    /// as a CLI command's do, or the engine drains, leaving each Run to its
    /// drain, which a Client's leaving does not abort.
    fn stopping_with(&mut self, connection: ConnectionId) -> Vec<RunId> {
        if self.outliving.remove(&connection) || self.draining {
            return Vec::new();
        }
        self.runs_of(connection)
    }

    /// Ends the Daemon's Connection `connection`: stops the live Runs that
    /// stop with it, and answers their ends and those of the Runs that
    /// outlive it, unless the engine drains, whose drain ends them.
    async fn connection_ended(&mut self, connection: ConnectionId) -> ConnectionEnded {
        self.sdk_handlers.remove(&Some(connection));
        let outlives = self.outliving.contains(&connection) && !self.draining;
        let stopping = self.stopping_with(connection);
        let stopping = self.stop_by_client(stopping).await;
        let outliving = if outlives {
            self.runs_of(connection)
                .iter()
                .filter_map(|run_id| self.live.get(run_id))
                .map(|live| live.report.subscribe())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        ConnectionEnded {
            stopping,
            outliving: Outliving(outliving),
        }
    }

    /// The live Runs that the Client of `connection` started or resumed.
    fn runs_of(&self, connection: ConnectionId) -> Vec<RunId> {
        self.live
            .values()
            .filter(|live| live.connection == Some(connection))
            .map(|live| live.id.clone())
            .collect()
    }

    /// The parts of the live Run `run_id`, once it has one.
    fn live_run(&self, run_id: RunId) -> Result<RunParts, RunError> {
        self.live
            .get(&run_id)
            .and_then(|live| live.run.as_ref().map(parts))
            .ok_or(RunError::NotFound(run_id))
    }

    /// What a progress read of the Run `run_id` follows.
    fn followed(&self, run_id: &RunId) -> Followed {
        Followed {
            changes: self.live.get(run_id).map(|live| live.progress.subscribe()),
            reader: self.reader(run_id),
            parts: self.setup.progress_parts.clone(),
            clock: self.setup.engine.clock(),
        }
    }

    /// What a report snapshot of the Run `run_id` reads.
    fn report_snapshot(&self, run_id: &RunId) -> ReportSnapshot {
        let live = self.live.get(run_id);
        ReportSnapshot {
            reader: self.reader(run_id),
            parts: self.setup.report_parts.clone(),
            charging: live
                .and_then(|live| live.run.as_ref().map(|run| run.shared.charging.clone())),
            checkpoint: live.and_then(|live| live.checkpoint.clone()),
            no_trace: live.and_then(|live| {
                live.run
                    .as_ref()
                    .and_then(|run| run.shared.trace.stopped_info_snapshot())
            }),
            masks: self.setup.masks.clone(),
            clock: self.setup.engine.clock(),
        }
    }

    /// Where a forwarded call on the Run `run_id` that this engine does not
    /// run looks for the engine that does; `None` when this engine runs it.
    fn locate(&self, run_id: &RunId) -> Option<Located> {
        if self.live.contains_key(run_id) {
            return None;
        }
        Some(Located {
            folder: self.folder(run_id),
            index: self.setup.engine.run_index().clone(),
            reached_at: self.setup.reached_at.clone(),
            forwarder: Arc::clone(&self.setup.forwarder),
            tasks: Arc::clone(&self.readers),
        })
    }

    fn reader(&self, run_id: &RunId) -> RunReader {
        let following = self.live.get(run_id).map(|live| Following {
            commits: live.run.as_ref().map(|run| run.state.commits()),
            report: live.report.subscribe(),
            readers: live.run.as_ref().map(|run| run.state.readers()),
        });
        RunReader::new(
            run_id.clone(),
            self.folder(run_id),
            self.setup.run_state.vfs.clone(),
            Arc::clone(&self.readers),
            following,
            self.setup.engine.clock(),
            self.setup.engine.waits_now().run_poll,
        )
    }

    /// Discards the Run `run_id` beside the registry, which answers every
    /// other call meanwhile (ADR 0050), and has the registry send `answer`
    /// how it went once it ended: a Run this engine runs is refused, and so
    /// is one already being discarded.
    fn discard(&mut self, run_id: RunId, answer: oneshot::Sender<Result<(), RunError>>) {
        if self.live.contains_key(&run_id) {
            let _ = answer.send(Err(RunError::Live(run_id)));
            return;
        }
        let folder = self.folder(&run_id);
        if !self.discarding.insert(run_id.clone()) {
            let _ = answer.send(Err(RunError::Discarding { run_id, folder }));
            return;
        }
        let erasing = Erasing {
            owner: self.for_one_run.child(),
            clock: self.setup.engine.clock(),
            lock_retry_total: self.setup.engine.waits_now().run_lock_retry_total,
            entropy: self.setup.entropy.fork(),
            vfs: self.setup.run_state.vfs.clone(),
            install: self.setup.install.clone(),
            index: self.setup.engine.run_index().clone(),
            response_cache: self.setup.engine.response_cache().clone(),
        };
        let registry = self.runs.clone();
        self.for_one_run.spawn(async move {
            let erased = erasing.erase(run_id, folder).await;
            if let Some(registry) = registry.upgrade() {
                let _ = registry
                    .send(Command::Discarded(Box::new(erased), answer))
                    .await;
            }
        });
    }

    /// Answers what a person's write to the state of the Run `run_id`
    /// needs, which runs beside the registry: a Run this engine runs is
    /// refused, and so is one being discarded.
    fn edit(&mut self, run_id: RunId, answer: oneshot::Sender<Result<edit::Editing, RunError>>) {
        if self.live.contains_key(&run_id) {
            let _ = answer.send(Err(RunError::Live(run_id)));
            return;
        }
        let editing = edit::Editing {
            folder: self.folder(&run_id),
            run_id,
            run_state: self.setup.run_state.clone(),
            tables: self.setup.tables.clone(),
            clock: self.setup.engine.clock(),
            lock_retry_total: self.setup.engine.waits_now().run_lock_retry_total,
            audit: self.setup.engine.audit().clone(),
            entropy: self.setup.entropy.fork(),
            owner: self.for_one_run.child(),
        };
        let _ = answer.send(Ok(editing));
    }

    /// Takes the end of a discard: the Run is no longer being discarded,
    /// and once its state is gone the registry forgets its end too.
    fn discarded(&mut self, erased: Erased, answer: oneshot::Sender<Result<(), RunError>>) {
        let Erased {
            run_id,
            state_gone,
            answered,
        } = erased;
        self.discarding.remove(&run_id);
        if state_gone {
            self.ended.forget(&run_id);
            self.found_ended.remove(&run_id);
            self.unrecorded.remove(&run_id);
        }
        let _ = answer.send(answered);
    }

    /// `command`, unless it starts, resumes, ends or reads a Run being
    /// discarded, which it then answers as refused with `Discarding`.
    fn unless_discarding(&self, command: Command) -> Option<Command> {
        let run_id = match &command {
            Command::Start(request, _, _) => request.start.run_id.as_ref(),
            Command::Resume(request, _, _) => Some(&request.resume.run_id),
            Command::Finish(run_id, ..)
            | Command::Abort(run_id, ..)
            | Command::SafeStop(run_id, ..)
            | Command::Stop(run_id, ..)
            | Command::Checkpoint(run_id, ..)
            | Command::ReadResume(run_id, ..)
            | Command::Reader(run_id, _)
            | Command::Progress(run_id, _)
            | Command::ReportSnapshot(run_id, _)
            | Command::Locate(run_id, _)
            | Command::Edit(run_id, _) => Some(run_id),
            _ => None,
        };
        let Some(run_id) = run_id.filter(|run_id| self.discarding.contains(*run_id)) else {
            return Some(command);
        };
        let (run_id, folder) = (run_id.clone(), self.folder(run_id));
        let refused = || RunError::Discarding {
            run_id: run_id.clone(),
            folder: folder.clone(),
        };
        match command {
            Command::Start(_, _, answer) => {
                let _ = answer.send(Err(StartError::Discarding {
                    run_id: run_id.clone(),
                    folder: folder.clone(),
                }));
            }
            Command::Resume(_, _, answer) => _ = answer.send(Err(refused())),
            Command::Finish(_, _, _, answer) | Command::Stop(_, _, _, _, answer) => {
                _ = answer.send(Err(refused()));
            }
            Command::Abort(_, _, _, _, answer) => {
                _ = answer.send(Err(refused()));
            }
            Command::SafeStop(_, _, _, _, _, answer) => {
                _ = answer.send(Err(refused()));
            }
            Command::Checkpoint(_, _, answer) => _ = answer.send(Err(refused())),
            Command::ReadResume(_, _, answer) => _ = answer.send(Err(refused())),
            Command::Reader(_, answer) => _ = answer.send(Err(refused())),
            Command::Progress(_, answer) => _ = answer.send(Err(refused())),
            Command::ReportSnapshot(_, answer) => _ = answer.send(Err(refused())),
            Command::Locate(_, answer) => _ = answer.send(Err(refused())),
            Command::Edit(_, answer) => _ = answer.send(Err(refused())),
            other => return Some(other),
        }
        None
    }

    /// How a Run's run file opens under its `settings`: at the Durability
    /// level `run_state.durability` names, `full` when it has none, and
    /// overwriting what it deletes unless `security.secure_delete` is off.
    fn opened_with(&self, settings: Option<&RunSettings>) -> RunStateOptions {
        let waits = settings.map_or_else(
            || self.setup.engine.waits_now(),
            |settings| settings.resolved().waits(),
        );
        RunStateOptions {
            durability: durability_of(settings),
            memory_budget: settings.map_or(self.setup.run_state.memory_budget, |settings| {
                settings.resolved().get(&RUN_STATE_MEMORY_BUDGET)
            }),
            secure_delete: settings.map_or(self.setup.run_state.secure_delete, |settings| {
                settings.resolved().get(&SECURITY_SECURE_DELETE)
            }),
            switch_timeout: waits.run_state_switch,
            wal_restart_wait: waits.wal_restart_wait,
            clock: self.setup.engine.clock(),
            ..self.setup.run_state.clone()
        }
    }

    fn folder(&self, run_id: &RunId) -> PathBuf {
        self.setup
            .location
            .folder(self.setup.engine.home(), &self.setup.version)
            .join(run_id.as_str())
    }

    /// The Run's folder as the Run index records it: relative to the
    /// per-major folder when inside it.
    fn location(&self, folder: &Path) -> String {
        location(
            &self.setup.engine.home().per_major(&self.setup.version),
            folder,
        )
    }

    fn now(&self) -> SystemTime {
        self.setup.engine.clock().point_in_time()
    }

    /// A lowercase ULID from the clock and the entropy (ADR 0059).
    fn generated_id(&mut self) -> RunId {
        let milliseconds = self
            .setup
            .engine
            .clock()
            .wall()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            });
        let random = (u128::from(self.setup.entropy.next_u64()) << 64
            | u128::from(self.setup.entropy.next_u64()))
            & ((1_u128 << 80) - 1);
        #[expect(
            clippy::disallowed_methods,
            reason = "canonical RunId ULID constructor fed by Clock and Entropy handles (ADR 0059)"
        )]
        let ulid = ulid::Ulid::from_parts(milliseconds, random);
        RunId::parse(&ulid.to_string().to_lowercase())
            .expect("invariant: a lowercase ULID is a Run ID")
    }

    /// The Run `run_id`'s own row as `start` begins it at `started_at`.
    fn run_row(
        &self,
        run_id: &RunId,
        start: &Start,
        clean_up_published_at: Option<SystemTime>,
        inputs: String,
        started_at: SystemTime,
    ) -> RunRow {
        RunRow {
            run_id: run_id.clone(),
            kind: start.kind,
            needs: start.needs,
            epoch: 1,
            inputs,
            started_at,
            policy_version: start.policy_version.clone(),
            weakened: start.weakened.clone(),
            binding: start.binding.as_ref().map(|binding| {
                serde_json::to_string(binding).expect("invariant: a binding encodes")
            }),
            clean_up_digest: start.clean_up_digest.clone(),
            clean_up_published_at,
            fixed_settings: FixedSettings::of(start.settings.as_ref(), &self.setup.masks).kept(),
            setting_digests: ChangeableSettings::of(start.settings.as_ref()).kept(),
            instance_id: [0; 16],
        }
    }

    fn index_row(
        &self,
        live: &Live,
        lifecycle: Lifecycle,
        report: Option<&RunReport>,
    ) -> RunIndexRow {
        RunIndexRow {
            run_id: live.id.clone(),
            location: self.location(&live.folder),
            kind: live.kind,
            needs: live.needs,
            tags: live.tags.clone(),
            lifecycle,
            verdict: report.map(|report| report.verdict.clone()),
            completeness: report.map(|report| report.completeness),
            started_at: live.started_at,
            ended_at: report.map(|report| report.ended_at),
            owner: match report {
                Some(_) => None,
                None => self.setup.reached_at.clone(),
            },
            presence: Presence::Present,
            progress_message: live
                .progress_message
                .as_ref()
                .map(|message| message.as_str().to_owned()),
            stop_reason: report.and_then(|report| report.stop_reason.clone()),
            replayed: report.is_some_and(RunReport::replayed),
            run_instance: live.run_instance.clone(),
        }
    }

    async fn finish(
        &mut self,
        run_id: &RunId,
        letting: Letting,
    ) -> Reply<Result<watch::Receiver<Option<Ended>>, RunError>> {
        let Some(live) = self.live.get(run_id) else {
            return self.ended_report(run_id);
        };
        match (live.ended_by, letting) {
            (EndedBy::Finish, Letting::Finish) => {
                // Preserve a safe-point stop reason already recorded on the Run
                // (e.g., `StopReason::Limit` set just before `run.finish` raced
                // the background safe-point watcher).
                let end = match live.run.as_ref().and_then(|run| run.identity.stop_reason()) {
                    Some(reason) => End::Stopped(reason),
                    None => End::Finished(Vec::new()),
                };
                self.end_or_report(run_id, end).await
            }
            (EndedBy::Driver, Letting::Finish) => {
                if live.run.is_some() {
                    live.let_finish.send_replace(true);
                }
                Reply::Now(Ok(live.report.subscribe()))
            }
            (_, Letting::Wait) => Reply::Now(Ok(live.report.subscribe())),
        }
    }

    /// Sets the program's status line about the live Run `run_id`, as
    /// [`Runs::set_progress_message`] says: its run file is written beside
    /// the loop, then its Run index row, and the Run's progress changes
    /// once both are.
    fn progress_message(
        &mut self,
        run_id: RunId,
        message: ProgressMessage,
        answer: oneshot::Sender<Result<RunProgress, RunError>>,
    ) {
        let Some(state) = self
            .live
            .get(&run_id)
            .and_then(|live| live.run.as_ref())
            .map(|run| run.state.clone())
        else {
            let _ = answer.send(Err(RunError::NotFound(run_id)));
            return;
        };
        let (folder, decisions) = (self.folder(&run_id), self.decisions());
        let index = self.setup.engine.run_index().clone();
        let clock = self.setup.engine.clock();
        self.beside(Some(run_id.clone()), async move {
            let text = message.as_str().to_owned();
            let written = state
                .write(move |connection| {
                    connection
                        .prepare_cached("UPDATE run SET progress_message = ?1")?
                        .execute([text])
                        .map(drop)
                })
                .await;
            if let Err(error) = written {
                let _ = answer.send(Err(RunError::of_state(&run_id, &folder, error)));
                return;
            }
            let decided = decisions
                .progress_message(run_id.clone(), message.clone())
                .await;
            let Ok(Some((row, progress))) = decided else {
                let _ = answer.send(Err(RunError::NotFound(run_id)));
                return;
            };
            opening::write_index(&index, row).await;
            progress.set_message(message);
            let value = progress
                .subscribe()
                .borrow()
                .value(&run_id, clock.point_in_time());
            let _ = answer.send(Ok(value));
        });
    }

    /// What it answers about the engine's health.
    fn health(&self) -> RegistryHealth {
        let folders = self.engine_folders();
        RegistryHealth {
            draining: self.draining,
            governor_last_resort: self.setup.governor.at_last_resort(),
            essential: folders.essential(),
            governor: self.setup.governor.clone(),
            folder: folders.runs,
        }
    }

    /// The engine's own folders the governor samples.
    fn engine_folders(&self) -> EngineFolders {
        let runs = self
            .setup
            .location
            .folder(self.setup.engine.home(), &self.setup.version);
        EngineFolders {
            run_state: self
                .setup
                .install
                .as_ref()
                .map_or_else(|| runs.clone(), |install| install.folder().to_owned()),
            runs,
            home: self.setup.engine.home().root().to_owned(),
            temporary: std::env::temp_dir(),
        }
    }

    /// The folder of the filesystem holding the run state of the Run whose
    /// run folder is `folder`: the install database's in the per-install
    /// layout, its run folder's otherwise (ADRs 0002 and 0122).
    fn run_state_of(&self, folder: &Path) -> PathBuf {
        self.setup
            .install
            .as_ref()
            .map_or_else(|| folder.to_owned(), |install| install.folder().to_owned())
    }

    /// How the Runs of `kind` go, as the contribution that registers the
    /// kind's driver says.
    fn driving(&self, kind: RunKind) -> Driving {
        self.setup.driving.get(&kind).copied().unwrap_or_default()
    }

    /// How the start of a Run of `kind` commits: synced, and declaring how
    /// its charges reach the run file when its claims defer them.
    fn start_syncing(&self, kind: RunKind) -> Syncing {
        if self.driving(kind).defers_charges {
            Syncing::Declaring
        } else {
            Syncing::Required
        }
    }

    /// The live Run `run_id`, of `kind`, as its driver holds it, writing
    /// `state` in its folder, under its resolved `settings`, resolving its
    /// Secret references through `keys`, and what lets it finish, which
    /// the registry alone sets. Its charging has read nothing yet: a new
    /// Run takes the one its start read its Limits with, and a resumed one
    /// reads them next.
    fn new_run(&mut self, args: NewRunArgs<'_>) -> (LiveRun, watch::Sender<bool>) {
        let folder = &self.folder(args.run_id);
        let live_progress = Progressing::live(
            args.state.epoch(),
            Lifecycle::Running,
            None,
            args.run_instance,
        );
        let progress = self.progress(args.run_id, live_progress);
        let resolved = args.settings.as_ref().map(RunSettings::resolved);
        let share = get_or_default(resolved, &RUN_SHARE);
        let owner = Arc::new(self.owner.child_for(OwnerKind::Run));
        args.keys.secrets.bind_owner(owner.state_owner());
        let mask = args.keys.secrets.mask().clone();
        let warnings = self.warnings(&args.state, mask.clone());
        let (trace_owner, trace) = self.new_trace(NewTraceArgs {
            kind: args.kind,
            run_id: args.run_id,
            folder,
            resolved,
            mask,
            run_owner: &owner,
            warnings: &warnings,
            state: &args.state,
            initial_seq: args.initial_trace_seq,
            resume: args.trace_resume,
        });
        let (identity, stop) = self.build_run_identity(
            args.run_id,
            folder,
            args.settings,
            args.tags,
            args.recipe,
            args.strict_replay,
            &owner,
        );
        let charging = self.build_run_charging(RunChargingArgs {
            identity: &identity,
            state: &args.state,
            stop: &stop,
            connection: args.connection,
            extra_limit_scopes: args.extra_limit_scopes,
            read_interval: ledger_read_interval(identity.settings()),
            thresholds: usage_thresholds(identity.settings()),
        });
        let (let_finish, end, send_window) =
            self.build_run_end(args.run_id, &identity, &args.state);
        let essential_write_failed = Arc::new(watch::Sender::new(None));
        let keys = self.run_keys(args.keys, &identity, &args.state);
        let politeness = self.build_run_politeness(
            args.kind,
            &identity,
            &args.state,
            &stop,
            &essential_write_failed,
            &warnings,
        );
        let governor = self.setup.governor.join_run(share, folder.to_owned());
        let files = RunFiles::new(
            identity.clone(),
            self.setup.governor.clone(),
            args.state.clone(),
            self.setup.masks.clone(),
        );
        let plugins = self.plugins(RunPluginsArgs {
            secrets: keys.secrets(),
            identity: &identity,
            owner: &owner,
            charging: &charging,
            warnings: &warnings,
            trace: &trace,
            state: &args.state,
            sdk_handlers: self.sdk_handlers.get(&args.connection).cloned(),
            behind_gateway: args.behind_gateway,
        });
        let shared = Arc::new(Shared {
            stop,
            essential_write_failed,
            end,
            plugins,
            charging,
            keys,
            warnings,
            governor,
            progress,
            politeness,
            own_robots_txt: OwnCopies::new(args.state.clone()),
            files,
            trace,
            entropy: RunEntropy::owned(self.setup.entropy.fork(), owner.state_owner()),
            send_window,
        });
        let run = LiveRun {
            shared,
            identity,
            state: args.state,
            owner,
            trace_owner,
            engine: self.setup.engine.clone(),
        };
        (run, let_finish)
    }

    /// Builds a live Run's finish trigger, [`RunEnd`], and [`RunSendWindow`].
    fn build_run_end(
        &self,
        run_id: &RunId,
        identity: &RunIdentity,
        state: &RunState,
    ) -> (watch::Sender<bool>, RunEnd, RunSendWindow) {
        let commands = self
            .runs
            .upgrade()
            .expect("invariant: the registry runs while a handle sends to it");
        let (let_finish, finish) = watch::channel(false);
        let send_window = RunSendWindow::new(
            self.setup.send_window.clone(),
            identity.clone(),
            state.clone(),
        );
        let end = RunEnd::new(
            run_id.clone(),
            Arc::new(CommandEndSender(commands)),
            finish,
            send_window.clone(),
        );
        (let_finish, end, send_window)
    }

    /// Builds the live Run's `RunIdentity` and `StopAsker`.
    #[expect(
        clippy::too_many_arguments,
        reason = "constructs RunIdentity::Parts directly from the Run's immutable start/resume fields"
    )]
    fn build_run_identity(
        &self,
        run_id: &RunId,
        folder: &Path,
        settings: Option<RunSettings>,
        tags: &Tags,
        recipe: Option<crate::settings::RunRecipe>,
        strict_replay: bool,
        owner: &Arc<TaskOwner>,
    ) -> (RunIdentity, StopAsker) {
        let recipe_run =
            recipe.is_some() || tags.reserved(goodfetch_protocol::run::RECIPE_TAG).is_some();
        let (identity, stop) = RunIdentity::new(run_identity::Parts {
            id: run_id.clone(),
            folder: folder.to_owned(),
            clock: self.setup.engine.clock(),
            settings,
            recipe_run,
            recipe,
            strict_replay,
            metrics: self.setup.metrics.clone(),
            span: tracing::info_span!(parent: None, "run", run_id = %run_id),
            owner: Arc::clone(owner),
        });
        let identity = identity
            .with_browsers_path(self.setup.engine.home().browsers_path().map(Path::to_owned));
        (identity, stop)
    }

    /// Builds the live Run's `RunPoliteness` wired with storage failure and
    /// degradation callbacks.
    fn build_run_politeness(
        &self,
        kind: RunKind,
        identity: &RunIdentity,
        state: &RunState,
        stop: &StopAsker,
        essential_write_failed: &Arc<watch::Sender<Option<StopReason>>>,
        warnings: &ReportWarnings,
    ) -> RunPoliteness {
        RunPoliteness::new(RunPolitenessParts {
            shared: Arc::clone(&self.politeness),
            run_id: identity.id().to_string(),
            epoch: state.epoch(),
            folder: identity.folder().to_owned(),
            admits: self.driving(kind).admits,
            on_storage_failures: stop_on_politeness_failures(
                identity.clone(),
                stop.clone(),
                Arc::clone(essential_write_failed),
            ),
            on_store_degraded: Some(watch_politeness_store_degraded(
                identity.clone(),
                self.setup.events.clone(),
                warnings.clone(),
            )),
            owner: identity.owner().state_owner(),
        })
    }

    /// Builds the live Run's `RunCharging` wired with threshold-crossing
    /// Notification dispatch (ADR 0041).
    fn build_run_charging(&self, args: RunChargingArgs<'_>) -> RunCharging {
        let RunChargingArgs {
            identity,
            state,
            stop,
            connection,
            extra_limit_scopes,
            read_interval,
            thresholds,
        } = args;
        let placement = self
            .limits
            .placement(identity.id(), connection, extra_limit_scopes);
        let charging = self.limits.charging(
            identity.id(),
            identity.folder(),
            state.epoch(),
            placement,
            read_interval,
            thresholds,
        );
        RunCharging::new(ChargingParts {
            charging,
            identity: identity.clone(),
            state: state.clone(),
            stop: stop.clone(),
            journal,
            storage_failed: report_storage_failed(self.runs.clone()),
            on_crossings: notify_crossings(self.setup.engine.clone(), self.setup.product),
        })
    }

    /// The Run trace of a Run of `kind` in `folder` and its dedicated task
    /// owner, stopped after concurrent raw ending lines drain (ADR 0099).
    fn new_trace(&self, args: NewTraceArgs<'_>) -> (Arc<TaskOwner>, run_trace::RunTrace) {
        // A kind whose contribution names no setting for it logs its
        // Provenance (ADR 0138).
        let logs_provenance = self
            .driving(args.kind)
            .provenance_log
            .is_none_or(|setting| get_or_default(args.resolved, setting));
        let trace_keep_raw = args
            .resolved
            .map_or("when_needed", |resolved| resolved.get::<&str>(&TRACE_KEEP));
        let trace_keep = TraceKeep::parse(trace_keep_raw).unwrap_or(TraceKeep::WhenNeeded);
        let max_size: u64 = get_or_default(args.resolved, &TRACE_MAX_SIZE);
        let frame_interval: Duration = get_or_default(args.resolved, &TRACE_FRAME_INTERVAL);
        let trace_owner = Arc::new(self.owner.child_for(OwnerKind::Run));
        let warn_owner = Arc::clone(args.run_owner);
        let warn_sink = args.warnings.clone();
        let warn_state = args.state.clone();
        let warn_run_id = args.run_id.clone();
        let on_stopped = run_trace::OnTraceStopped::new(move |info, stop_gap| {
            let warnings = warn_sink.clone();
            let state = warn_state.clone();
            let run_id = warn_run_id.clone();
            warn_owner.spawn(async move {
                let warning = report::no_trace_warning(&info);
                if let Err(error) = warnings.warn_once(warning).await {
                    tracing::warn!(%error, %run_id, "the Run's `no_trace` warning was not kept");
                }
                let mark = info.to_no_trace_mark();
                if let Err(error) = state
                    .write(move |connection| {
                        run_trace::index::record_no_trace(
                            connection,
                            trace_keep,
                            &mark,
                            stop_gap.as_ref(),
                        )
                    })
                    .await
                {
                    tracing::warn!(%error, %run_id, "the Run's `no_trace` stop mark was not persisted");
                }
            });
        });
        let seg_owner = Arc::clone(args.run_owner);
        let seg_state = args.state.clone();
        let seg_run_id = args.run_id.clone();
        let on_segment_closed = run_trace::OnSegmentClosed::new(move |update| {
            let state = seg_state.clone();
            let run_id = seg_run_id.clone();
            seg_owner.spawn(async move {
                if let Err(error) = state
                    .write_deferred(move |connection| {
                        run_trace::index::apply_segment_update(
                            connection,
                            &update.upserted,
                            &update.removed_ids,
                            &update.gaps,
                            update.replace_gaps,
                        )
                    })
                    .await
                {
                    tracing::warn!(%error, %run_id, "the closed trace segment metadata was not indexed");
                }
            });
        });
        let takeover_state = args.state.clone();
        let takeover_run_id = args.run_id.clone();
        let takeover_folder = args.folder.join("trace");
        let on_takeover = run_trace::OnTakeover::new(move || {
            let state = takeover_state.clone();
            let run_id = takeover_run_id.clone();
            let folder = takeover_folder.clone();
            async move {
                if let Err(error) = state
                    .write(move |connection| {
                        run_trace::index::record_takeover(connection, trace_keep, &folder)
                    })
                    .await
                {
                    tracing::warn!(%error, %run_id, "the Run's takeover trace flag was not persisted");
                }
            }
        });
        let trace = run_trace::RunTrace::new_for_run(run_trace::RunTraceParts {
            owner: Arc::clone(&trace_owner),
            run_folder: args.folder,
            mask: args.mask,
            work: self.setup.metrics.counted_work().clone(),
            logs_provenance,
            trace_keep,
            max_size,
            frame_interval,
            initial_seq: args.initial_seq,
            mirror: self.setup.trace_mirror.clone(),
            clock: self.setup.engine.clock(),
            on_stopped: Some(on_stopped),
            on_segment_closed: Some(on_segment_closed),
            on_takeover: Some(on_takeover),
            resume: args.resume,
        });
        (trace_owner, trace)
    }

    /// Live `(RunId, RunPlugins)` pairs for `plugin.remove`'s live-use check.
    fn live_plugins(&self) -> Vec<(RunId, Arc<RunPlugins>)> {
        self.live
            .iter()
            .filter_map(|(id, entry)| {
                entry
                    .run
                    .as_ref()
                    .map(|live| (id.clone(), Arc::clone(&live.shared.plugins)))
            })
            .collect()
    }

    /// The process Plugins of the Run `identity` names, started as tasks of
    /// its `owner` (ADR 0145), wired with its spend accountant and attached as
    /// its process-Plugin Secret provider.
    fn plugins(&self, args: RunPluginsArgs<'_>) -> Arc<RunPlugins> {
        let RunPluginsArgs {
            secrets,
            identity,
            owner,
            charging,
            warnings,
            trace,
            state,
            sdk_handlers,
            behind_gateway,
        } = args;
        let clock = self.setup.engine.clock();
        let effective_product = identity
            .recipe()
            .map_or(self.setup.product, |recipe| recipe.product);
        let plugins = Arc::new(
            RunPlugins::new(
                self.setup.engine.home(),
                self.setup.engine.places().cloned(),
                effective_product,
                identity.id().clone(),
                (Arc::clone(owner), clock),
            )
            .with_engine_identity(self.setup.engine_identity.clone(), behind_gateway)
            .with_recipe(identity.recipe().cloned())
            .with_audit(self.setup.engine.audit().clone())
            .with_run_recorder(crate::plugin_kinds::run_plugins::PluginRunRecorder::new(
                state.clone(),
            ))
            .with_spend(crate::plugin_kinds::SpendAccountant::new(
                crate::tasks::TaskStarter::clone(owner),
                charging.clone(),
                warnings.clone(),
            ))
            .with_streams(crate::plugin_kinds::StreamAccountant::new(
                charging.clone(),
                trace.clone(),
            ))
            .with_effects_journal(crate::plugin_kinds::PluginEffectJournal::new(
                state.clone(),
                clock,
            ))
            .with_shim(self.setup.engine.plugin_shim().clone())
            .with_governor(self.setup.governor.clone())
            .with_sdk_handlers(sdk_handlers)
            .with_strict_replay(identity.is_strict_replay())
            .with_sandbox_probe(self.setup.engine.sandbox_probe().clone()),
        );
        secrets.set_plugin_provider(Arc::new(PluginSecretResolver::new(
            Arc::clone(&plugins),
            identity.clone(),
            charging.clone(),
            trace.clone(),
            secrets.without_plugin_provider(),
            self.setup.engine.sandbox_probe().clone(),
        )));
        plugins
    }

    /// The live Run's Secrets and data key holder (ADR 0145).
    fn run_keys(&self, keys: Keys, identity: &RunIdentity, state: &RunState) -> RunKeys {
        RunKeys::new(KeysParts {
            secrets: keys.secrets,
            key: keys.key,
            unsealed_open: keys.unsealed_open,
            identity: identity.clone(),
            state: state.clone(),
            settings: self.setup.engine.settings().clone(),
            engine_secrets: self.setup.secrets.clone(),
        })
    }

    fn warnings(&self, state: &RunState, mask: crate::mask::Mask) -> ReportWarnings {
        ReportWarnings::new(state.clone(), mask, self.setup.trace_mirror.clone())
    }

    /// The progress of the live Run `run_id`, as `start` is, whose every
    /// change goes out as `run.progress` (ADR 0102).
    fn progress(&self, run_id: &RunId, start: Progressing) -> Progress {
        let progress = Progress::new(start, self.setup.trace_mirror.clone());
        self.for_one_run.spawn(progress::publish(
            run_id.clone(),
            progress.subscribe(),
            self.setup.events.clone(),
            self.setup.engine.clock(),
        ));
        progress
    }

    /// Ends the live Run `run_id` with `end`, once, or answers the report
    /// of an ended one.
    async fn end_or_report(
        &mut self,
        run_id: &RunId,
        end: End,
    ) -> Reply<Result<watch::Receiver<Option<Ended>>, RunError>> {
        self.end_with(run_id, end, None).await
    }

    /// [`Registry::end_or_report`], a stop writing its Checkpoint to
    /// `location` rather than where the engine keeps them. A live Run's
    /// answer comes now; an ended one's report is read beside the loop.
    async fn end_with(
        &mut self,
        run_id: &RunId,
        end: End,
        location: Option<PathBuf>,
    ) -> Reply<Result<watch::Receiver<Option<Ended>>, RunError>> {
        let Some(row) = self
            .live
            .get(run_id)
            .map(|live| self.index_row(live, Lifecycle::Running, None))
        else {
            return self.report_of(run_id);
        };
        let clock = self.setup.engine.clock();
        let nonce = self.setup.entropy.next_u64();
        let vfs = self.setup.run_state.vfs.clone();
        let events = self.setup.events.clone();
        let live = &self.live[run_id];
        let next = match lifecycle::apply(live.lifecycle, end.event()) {
            Ok(Next::To(next)) => next,
            Ok(Next::Unchanged) => return Reply::Now(Ok(live.report.subscribe())),
            Err(refused) => {
                return Reply::Now(Err(RunError::refused(run_id, &live.folder, refused)));
            }
        };
        let stopping = match &end {
            End::Stopped(cause) => Some(cause.clone()),
            End::Finished(_) | End::Failed(_) | End::WriterPanicked => None,
        };
        let panic_counted = matches!(&end, End::WriterPanicked)
            || matches!(&end, End::Failed(error) if error.code == ENGINE_PANICKED.name);
        if let Some(cause) = &stopping {
            announce_stop(&events, run_id, cause).await;
        }
        let live = self
            .live
            .get_mut(run_id)
            .expect("invariant: the Run was live a line above");
        live.lifecycle = next;
        let receiver = live.report.subscribe();
        let run = live
            .run
            .take()
            .expect("invariant: a running Run keeps its writer until its end is decided");
        // In the step that takes it, so whatever answers for the Run
        // through a handle it holds stops when `Runs::live` does.
        run.shared.end.decide();
        // Queued before the end's record, so its trace writes them.
        for line in live.raw_endings.drain(..) {
            line.write(Ok(()));
        }
        let object_storage = run.identity.settings().map(|s| {
            (
                Arc::new(s.resolved().clone()),
                run.shared.keys.secrets().clone(),
            )
        });
        let (endings_tx, endings_rx) = mpsc::channel(256);
        live.closing_endings = Some(endings_tx);
        let checkpoint_to = stopping.map(|_| CheckpointTo {
            destination: location.unwrap_or_else(|| live.folder.join(CHECKPOINT_FILE)),
            vfs,
            nonce,
            events: events.clone(),
            governor: self.setup.governor.clone(),
            object_storage,
        });
        let epoch = run.state.epoch();
        let closing = Closing {
            run,
            kind: live.kind,
            tags: live.tags.clone(),
            writer: Arc::clone(&live.writer),
            lock: Arc::clone(&live.lock),
            started_at: live.started_at,
            policy_version: live.policy_version.clone(),
            weakened: live.weakened.clone(),
            clock,
            end,
            lifecycle: next,
            checkpoint_to,
            last_checkpoint: live.checkpoint.clone(),
            parts: self.setup.report_parts.clone(),
            governor: self.setup.governor.clone(),
            run_end_observers: self.setup.run_end_observers.clone(),
            engine: self.setup.engine.clone(),
            product: self.setup.product,
            metrics: self.setup.metrics.clone(),
            panic_counted,
            raw_endings: endings_rx,
        };
        let recording = Recording {
            index: self.setup.engine.run_index().clone(),
            row,
            events,
            registry: self.runs.clone(),
            engine: self.setup.engine.clone(),
            product: self.setup.product,
            epoch,
            clock,
        };
        self.ending_owner.spawn(recording.end(closing));
        Reply::Now(Ok(receiver))
    }

    /// The report of a Run whose state its folder holds, read beside the
    /// loop, with the last Checkpoint this engine wrote of it when this
    /// engine ended it, or, now, the report of one this engine ended
    /// without writing its end.
    fn report_of(&self, run_id: &RunId) -> Reply<Result<watch::Receiver<Option<Ended>>, RunError>> {
        let checkpoint = match self.ended.get(run_id) {
            Some(EndedHere::Unwritten(report)) => {
                let ended = Some(Ended::Unwritten(report.clone()));
                return Reply::Now(Ok(watch::Sender::new(ended).subscribe()));
            }
            Some(EndedHere::Checkpointed(checkpoint)) => Some(checkpoint.clone()),
            None => None,
        };
        if let Some(exhausted) = self.unrecorded.get(run_id) {
            let ended = Some(Ended::Unrecorded(
                exhausted.clone(),
                self.unrecorded_redone
                    .get(run_id)
                    .copied()
                    .unwrap_or_default(),
            ));
            return Reply::Now(Ok(watch::Sender::new(ended).subscribe()));
        }
        let file = self.folder(run_id).join(RUN_FILE);
        let vfs = self.setup.run_state.vfs.clone();
        let (disk, run_id) = (Arc::clone(&self.disk), run_id.clone());
        Reply::later(async move {
            let report = disk
                .blocking(move || read_report(&file, vfs.as_deref()))
                .await;
            match report {
                Ok(Some(mut report)) => {
                    if checkpoint.is_some() {
                        report.checkpoint = checkpoint;
                    }
                    let ended = Some(Ended::Report(Box::new(report)));
                    Ok(watch::Sender::new(ended).subscribe())
                }
                Ok(None) | Err(_) => Err(RunError::NotFound(run_id)),
            }
        })
    }

    /// The report of an ended Run as [`Registry::report_of`] gives it, saying
    /// the call did nothing when a start found the Run finished (ADR 0102).
    fn ended_report(
        &self,
        run_id: &RunId,
    ) -> Reply<Result<watch::Receiver<Option<Ended>>, RunError>> {
        let found_ended = self.found_ended.contains(run_id);
        self.report_of(run_id).map(move |answered| {
            let answered = answered?;
            if !found_ended {
                return Ok(answered);
            }
            let mut report = answered.borrow().clone();
            if let Some(Ended::Report(report) | Ended::Unwritten(report)) = &mut report {
                report.nothing_done = Some(NothingDone::AlreadyEnded {
                    ended_at: report.ended_at,
                });
            }
            Ok(watch::Sender::new(report).subscribe())
        })
    }

    /// Keeps the line of the raw call whose mark `command` carries, when
    /// the command ends the live Run it names or waits for its end, the
    /// line is one of that Run's trace and the Run's end is not decided
    /// yet, for that end to write (ADR 0099). The lines its calls already
    /// wrote go first, so the Run keeps only those still waiting.
    fn ending_line(&mut self, command: &Command) {
        let (Command::Finish(run_id, _, raw, _)
        | Command::Abort(run_id, _, _, raw, _)
        | Command::Stop(run_id, _, _, raw, _)
        | Command::SafeStop(run_id, _, _, _, raw, _)) = command
        else {
            return;
        };
        let Some(raw) = raw.as_ref() else {
            return;
        };
        if let Some(live) = self.live.get_mut(run_id) {
            if live.run.is_some() {
                if let Some(line) = raw.line_of(run_id) {
                    live.raw_endings.retain(|kept| !kept.is_written());
                    live.raw_endings.push(Arc::clone(line));
                }
            } else if let Some(tx) = &live.closing_endings {
                let entry = match raw.line_of(run_id) {
                    Some(line) => Some(ClosingEnding::Line(Arc::clone(line))),
                    None => raw.meta().map(ClosingEnding::Meta),
                };
                if let Some(entry) = entry
                    && tx.try_send(entry).is_err()
                {
                    tracing::debug!(
                        run_id = %run_id,
                        "a late raw ending line could not be queued for the closing Run"
                    );
                }
            }
        }
    }

    fn safe_stop_ended(
        &mut self,
        run_id: &RunId,
        expected_instance: Option<RunInstance>,
    ) -> Reply<Result<SafeStop, RunError>> {
        let reply = self.ended_report(run_id);
        let Some(expected) = expected_instance else {
            return reply.map(|report| {
                report.map(|report| SafeStop::Local {
                    report: LocalReport(report),
                    settings: None,
                    phase: None,
                })
            });
        };
        let file = self.folder(run_id).join(RUN_FILE);
        let vfs = self.setup.run_state.vfs.clone();
        let disk = Arc::clone(&self.disk);
        let id = run_id.clone();
        Reply::later(async move {
            let recorded = disk
                .blocking(move || folder::read_recorded(&file, vfs.as_deref()))
                .await
                .map_err(|error| RunError::Unavailable {
                    run_id: id.clone(),
                    folder: PathBuf::new(),
                    error: error.to_string(),
                })?;
            let actual = recorded.and_then(|row| row.run_instance);
            verify_expected_instance(&id, actual.as_ref(), &expected)?;
            let report = match reply {
                Reply::Now(result) => result?,
                Reply::Later(future) => future.await?,
            };
            Ok(SafeStop::Local {
                report: LocalReport(report),
                settings: None,
                phase: None,
            })
        })
    }

    /// Asks a live Run of this engine's to stop at its next safe point as an
    /// abort by `by`, answers the report of an ended one, forwards `run.stop`
    /// to the owner of one another engine writes (#1656), and takes over one
    /// with no reachable live owner locally without forwarding `run.abort`.
    fn safe_stop(
        &mut self,
        run_id: &RunId,
        by: StoppedBy,
        timeout: StopTimeout,
        expected_instance: Option<RunInstance>,
        raw: Option<RawMark>,
    ) -> Reply<Result<SafeStop, RunError>> {
        if let Some(live) = self.live.get(run_id) {
            if let Some(expected) = &expected_instance
                && let Err(error) =
                    verify_expected_instance(run_id, live.run_instance.as_ref(), expected)
            {
                return Reply::Now(Err(error));
            }
            let (settings, phase) = if let Some(run) = &live.run {
                stop_at_safe_point(run, Aborter::by(by).reason());
                (
                    run.identity
                        .settings()
                        .map(|settings| settings.resolved().clone()),
                    Some(run.shared.end.stop_phase()),
                )
            } else {
                (None, None)
            };
            return Reply::Now(Ok(SafeStop::Local {
                report: LocalReport(live.report.subscribe()),
                settings,
                phase,
            }));
        }
        if self.ended.contains(run_id) || self.found_ended.contains(run_id) {
            return self.safe_stop_ended(run_id, expected_instance);
        }
        let mut take_over = self.take_over(run_id, Aborter::by(by));
        take_over.expected_instance.clone_from(&expected_instance);
        let reached_at = self.setup.reached_at.clone();
        let (answer, answered) = oneshot::channel();
        self.ending_owner.spawn(async move {
            let run_stop = async move {
                if let RemoteWriter::Owned(owner) = remote_writer(
                    take_over.folder.clone(),
                    &take_over.run_id,
                    &take_over.index,
                    reached_at.as_ref(),
                    &take_over.owner,
                )
                .await
                {
                    let params = serde_json::to_value(goodfetch_protocol::run::RunStopParams {
                        run_id: take_over.run_id.clone(),
                        timeout: match timeout {
                            StopTimeout::Default => None,
                            StopTimeout::None => Some(None),
                            StopTimeout::Millis(millis) => Some(Some(millis)),
                        },
                        expected_instance,
                    })
                    .expect("invariant: `run.stop` params encode");
                    match take_over
                        .forwarder
                        .forward(
                            &owner,
                            Product::Collie,
                            goodfetch_protocol::run::RUN_STOP.name,
                            params,
                            ForwardDeadline::None,
                            &take_over.owner,
                        )
                        .await
                    {
                        ForwardedCall::Answered(Ok(value)) => {
                            return serde_json::from_value(value).map_err(|error| {
                                RunError::Internal {
                                    run_id: take_over.run_id.clone(),
                                    message: format!(
                                        "the Run's owner answered `{}` with no Run report: {error}",
                                        goodfetch_protocol::run::RUN_STOP.name
                                    ),
                                }
                            });
                        }
                        ForwardedCall::Answered(Err(failure)) => {
                            return Err(RunError::Forwarded(Box::new(failure)));
                        }
                        ForwardedCall::Unanswered => {
                            return Err(RunError::Busy {
                                run_id: take_over.run_id,
                                folder: take_over.folder,
                            });
                        }
                        ForwardedCall::Cancelled => return Err(RunError::Stopped),
                        ForwardedCall::Unreachable => {}
                    }
                }
                Box::pin(take_over.abort_local()).await
            };
            let stopped = match raw {
                Some(mark) => trace::raw_call(mark, run_stop).await,
                None => run_stop.await,
            };
            let _ = answer.send(stopped);
        });
        Reply::Now(Ok(SafeStop::Remote(answered)))
    }

    /// Stops a live Run of this engine's, answers the report of one it
    /// ended, or, unless the abort came forwarded, takes the writer role of
    /// one no engine of its own runs, in a task of its own, since a held
    /// lock is retried for about a second. That task runs under the `raw`
    /// mark of the raw call that asked, so an abort it forwards to the
    /// Run's owner is marked raw there too (ADR 0099).
    async fn abort(
        &mut self,
        run_id: &RunId,
        by: Aborter,
        forwarded: Forwarded,
        raw: Option<RawMark>,
    ) -> Reply<Result<Waiting, RunError>> {
        if self.live.contains_key(run_id) || self.ended.contains(run_id) {
            return self
                .end_or_report(run_id, End::Stopped(by.reason()))
                .await
                .map(|report| report.map(Waiting::Report));
        }
        if forwarded == Forwarded::Yes {
            return Reply::Now(Err(RunError::NotOwned(run_id.clone())));
        }
        let take_over = self.take_over(run_id, by);
        let (answer, answered) = oneshot::channel();
        self.ending_owner.spawn(async move {
            let aborted = match raw {
                Some(mark) => trace::raw_call(mark, Box::pin(take_over.abort())).await,
                None => Box::pin(take_over.abort()).await,
            };
            let _ = answer.send(aborted);
        });
        Reply::Now(Ok(Waiting::TakeOver(answered)))
    }

    /// Builds the [`TakeOver`] for taking the writer role of `run_id` as `by`.
    fn take_over(&mut self, run_id: &RunId, by: Aborter) -> TakeOver {
        let folder = self.folder(run_id);
        TakeOver {
            run_id: run_id.clone(),
            location: self.location(&folder),
            folder,
            by,
            product: self.setup.product,
            run_state: self.setup.run_state.clone(),
            tables: self.setup.tables.clone(),
            clock: self.setup.engine.clock(),
            lock_retry_total: self.setup.engine.waits_now().run_lock_retry_total,
            audit: self.setup.engine.audit().clone(),
            entropy: self.setup.entropy.fork(),
            index: self.setup.engine.run_index().clone(),
            events: self.setup.events.clone(),
            forwarder: Arc::clone(&self.setup.forwarder),
            owner: Arc::new(self.ending_owner.child()),
            parts: self.setup.report_parts.clone(),
            work: self.setup.metrics.counted_work().clone(),
            expected_instance: None,
        }
    }

    /// Writes a Checkpoint of `run_id` in a task of its own, which answers
    /// `answer` once its file is complete. A Run this engine does not run
    /// has its run file read beside the loop first.
    fn checkpoint(
        &mut self,
        run_id: RunId,
        location: Option<PathBuf>,
        answer: oneshot::Sender<Result<Checkpoint, RunError>>,
    ) {
        if let Some(live) = self.live.get(&run_id) {
            let lifecycle = live.lifecycle;
            self.take_checkpoint(run_id, location, lifecycle, answer);
            return;
        }
        let (disk, decisions) = (self.disk_of(&run_id), self.decisions());
        let folder = self.folder(&run_id);
        self.beside(Some(run_id.clone()), async move {
            let lifecycle = match disk.existing().await {
                Ok(Some(found)) => found.lifecycle,
                Ok(None) => {
                    let _ = answer.send(Err(RunError::NotFound(run_id)));
                    return;
                }
                Err(error) => {
                    let _ = answer.send(Err(RunError::Unavailable {
                        run_id,
                        folder,
                        error,
                    }));
                    return;
                }
            };
            // A dropped answer says the engine stopped.
            let _ = decisions
                .take_checkpoint(run_id, location, lifecycle, answer)
                .await;
        });
    }

    /// Writes a Checkpoint of `run_id`, whose Lifecycle is `lifecycle`, in a
    /// task of its own, as [`Registry::checkpoint`] says.
    fn take_checkpoint(
        &mut self,
        run_id: RunId,
        location: Option<PathBuf>,
        state: Lifecycle,
        answer: oneshot::Sender<Result<Checkpoint, RunError>>,
    ) {
        let folder = self.folder(&run_id);
        let live_run = self.live.get(&run_id).and_then(|live| live.run.as_ref());
        let live_state = live_run.map(|run| run.state.clone());
        let mut object_storage = live_run.and_then(|run| {
            run.identity.settings().map(|s| {
                (
                    Arc::new(s.resolved().clone()),
                    run.shared.keys.secrets().clone(),
                )
            })
        });
        let live_epoch = live_state.as_ref().map(RunState::epoch);
        if let Err(refused) = lifecycle::apply(state, RunEvent::Checkpoint) {
            let _ = answer.send(Err(RunError::refused(&run_id, &folder, refused)));
            return;
        }
        let fallback_engine = object_storage
            .is_none()
            .then(|| (self.setup.engine.clone(), self.setup.secrets.clone()));
        let destination = location.unwrap_or_else(|| folder.join(CHECKPOINT_FILE));
        let vfs = self.setup.run_state.vfs.clone();
        let nonce = self.setup.entropy.next_u64();
        let clock = self.setup.engine.clock();
        let events = self.setup.events.clone();
        let tasks = Arc::new(self.ending_owner.child());
        let governor = self.setup.governor.clone();
        let registry = self.runs.clone();
        self.ending_owner.spawn(async move {
            if object_storage.is_none()
                && let Some((engine, secrets)) = fallback_engine
                && let Ok(resolved) = engine.settings().snapshot().await.resolved()
            {
                let resolved = Arc::new(resolved.clone());
                let run_secrets = run_secrets(&secrets, None);
                object_storage = Some((resolved, run_secrets));
            }
            let taking = Taking {
                destination,
                run_id,
                folder,
                vfs,
                nonce,
                clock,
                events,
                tasks,
                governor,
                sealing: live_state,
                object_storage,
            };
            let taken = taking.take(live_epoch).await;
            if let (Ok(checkpoint), Some(registry)) = (&taken, registry.upgrade()) {
                let checkpointed =
                    Command::Checkpointed(checkpoint.run_id.clone(), Box::new(checkpoint.clone()));
                let _ = registry.send(checkpointed).await;
            }
            let _ = answer.send(taken);
        });
    }

    /// Stops the live Run `run_id` for `reason` with a Checkpoint at
    /// `location`, or answers an ended one's report.
    async fn stop(
        &mut self,
        run_id: &RunId,
        reason: StopReason,
        location: Option<PathBuf>,
    ) -> Reply<Result<watch::Receiver<Option<Ended>>, RunError>> {
        self.end_with(run_id, End::Stopped(reason), location).await
    }

    /// Answers `answer` the machine's identity, read from the home beside
    /// the loop, or drawn and kept there, the first time: the calls that
    /// ask meanwhile wait for that read (ADR 0056).
    fn machine(&mut self, answer: oneshot::Sender<Result<String, RunError>>) {
        match &mut self.machine {
            Machine::Read(machine) => _ = answer.send(Ok(machine.clone())),
            Machine::Reading(waiting) => waiting.push(answer),
            Machine::Unread => {
                self.machine = Machine::Reading(vec![answer]);
                let root = self.setup.engine.home().root().to_owned();
                let drawn = format!(
                    "{:016x}{:016x}",
                    self.setup.entropy.next_u64(),
                    self.setup.entropy.next_u64()
                );
                let (disk, decisions) = (Arc::clone(&self.disk), self.decisions());
                self.beside(None, async move {
                    let file = root.join(MACHINE_FILE);
                    let read = disk
                        .blocking(move || folder::machine_identity(&file, &drawn))
                        .await
                        .map_err(|error| error.to_string());
                    // A dropped answer says the engine stopped.
                    let _ = decisions.machine_read(root, read).await;
                });
            }
        }
    }

    /// Keeps the machine's identity `read` from the home `root`, and
    /// answers the calls that waited for it; a failed read is tried again
    /// by the next call.
    fn machine_read(&mut self, root: &Path, read: Result<String, String>) {
        let waiting = match std::mem::replace(&mut self.machine, Machine::Unread) {
            Machine::Reading(waiting) => waiting,
            Machine::Unread | Machine::Read(_) => Vec::new(),
        };
        match read {
            Ok(machine) => {
                for answer in waiting {
                    let _ = answer.send(Ok(machine.clone()));
                }
                self.machine = Machine::Read(machine);
            }
            Err(error) => {
                for answer in waiting {
                    let _ = answer.send(Err(RunError::Unavailable {
                        run_id: RunId::parse("machine").expect("invariant: `machine` is a Run ID"),
                        folder: root.to_path_buf(),
                        error: error.clone(),
                    }));
                }
            }
        }
    }

    /// The registry supplies live inputs without reading through an active
    /// writer. Only a verified Run file or Checkpoint can supply a new writer.
    fn read_resume(
        &mut self,
        run_id: RunId,
        checkpoint: Option<PathBuf>,
        answer: oneshot::Sender<Result<ResumeRead, RunError>>,
    ) {
        let live = self.live.get(&run_id);
        if checkpoint.is_none()
            && let Some(live) = live
        {
            let _ = answer.send(Ok(ResumeRead::Live {
                inputs: live.inputs.clone(),
                fixed_settings: live.fixed_settings.clone(),
            }));
            return;
        }
        let in_use = live.is_some();
        let disk = self.disk_of(&run_id);
        self.beside(Some(run_id), async move {
            let held = disk.held(checkpoint.as_deref()).await;
            // Validate an explicit Checkpoint even when the ID is live,
            // but never resolve its key for a writer we cannot open.
            let _ = answer.send(held.map(|held| {
                if in_use {
                    ResumeRead::Live {
                        inputs: held.inputs,
                        fixed_settings: held.fixed_settings,
                    }
                } else {
                    ResumeRead::Stored(Box::new(held))
                }
            }));
        });
    }

    /// The answer to a resume of the Run `run_id` when it is live in this
    /// engine, which does not resume it: refused when the resume's `fixed`
    /// settings change a key fixed for the Run's life.
    fn resumed_live(
        &self,
        run_id: &RunId,
        fixed: &FixedSettings,
    ) -> Option<Result<Resumed, RunError>> {
        let live = self.live.get(run_id)?;
        Some(
            self.check_resume_settings(run_id, fixed, &live.fixed_settings)
                .map(|()| Resumed::Live {
                    run_id: run_id.clone(),
                    folder: self.folder(run_id),
                }),
        )
    }

    fn check_resume_settings(
        &self,
        run_id: &RunId,
        fixed: &FixedSettings,
        kept: &str,
    ) -> Result<(), RunError> {
        let began = FixedSettings::read(kept).ok_or_else(|| RunError::Unavailable {
            run_id: run_id.clone(),
            folder: self.folder(run_id),
            error: "the Run's fixed settings are malformed".to_owned(),
        })?;
        fixed
            .unchanged(run_id, &began, Compared::Given)
            .map_err(RunError::FixedSetting)
    }

    /// Records that the live Run `run_id` needs `product` now: in the loop,
    /// then in its run file and its Run index row beside it.
    fn uses(&mut self, run_id: &RunId, product: Product) {
        let Some(live) = self.live.get_mut(run_id) else {
            return;
        };
        let Some(run) = &live.run else {
            return;
        };
        if live.needs.contains(product) {
            return;
        }
        live.needs = product;
        let needs = text(&product);
        let state = run.state.clone();
        let row = self.index_row(&self.live[run_id], Lifecycle::Running, None);
        let index = self.setup.engine.run_index().clone();
        self.beside(Some(run_id.clone()), async move {
            if let Err(error) = state
                .write(move |connection| {
                    connection
                        .prepare_cached("UPDATE run SET needs = ?1")?
                        .execute([needs])
                        .map(drop)
                })
                .await
            {
                tracing::warn!(%error, "the Product the Run needs was not recorded");
            }
            opening::write_index(&index, row).await;
        });
    }

    /// The disk of the Run `run_id`, for its work beside the loop.
    fn disk_of(&self, run_id: &RunId) -> opening::Disk {
        opening::Disk::new(opening::DiskParts {
            run_id: run_id.clone(),
            folder: self.folder(run_id),
            owner: Arc::clone(&self.disk),
            clock: self.setup.engine.clock(),
            lock_retry_total: self.setup.engine.waits_now().run_lock_retry_total,
            vfs: self.setup.run_state.vfs.clone(),
            install: self.setup.install.clone(),
            index: self.setup.engine.run_index().clone(),
            response_cache: self.setup.engine.response_cache().clone(),
        })
    }

    /// The loop, as the work beside it hands it each decision.
    fn decisions(&self) -> Decisions {
        Decisions(self.runs.clone())
    }

    /// What the Run `run_id`'s start or resume opens it with, under its
    /// resolved `settings`, started on `connection`.
    fn opening(
        &mut self,
        run_id: &RunId,
        client: ClientConnection,
        essential: Vec<PathBuf>,
        settings: Option<&RunSettings>,
    ) -> opening::Opening {
        opening::Opening::new(opening::OpeningParts {
            run_id: run_id.clone(),
            folder: self.folder(run_id),
            disk: self.disk_of(run_id),
            entropy: self.setup.entropy.fork(),
            host: self.decisions(),
            connection: client.connection,
            behind_gateway: client.behind_gateway,
            limits: Arc::clone(&self.limits),
            governor: self.setup.governor.clone(),
            essential,
            options: self.opened_with(settings),
            tables: self.setup.tables.clone(),
            writer: Arc::new(self.owner.child_for(OwnerKind::Run)),
            audit: self.setup.engine.audit().clone(),
            limit_scope_readers: Arc::clone(&self.setup.limit_scope_readers),
            plugins_folder: self.setup.engine.home().plugins(),
        })
    }

    /// Starts a Run as [`Runs::start`] says: a Run this engine runs
    /// under its Run ID is compared in the loop, and one its folder holds,
    /// or a new one, beside it, which answers `answer` once its Run began
    /// or was refused.
    fn start(
        &mut self,
        request: Box<StartRequest>,
        client: ClientConnection,
        answer: oneshot::Sender<Result<Started, StartError>>,
    ) {
        let StartRequest {
            mut start,
            clean_up_published_at,
            extra_limit_scopes,
            secrets,
            link,
        } = *request;
        let run_id = match &start.run_id {
            Some(run_id) => run_id.clone(),
            None => self.generated_id(),
        };
        // Its tags and inputs pass through the `Mask` before run state and
        // the Run index keep them (spec #564), as every writer does.
        let given = canonical_inputs(&start.inputs);
        let mut kept = start.inputs.clone();
        for value in kept.values_mut() {
            self.setup.masks.apply_value(value, Scope::Kept);
        }
        let inputs = canonical_inputs(&kept);
        start.tags = masked_tags(&self.setup.masks, &start.tags);
        let declared = opening::Declared {
            kind: start.kind,
            needs: start.needs,
            given,
            inputs: inputs.clone(),
            fixed: FixedSettings::of(start.settings.as_ref(), &self.setup.masks),
        };
        // The start table (ADR 0102): a Run this engine runs is in use.
        if let Some(live) = self.live.get(&run_id) {
            let found = Found {
                kind: live.kind,
                needs: live.needs,
                caller: CALLER.to_owned(),
                inputs: live.inputs.clone(),
                lifecycle: live.lifecycle,
                fixed_settings: live.fixed_settings.clone(),
            };
            let folder = live.folder.clone();
            let refused = self
                .found(&run_id, &declared, &found)
                .and(Err(StartError::Live { run_id, folder }));
            let _ = answer.send(refused);
            return;
        }
        let row = self.run_row(&run_id, &start, clean_up_published_at, inputs, self.now());
        let syncing = self.start_syncing(start.kind);
        let essential = self.engine_folders().essential();
        let opening = self.opening(&run_id, client, essential, start.settings.as_ref());
        self.beside(Some(run_id), async move {
            let started = opening
                .start(declared, start, extra_limit_scopes, secrets, (row, syncing))
                .await;
            if let Ok(Started::New(run)) = &started {
                link.add_to(run.identity.span());
            }
            let _ = answer.send(started);
        });
    }

    /// Resumes an interrupted Run as [`Runs::resume`] says: one this
    /// engine runs is answered in the loop, and any other beside it, which
    /// answers `answer` once the Run went on or was refused.
    fn resume(
        &mut self,
        request: Box<ResumeRequest>,
        client: ClientConnection,
        answer: oneshot::Sender<Result<Resumed, RunError>>,
    ) {
        let ResumeRequest {
            resume,
            link,
            unlocked,
            source,
            ready,
        } = *request;
        // Fixed keys the resume gives keep their values, in any state (ADR 0102).
        let fixed = FixedSettings::of(resume.settings.as_ref(), &self.setup.masks);
        if let Some(live) = self.resumed_live(&resume.run_id, &fixed) {
            let _ = answer.send(live);
            return;
        }
        let run_id = resume.run_id.clone();
        let ResumeRead::Stored(expected) = source else {
            // The live writer finished between preflight and this decision.
            let _ = answer.send(Err(RunError::InUse {
                folder: self.folder(&run_id),
                run_id,
            }));
            return;
        };
        let essential = vec![
            self.run_state_of(&self.folder(&run_id)),
            self.setup.engine.home().root().to_owned(),
        ];
        let opening = self.opening(&run_id, client, essential, resume.settings.as_ref());
        self.beside(Some(run_id), async move {
            let resumed = opening
                .resume(resume, fixed, unlocked, *expected, ready)
                .await;
            if let Ok(Resumed::New { run, .. }) = &resumed {
                link.add_to(run.identity.span());
            }
            let _ = answer.send(resumed);
        });
    }

    /// Whether the Run `run_id` that a start found, `found`, matches what
    /// the start `declared`, and what the start table (ADR 0102) answers
    /// of it: a finished one is answered as it ended, and any other is
    /// interrupted, which its caller resumes.
    fn found(
        &self,
        run_id: &RunId,
        declared: &opening::Declared,
        found: &Found,
    ) -> Result<opening::FoundRun, StartError> {
        let mut differences = Vec::new();
        if found.needs != declared.needs {
            differences.push(StartInput::Product);
        }
        if found.kind != declared.kind {
            differences.push(StartInput::Kind);
        }
        if found.caller != CALLER {
            differences.push(StartInput::Caller);
        }
        // A value that left the masks since the Run kept its inputs
        // masked is no difference: an input differs when it differs
        // both masked and as given.
        let unmasked = input_differences(&found.inputs, &declared.given);
        differences.extend(
            input_differences(&found.inputs, &declared.inputs)
                .into_iter()
                .filter(|input| unmasked.contains(input)),
        );
        if !differences.is_empty() {
            return Err(StartError::Conflict {
                run_id: run_id.clone(),
                differences,
            });
        }
        // A start declares the whole Run again: every key fixed for
        // its life keeps the value it began with (ADRs 0102 and 0120).
        let began =
            FixedSettings::read(&found.fixed_settings).ok_or_else(|| StartError::Unavailable {
                run_id: run_id.clone(),
                folder: self.folder(run_id),
                error: "the Run's fixed settings are malformed".to_owned(),
            })?;
        declared
            .fixed
            .unchanged(run_id, &began, Compared::Every)
            .map_err(StartError::FixedSetting)?;
        if let Err(refused) = lifecycle::apply(found.lifecycle, RunEvent::Start) {
            let folder = self.folder(run_id);
            return Err(match RunError::refused(run_id, &folder, refused) {
                RunError::InUse { run_id, folder } => StartError::InUse { run_id, folder },
                other => StartError::Internal {
                    run_id: run_id.clone(),
                    message: other.to_string(),
                },
            });
        }
        if found.lifecycle != Lifecycle::Finished {
            return Ok(opening::FoundRun::Interrupted);
        }
        Ok(opening::FoundRun::Ended(RunStarted {
            run_id: run_id.clone(),
            started_as: StartedAs::Ended,
            lifecycle: found.lifecycle,
            needs: found.needs,
        }))
    }

    /// Forgets the end of the Run `run_id`, whose state is gone.
    fn forget(&mut self, run_id: &RunId) {
        self.ended.forget(run_id);
        self.found_ended.remove(run_id);
        self.unrecorded.remove(run_id);
    }

    /// Whether this engine may resume the Run `run_id` that `held` holds:
    /// one bound to its machine only there, `machine` (ADR 0056), one of
    /// its Product only, and none while the filesystem of its run state or
    /// of the Goodfetch home is at `critical`, as `critical` read it (ADR
    /// 0122); then whether its `fixed` settings are unchanged, and the
    /// Lifecycle the Run's table takes it to, none when it leaves it as it
    /// is.
    fn may_resume(
        &self,
        run_id: &RunId,
        held: &checkpoint::Held,
        host: ResumeHostCheck,
        fixed: &FixedSettings,
        event: RunEvent,
    ) -> Result<Option<Lifecycle>, RunError> {
        let ResumeHostCheck { machine, critical } = host;
        if let Some(RunBinding::Machine { machine: bound }) = &held.binding
            && Some(bound) != machine.as_ref()
        {
            return Err(RunError::BoundToMachine(run_id.clone()));
        }
        if !self.setup.product.contains(held.needs) {
            return Err(RunError::NotInProduct {
                run_id: run_id.clone(),
                needs: held.needs,
            });
        }
        if let Some((folder, filesystem)) = critical {
            return Err(RunError::ResourcesExhausted(Box::new(StorageExhausted {
                run_id: run_id.clone(),
                folder,
                filesystem,
            })));
        }
        self.check_resume_settings(run_id, fixed, &held.fixed_settings)?;
        match lifecycle::apply(held.lifecycle, event) {
            Ok(Next::To(next)) => Ok(Some(next)),
            Ok(Next::Unchanged) => Ok(None),
            Err(refused) => Err(RunError::refused(run_id, &self.folder(run_id), refused)),
        }
    }

    /// Takes `live`, which went live with `timeout` and a Checkpoint every
    /// `interval`, among the live Runs, and answers its Run.
    fn went_live(
        &mut self,
        mut live: Live,
        timeout: Option<Duration>,
        interval: Option<Duration>,
    ) -> LiveRun {
        let run = live
            .run
            .clone()
            .expect("invariant: a Run goes live with its writer");
        let collie_recipe_run = run.identity.is_collie_recipe_run();
        if collie_recipe_run {
            live.collie_recipe_run = true;
            self.collie_recipes
                .fetch_add(1, crate::sync::Ordering::Release);
        }
        watch_safe_points(&run, timeout, live.ended_by);
        self.setup.metrics.run_live(live.kind);
        self.watch_panics(&live, &run);
        self.live.insert(live.id.clone(), live);
        if let Some(interval) = interval {
            run.identity.spawn(periodic_checkpoints(
                run.clone(),
                self.runs.clone(),
                interval,
            ));
        }
        run
    }

    /// Builds a newly started Run's [`Live`] entry and Run index row before it
    /// goes live.
    fn prepare_started(&mut self, activation: opening::StartedActivation) -> PreparedLive {
        let opening::StartedActivation {
            run_id,
            run_instance,
            folder,
            state,
            charging,
            connection,
            behind_gateway,
            settings,
            keys,
            extra_limit_scopes,
            kind,
            needs,
            tags,
            inputs,
            fixed_settings,
            ended_by,
            started_at,
            policy_version,
            weakened,
            writer,
            lock,
            detached,
            initial_trace_storage,
            ..
        } = activation;
        let (recipe, recording) = parse_recorded_inputs(&inputs).unwrap_or_default();
        let strict_replay = is_strict_replay(recording.as_ref());
        let (run, let_finish) = self.new_run(NewRunArgs {
            run_id: &run_id,
            kind,
            state,
            connection,
            behind_gateway,
            settings,
            tags: &tags,
            recipe,
            strict_replay,
            keys,
            extra_limit_scopes: &extra_limit_scopes,
            run_instance: run_instance.clone(),
            initial_trace_seq: 1,
            trace_resume: None,
        });
        if let Some(level) = initial_trace_storage {
            apply_trace_storage_level(&run, folder.join("trace"), level, self.setup.engine.clock());
        }
        run.shared.charging.hold(charging);
        let trace_sampled = self.setup.governor.sample(folder.join("trace"));
        let live = Live {
            id: run_id,
            run_instance,
            progress: run.shared.progress.clone(),
            run: Some(run),
            let_finish,
            folder,
            kind,
            needs,
            tags,
            inputs,
            fixed_settings,
            ended_by,
            started_at,
            policy_version,
            weakened,
            report: watch::Sender::new(None),
            writer,
            lock: Arc::new(lock),
            // A detached Run is no Connection's, so no Connection's
            // end stops it (ADR 0102).
            connection: connection.filter(|_| !detached),
            checkpoint: None,
            progress_message: None,
            lifecycle: Lifecycle::Running,
            storage: None,
            warned_low: BTreeSet::new(),
            sampled_after: self.setup.governor.storage_samples_begun(),
            raw_endings: Vec::new(),
            _trace_sampled: trace_sampled,
            essential_folder: None,
            closing_endings: None,
            collie_recipe_run: false,
        };
        let row = self.index_row(&live, Lifecycle::Running, None);
        let index = self.setup.engine.run_index().clone();
        let events = self.setup.events.clone();
        PreparedLive {
            live,
            row,
            index,
            events,
        }
    }

    /// Builds a resumed Run's [`Live`] entry and Run index row before it goes live.
    fn prepare_resumed_live(&self, params: PrepareResumedLive) -> PreparedLive {
        let PrepareResumedLive {
            run_id,
            run,
            let_finish,
            folder,
            recorded,
            fixed_settings,
            weakened,
            progress_message,
            writer,
            lock,
            connection,
            lifecycle,
        } = params;
        let trace_sampled = self.setup.governor.sample(folder.join("trace"));
        let kind = recorded.kind;
        let live = Live {
            id: run_id,
            run_instance: recorded.run_instance,
            progress: run.shared.progress.clone(),
            run: Some(run),
            let_finish,
            folder,
            kind,
            needs: recorded.needs,
            tags: recorded.tags,
            inputs: recorded.inputs,
            fixed_settings,
            ended_by: self.driving(kind).ended_by,
            started_at: recorded.started_at,
            policy_version: recorded.policy_version,
            weakened,
            report: watch::Sender::new(None),
            writer,
            lock: Arc::new(lock),
            connection,
            checkpoint: None,
            progress_message,
            lifecycle,
            storage: None,
            warned_low: BTreeSet::new(),
            sampled_after: self.setup.governor.storage_samples_begun(),
            raw_endings: Vec::new(),
            _trace_sampled: trace_sampled,
            essential_folder: None,
            closing_endings: None,
            collie_recipe_run: false,
        };
        let row = self.index_row(&live, lifecycle, None);
        let index = self.setup.engine.run_index().clone();
        let events = self.setup.events.clone();
        PreparedLive {
            live,
            row,
            index,
            events,
        }
    }

    /// Handles a typed [`Decision`] from work running beside the loop.
    fn decide(&mut self, decision: Decision) {
        match decision {
            Decision::WatchConfiguredFolders(configured) => {
                self.watch_configured_folders(configured);
            }
            Decision::ProgressMessage {
                run_id,
                message,
                answer,
            } => {
                let _ = answer.send(self.record_progress_message(&run_id, message));
            }
            Decision::TakeCheckpoint {
                run_id,
                location,
                lifecycle,
                answer,
            } => self.take_checkpoint(run_id, location, lifecycle, answer),
            Decision::MachineRead { root, read } => self.machine_read(&root, read),
            Decision::Forget { run_id, answer } => {
                self.forget(&run_id);
                let _ = answer.send(());
            }
            Decision::CheckFound {
                run_id,
                declared,
                found,
                answer,
            } => {
                let found = self.found(&run_id, &declared, &found);
                if let Ok(opening::FoundRun::Ended(_)) = &found {
                    self.found_ended.insert(run_id);
                }
                let _ = answer.send(found);
            }
            Decision::ReportOf { run_id, answer } => {
                let _ = answer.send(self.report_of(&run_id));
            }
            Decision::MayResume { request, answer } => {
                let opening::MayResumeRequest {
                    run_id,
                    held,
                    machine,
                    critical,
                    fixed,
                    event,
                } = *request;
                let decided = self.may_resume(
                    &run_id,
                    &held,
                    ResumeHostCheck { machine, critical },
                    &fixed,
                    event,
                );
                let _ = answer.send((decided, held));
            }
            Decision::SdkHandlers { connection, answer } => {
                let _ = answer.send(self.sdk_handlers.get(&connection).cloned());
            }
            Decision::ReopenCheck { kind, answer } => {
                let _ = answer.send(self.driving(kind).reopen_check);
            }
            Decision::ForgetEnded { run_id, answer } => {
                self.ended.forget(&run_id);
                self.unrecorded.remove(&run_id);
                let _ = answer.send(self.unrecorded_redone.remove(&run_id));
            }
            Decision::PrepareStarted { activation, answer } => {
                let _ = answer.send(self.prepare_started(*activation));
            }
            Decision::NewResumedRun { params, answer } => {
                let _ = answer.send(self.new_resumed_run(*params));
            }
            Decision::PrepareResumedLive { params, answer } => {
                let _ = answer.send(self.prepare_resumed_live(*params));
            }
            Decision::WentLive {
                live,
                timeout,
                interval,
                answer,
            } => {
                let _ = answer.send(self.went_live(*live, timeout, interval));
            }
        }
    }

    fn record_progress_message(
        &mut self,
        run_id: &RunId,
        message: ProgressMessage,
    ) -> Option<(RunIndexRow, Progress)> {
        self.live.get_mut(run_id)?.progress_message = Some(message);
        let live = &self.live[run_id];
        Some((
            self.index_row(live, Lifecycle::Running, None),
            live.progress.clone(),
        ))
    }

    fn new_resumed_run(
        &mut self,
        params: NewResumedRun,
    ) -> (LiveRun, watch::Sender<bool>, Arc<TaskOwner>) {
        let trace_folder = self.folder(&params.run_id).join("trace");
        let (run, let_finish) = self.new_run(NewRunArgs {
            run_id: &params.run_id,
            kind: params.kind,
            state: params.state,
            connection: params.connection,
            behind_gateway: params.behind_gateway,
            settings: params.settings,
            tags: &params.tags,
            recipe: params.recipe,
            strict_replay: params.strict_replay,
            keys: params.keys,
            extra_limit_scopes: &params.extra_limit_scopes,
            run_instance: params.run_instance,
            initial_trace_seq: params.initial_trace_seq,
            trace_resume: Some(params.trace_resume),
        });
        if let Some(level) = params.initial_trace_storage {
            apply_trace_storage_level(&run, trace_folder, level, self.setup.engine.clock());
        }
        (run, let_finish, Arc::clone(&self.disk))
    }
}

struct NewRunArgs<'a> {
    run_id: &'a RunId,
    kind: RunKind,
    state: RunState,
    connection: Option<ConnectionId>,
    behind_gateway: bool,
    settings: Option<RunSettings>,
    tags: &'a Tags,
    recipe: Option<crate::settings::RunRecipe>,
    strict_replay: bool,
    keys: Keys,
    extra_limit_scopes: &'a [LimitScope],
    run_instance: Option<RunInstance>,
    initial_trace_seq: u64,
    trace_resume: Option<run_trace::TraceResumeInit>,
}

struct RunChargingArgs<'a> {
    identity: &'a RunIdentity,
    state: &'a RunState,
    stop: &'a StopAsker,
    connection: Option<ConnectionId>,
    extra_limit_scopes: &'a [LimitScope],
    read_interval: Duration,
    thresholds: Vec<u64>,
}

struct NewTraceArgs<'a> {
    kind: RunKind,
    run_id: &'a RunId,
    folder: &'a Path,
    resolved: Option<&'a Resolved>,
    mask: crate::mask::Mask,
    run_owner: &'a Arc<TaskOwner>,
    warnings: &'a ReportWarnings,
    state: &'a RunState,
    initial_seq: u64,
    resume: Option<run_trace::TraceResumeInit>,
}

/// The registry's loop is gone: the engine stops, and so does the work
/// beside it.
struct Gone;

impl From<Gone> for StartError {
    fn from(_: Gone) -> Self {
        Self::Stopped
    }
}

impl From<Gone> for RunError {
    fn from(_: Gone) -> Self {
        Self::Stopped
    }
}

/// The registry's loop, as the work beside it hands it each decision.
#[derive(Clone)]
struct Decisions(mpsc::WeakSender<Command>);

impl Decisions {
    /// Sends `decision` to the loop and awaits its `answered` channel.
    async fn ask<T>(&self, build: impl FnOnce(oneshot::Sender<T>) -> Decision) -> Result<T, Gone> {
        let (answer, answered) = oneshot::channel();
        self.send(Command::Decide(Box::new(build(answer)))).await?;
        answered.await.map_err(|_| Gone)
    }

    async fn progress_message(
        &self,
        run_id: RunId,
        message: ProgressMessage,
    ) -> Result<Option<(RunIndexRow, Progress)>, Gone> {
        self.ask(|answer| Decision::ProgressMessage {
            run_id,
            message,
            answer,
        })
        .await
    }

    async fn take_checkpoint(
        &self,
        run_id: RunId,
        location: Option<PathBuf>,
        lifecycle: Lifecycle,
        answer: oneshot::Sender<Result<Checkpoint, RunError>>,
    ) -> Result<(), Gone> {
        self.send(Command::Decide(Box::new(Decision::TakeCheckpoint {
            run_id,
            location,
            lifecycle,
            answer,
        })))
        .await
    }

    async fn machine_read(&self, root: PathBuf, read: Result<String, String>) -> Result<(), Gone> {
        self.send(Command::Decide(Box::new(Decision::MachineRead {
            root,
            read,
        })))
        .await
    }

    /// The machine's identity, which the loop reads once (ADR 0056).
    async fn machine(&self) -> Result<String, RunError> {
        let (answer, answered) = oneshot::channel();
        self.send(Command::Machine(answer)).await?;
        answered.await.map_err(|_| RunError::Stopped)?
    }

    /// Sends `command` to the loop, holding its mailbox only meanwhile, so
    /// the work beside it never keeps the registry from ending.
    async fn send(&self, command: Command) -> Result<(), Gone> {
        let registry = self.0.upgrade().ok_or(Gone)?;
        registry.send(command).await.map_err(|_| Gone)
    }

    /// Writes a prepared Run's index row, marks it live in the loop, and
    /// publishes its axes.
    async fn finish_go_live(
        &self,
        prepared: PreparedLive,
        lifecycle: Lifecycle,
        timers: LiveTimers,
    ) -> Result<LiveRun, Gone> {
        let PreparedLive {
            live,
            row,
            index,
            events,
        } = prepared;
        let LiveTimers { timeout, interval } = timers;
        opening::write_index(&index, row).await;
        let run_id = live.id.clone();
        let run = self
            .ask(|answer| Decision::WentLive {
                live: Box::new(live),
                timeout,
                interval,
                answer,
            })
            .await?;
        events
            .publish_axes(RunAxes {
                run_id,
                lifecycle,
                verdict: None,
                completeness: None,
            })
            .await;
        Ok(run)
    }

    /// Forgets any remembered end of `run_id` after its crashed state was discarded.
    async fn forget(&self, run_id: RunId) -> Result<(), Gone> {
        self.ask(|answer| Decision::Forget { run_id, answer }).await
    }

    /// Compares a Run found on disk against what the start declared, recording
    /// a finished match in the registry.
    async fn check_found(
        &self,
        run_id: RunId,
        declared: opening::Declared,
        found: Found,
    ) -> Result<opening::FoundRun, StartError> {
        self.ask(|answer| Decision::CheckFound {
            run_id,
            declared: Box::new(declared),
            found: Box::new(found),
            answer,
        })
        .await?
    }

    /// Whether the interrupted Run `run_id` was stopped by a Limit.
    async fn was_stopped_by_limit(&self, run_id: RunId) -> Result<bool, StartError> {
        let report = self
            .ask(|answer| Decision::ReportOf { run_id, answer })
            .await?;
        // A Run whose run file holds no report, killed while it ran, was
        // stopped by no Limit; one whose file cannot be read fails the
        // resume that follows with that cause.
        let Ok(ended) = report.resolve().await else {
            return Ok(false);
        };
        Ok(matches!(
            &*ended.borrow(),
            Some(Ended::Report(report) | Ended::Unwritten(report))
                if matches!(report.stop_reason, Some(StopReason::Limit(_)))
        ))
    }

    /// Decides in the loop whether this engine may resume the Run.
    async fn may_resume(
        &self,
        request: opening::MayResumeRequest,
    ) -> Result<(Option<Lifecycle>, checkpoint::Held), RunError> {
        let (decided, held) = self
            .ask(|answer| Decision::MayResume {
                request: Box::new(request),
                answer,
            })
            .await?;
        Ok((decided?, held))
    }

    /// The SDK handlers registered on `connection`, if any.
    async fn sdk_handlers(
        &self,
        connection: Option<ConnectionId>,
    ) -> Result<Option<SdkHandlers>, Gone> {
        self.ask(|answer| Decision::SdkHandlers { connection, answer })
            .await
    }

    /// The kind's reopen check registered for `kind`, if any.
    async fn reopen_check(&self, kind: RunKind) -> Result<Option<ReopenCheck>, Gone> {
        self.ask(|answer| Decision::ReopenCheck { kind, answer })
            .await
    }

    /// Forgets remembered ended/unrecorded state for `run_id` and returns any
    /// unrecorded redone report to carry into the resumed Run.
    async fn forget_ended(
        &self,
        run_id: RunId,
    ) -> Result<Option<goodfetch_protocol::run::RedoneReport>, Gone> {
        self.ask(|answer| Decision::ForgetEnded { run_id, answer })
            .await
    }

    /// Makes a newly started Run live in the registry and returns its [`RunParts`].
    async fn activate_started(
        &self,
        activation: opening::StartedActivation,
    ) -> Result<RunParts, Gone> {
        let timers = LiveTimers {
            timeout: activation.timeout,
            interval: activation.checkpoint_interval,
        };
        let prepared = self
            .ask(|answer| Decision::PrepareStarted {
                activation: Box::new(activation),
                answer,
            })
            .await?;
        let run = self
            .finish_go_live(prepared, Lifecycle::Running, timers)
            .await?;
        Ok(parts(&run))
    }

    /// Makes a reopened Run live in the registry and returns its [`RunParts`].
    async fn activate_resumed(
        &self,
        activation: opening::ResumedActivation,
    ) -> Result<RunParts, Gone> {
        let opening::ResumedActivation {
            run_id,
            folder,
            state,
            connection,
            behind_gateway,
            settings,
            keys,
            extra_limit_scopes,
            recorded,
            fixed_settings,
            weakened,
            changed,
            was_running,
            lifecycle,
            progress_message,
            writer,
            lock,
            detached,
            timeout,
            checkpoint_interval,
            initial_trace_storage,
            initial_trace_seq,
            trace_resume,
        } = activation;
        let (id, kind, tags) = (run_id.clone(), recorded.kind, recorded.tags.clone());
        let (recipe, recording) = parse_recorded_inputs(&recorded.inputs).unwrap_or_default();
        let strict_replay = is_strict_replay(recording.as_ref());
        let (run, let_finish, disk_owner) = self
            .ask(|answer| Decision::NewResumedRun {
                params: Box::new(NewResumedRun {
                    run_id: id,
                    kind,
                    state,
                    connection,
                    behind_gateway,
                    settings,
                    tags,
                    recipe,
                    strict_replay,
                    keys,
                    extra_limit_scopes,
                    run_instance: recorded.run_instance.clone(),
                    initial_trace_seq,
                    initial_trace_storage,
                    trace_resume,
                }),
                answer,
            })
            .await?;
        trace_changes(&run, &changed).await;
        run.shared.charging.read_limits(&disk_owner).await;
        if was_running {
            warn_over_charged(&run).await;
        }
        run.shared
            .progress
            .resumed(lifecycle, progress_message.clone());
        let prepared = self
            .ask(|answer| Decision::PrepareResumedLive {
                params: Box::new(PrepareResumedLive {
                    run_id,
                    run,
                    let_finish,
                    folder,
                    recorded,
                    fixed_settings,
                    weakened,
                    progress_message,
                    writer,
                    lock,
                    // A detached Run is no Connection's, so no Connection's end
                    // stops it (ADR 0102).
                    connection: connection.filter(|_| !detached),
                    lifecycle,
                }),
                answer,
            })
            .await?;
        let run = self
            .finish_go_live(
                prepared,
                lifecycle,
                LiveTimers {
                    timeout,
                    interval: checkpoint_interval,
                },
            )
            .await?;
        Ok(parts(&run))
    }
}

/// Announces that the Run `run_id` stops for `cause` (RT-14): migrating or
/// aborting when it is, then stopping.
async fn announce_stop(events: &Events, run_id: &RunId, cause: &StopReason) {
    if *cause == StopReason::Migrate {
        let migrating = RunMigrating {
            run_id: run_id.clone(),
        };
        events
            .publish(&RUN_MIGRATING, Some(run_id.as_str()), &migrating)
            .await;
    }
    if let StopReason::Abort { by, .. } = cause {
        let aborting = RunAborting {
            run_id: run_id.clone(),
            by: *by,
        };
        events
            .publish(&RUN_ABORTING, Some(run_id.as_str()), &aborting)
            .await;
    }
    let stopping = RunStopping {
        run_id: run_id.clone(),
        cause: cause.clone(),
    };
    events
        .publish(&RUN_STOPPING, Some(run_id.as_str()), &stopping)
        .await;
}

/// Writes a Checkpoint of a Run every `interval` of its clock until it
/// stops; one that fails is logged and the next is tried, and one onto
/// a filesystem at the `low` storage level or worse is skipped, as the run
/// file still holds the state (ADR 0122).
async fn periodic_checkpoints(
    run: LiveRun,
    registry: mpsc::WeakSender<Command>,
    interval: Duration,
) {
    let clock = run.identity.clock();
    loop {
        tokio::select! {
            biased;
            () = run.owner.token().cancelled() => return,
            () = clock.sleep(interval) => {}
        }
        let low = run
            .shared
            .files
            .storage_level()
            .is_some_and(|level| level >= StorageLevel::Low);
        if low {
            tracing::debug!(run_id = %run.identity.id(), "a periodic Checkpoint was skipped: its filesystem is low on space");
            continue;
        }
        let result = async {
            let commands = registry.upgrade().ok_or(RunError::Stopped)?;
            let (answer, answered) = oneshot::channel();
            commands
                .send(Command::Checkpoint(run.identity.id().clone(), None, answer))
                .await
                .map_err(|_| RunError::Stopped)?;
            answered.await.map_err(|_| RunError::Stopped)?
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, run_id = %run.identity.id(), "a periodic Checkpoint was not written");
            if let RunError::WriteFailed {
                folder, message, ..
            } = &error
            {
                let warning = RunWarning {
                    code: goodfetch_protocol::run::warning::FILE_WRITE_FAILED.to_owned(),
                    message: format!("A periodic Checkpoint could not be written ({message})."),
                    sessions: Vec::new(),
                    folder: Some(folder.display().to_string()),
                    path: None,
                    details: None,
                };
                if let Err(error) = run.shared.warnings.warn(warning).await {
                    tracing::warn!(%error, run_id = %run.identity.id(), "the warning of a failed periodic Checkpoint was not kept");
                }
            }
        }
    }
}

/// Removes a temporary staged Checkpoint file on async blocking threads when
/// explicitly cleaned up, with a best-effort fallback on drop for panics or
/// cancelled futures.
pub(crate) struct StagedCheckpointFile(Option<PathBuf>);

impl StagedCheckpointFile {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    /// Atomically writes `bytes` to `path` on `blocking` and returns a guard
    /// owning the staged file.
    ///
    /// Constructing the guard inside the blocking closure before writing
    /// guarantees cleanup on both post-`persist` errors (such as a failing
    /// `sync_folder`) and future cancellation/drop (Tokio drops an unreceived
    /// blocking return value on the blocking thread).
    pub(crate) async fn write(
        blocking: &crate::tasks::BlockingThreads,
        path: PathBuf,
        bytes: hyper::body::Bytes,
    ) -> std::io::Result<Self> {
        blocking
            .run(move || {
                let guard = Self::new(path);
                crate::durable::create_and_replace(guard.path(), &bytes)?;
                Ok(guard)
            })
            .await
    }

    pub(crate) fn path(&self) -> &Path {
        self.0
            .as_deref()
            .expect("invariant: staged checkpoint path is present until removed")
    }

    pub(crate) async fn remove(mut self, blocking: &crate::tasks::BlockingThreads) {
        if let Some(path) = self.0.take() {
            #[expect(
                clippy::disallowed_methods,
                reason = "removes temporary staged Checkpoint file on the owner's blocking threads"
            )]
            let _ = blocking.run(move || std::fs::remove_file(&path)).await;
        }
    }
}

impl Drop for StagedCheckpointFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            #[expect(
                clippy::disallowed_methods,
                reason = "best-effort fallback cleanup of a temporary Checkpoint staging file on drop"
            )]
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A Checkpoint being written of a Run, live or interrupted.
struct Taking {
    run_id: RunId,
    folder: PathBuf,
    destination: PathBuf,
    vfs: Option<String>,
    nonce: u64,
    clock: Clock,
    events: Events,
    tasks: Arc<TaskOwner>,
    /// What tells whether its destination's filesystem is at `critical`.
    governor: Governor,
    /// A live Run's writer, whose open batch it seals before it copies the
    /// run file, so the copy holds every write answered before it (ADR
    /// 0142); none once the Run's end was written.
    sealing: Option<RunState>,
    /// Settings and Secret resolver for object-storage Checkpoints (`s3://`,
    /// `gs://`, `az://`, issue 3472).
    object_storage: Option<(Arc<Resolved>, RunSecrets)>,
}

/// An object upload keeps its staging guard through the last read. The
/// governor, writer and driver all use the path owned by that guard.
enum CheckpointDestination {
    Local(PathBuf),
    ObjectStore {
        target: crate::checkpoint_storage::ObjectLocation,
        driver: Box<crate::checkpoint_storage::Driver>,
        staged: StagedCheckpointFile,
    },
}

impl CheckpointDestination {
    fn path(&self) -> &Path {
        match self {
            Self::Local(path) => path,
            Self::ObjectStore { staged, .. } => staged.path(),
        }
    }

    async fn remove_staging(self, blocking: &crate::tasks::BlockingThreads) {
        match self {
            Self::Local(_) => {}
            Self::ObjectStore { staged, .. } => staged.remove(blocking).await,
        }
    }
}

impl Taking {
    fn store_error(&self, error: &crate::checkpoint_storage::StoreError) -> RunError {
        RunError::WriteFailed {
            run_id: self.run_id.clone(),
            message: error.to_string(),
            folder: self.folder.clone(),
            reason: error.write_reason(),
            os_code: None,
        }
    }

    /// Resolve credentials before announcing a Checkpoint or writing any bytes.
    async fn prepare_destination(&self) -> Result<CheckpointDestination, RunError> {
        use crate::checkpoint_storage::{Driver, Location};

        let location = match self.destination.to_str() {
            Some(raw) => Location::parse(raw).map_err(|error| self.store_error(&error.into()))?,
            None => Location::Local(self.destination.clone()),
        };
        let target = match location {
            Location::Local(path) => return Ok(CheckpointDestination::Local(path)),
            Location::Object(target) => target,
        };
        let Some((settings, secrets)) = &self.object_storage else {
            return Err(RunError::WriteFailed {
                run_id: self.run_id.clone(),
                message: "object-storage Checkpoints require a live Run's settings and Secrets"
                    .to_owned(),
                folder: self.folder.clone(),
                reason: "invalid_input",
                os_code: None,
            });
        };
        let driver = Driver::from_settings(
            target.scheme,
            settings,
            secrets,
            Some(&self.run_id),
            self.clock,
            self.tasks.blocking_threads(),
        )
        .await
        .map_err(|error| self.store_error(&error))?;
        let path = self
            .folder
            .join(format!(".upload-checkpoint-{}.sqlite", self.nonce));
        Ok(CheckpointDestination::ObjectStore {
            target,
            driver: Box::new(driver),
            staged: StagedCheckpointFile::new(path),
        })
    }

    /// Refuse a critical filesystem first (ADR 0122), then announce a live
    /// Checkpoint and seal any open Run-state batch before copying it (ADR 0142).
    async fn begin_copy(&self, live_epoch: Option<u64>, path: &Path) -> Result<(), RunError> {
        let (governor, check_path) = (self.governor.clone(), path.to_owned());
        let critical = self
            .tasks
            .blocking(move || governor.storage_at(&check_path))
            .await
            .is_some_and(|filesystem| filesystem.is_critical());
        if critical {
            return Err(RunError::WriteFailed {
                run_id: self.run_id.clone(),
                message: format!(
                    "the filesystem of `{}` is at the critical storage level",
                    path.display()
                ),
                folder: crate::durable::parent_folder(path).to_path_buf(),
                reason: "storage_full",
                os_code: None,
            });
        }
        if let Some(run_epoch) = live_epoch {
            let checkpointing = RunCheckpointing {
                run_id: self.run_id.clone(),
                run_epoch,
            };
            self.events
                .publish(
                    &RUN_CHECKPOINTING,
                    Some(self.run_id.as_str()),
                    &checkpointing,
                )
                .await;
        }
        if let Some(state) = &self.sealing {
            state.seal().await.map_err(|error| {
                RunError::of_write(&self.run_id, &self.folder, WriteError::Source(error))
            })?;
        }
        Ok(())
    }

    async fn take(self, live_epoch: Option<u64>) -> Result<Checkpoint, RunError> {
        let destination = self.prepare_destination().await?;
        let blocking = self.tasks.blocking_threads();
        if let Err(error) = self.begin_copy(live_epoch, destination.path()).await {
            destination.remove_staging(&blocking).await;
            return Err(error);
        }

        // A blocking copy can outlive its waiter. Its guard travels with the
        // write and comes back only with a complete file.
        let (folder, vfs, nonce) = (self.folder.clone(), self.vfs.clone(), self.nonce);
        let written = self
            .tasks
            .blocking(move || {
                let _lock = match live_epoch {
                    Some(_) => None,
                    None => match take_lock(&folder) {
                        Ok(lock) => Some(lock),
                        Err(LockError::Held) => return Ok(None),
                        Err(LockError::Io(error)) => {
                            return Err(WriteError::Source(RunStateError::Sqlite {
                                path: folder,
                                message: error,
                            }));
                        }
                    },
                };
                let run_file = folder.join(RUN_FILE);
                let written = if live_epoch.is_some() {
                    checkpoint::write_live(&run_file, vfs.as_deref(), destination.path(), nonce)
                } else {
                    checkpoint::write(&run_file, vfs.as_deref(), destination.path(), nonce)
                };
                written.map(|written| Some((written, destination)))
            })
            .await
            .map_err(|error| RunError::of_write(&self.run_id, &self.folder, error))?;
        let Some((written, destination)) = written else {
            return Err(RunError::Busy {
                run_id: self.run_id,
                folder: self.folder,
            });
        };
        let result = self.finish(written, &destination).await;
        destination.remove_staging(&blocking).await;
        result
    }

    async fn finish(
        self,
        written: checkpoint::Written,
        destination: &CheckpointDestination,
    ) -> Result<Checkpoint, RunError> {
        let reported_location = match destination {
            CheckpointDestination::Local(path) => path.display().to_string(),
            CheckpointDestination::ObjectStore {
                target,
                driver,
                staged,
            } => {
                driver
                    .upload(staged.path(), target)
                    .await
                    .map_err(|error| self.store_error(&error))?;
                target.raw.clone()
            }
        };
        Ok(Checkpoint {
            run_id: self.run_id,
            location: reported_location,
            size: written.size,
            digest: written.digest,
            run_epoch: written.run_epoch,
            journal_position: written.journal_position,
            time: self.clock.point_in_time(),
        })
    }
}

/// Journals in a Run's run state, under `epoch`, what a charge took from
/// each Slice and what it counted, and that the Run is *uncapped* once it
/// is: what each Run's charging journals with (ADR 0145).
fn journal(
    connection: &rusqlite::Connection,
    epoch: u64,
    journaled: &Charged,
    uncapped: bool,
) -> rusqlite::Result<()> {
    slices::journal(connection, epoch, &journaled.used, uncapped)?;
    for counted in &journaled.counted {
        report::count(
            connection,
            &counted.usage_kind,
            counted.currency.as_deref(),
            counted.delta,
        )?;
        if let Some(part) = &counted.part {
            report::count_part(connection, &counted.usage_kind, part, counted.delta)?;
        }
    }
    Ok(())
}

/// Records the certificate exceptions `run` used in the Audit log, once as
/// it ends, by host and kind with the key each presented (ADR 0042):
/// nothing when it reached no host through one. A failure to record is
/// logged, and the Run ends all the same.
async fn exceptions_used(run: &LiveRun, clock: Clock) {
    let used = run.shared.keys.secrets().exception_hosts().used().await;
    if used.is_empty() {
        return;
    }
    let hosts: Vec<Value> = used
        .into_iter()
        .map(|(host, key, kind)| {
            json!({ "host": host, "kind": kind.as_str(), "spki_sha256": key.to_string() })
        })
        .collect();
    let origin = Origin {
        actor: Actor::Engine,
        surface: None,
        layer: None,
        run_id: Some(run.identity.id().clone()),
    };
    let recorded = run
        .engine
        .audit()
        .record(
            &origin,
            &CERTIFICATE_EXCEPTIONS_USED,
            json!({ "hosts": hosts }),
            clock.timestamp(),
        )
        .await;
    if let Err(error) = recorded {
        tracing::warn!(run_id = %run.identity.id(), %error, "the Audit log cannot record the certificate exceptions the Run used");
    }
}

/// Where a stopping Run's Checkpoint goes, and what writes it.
struct CheckpointTo {
    destination: PathBuf,
    vfs: Option<String>,
    nonce: u64,
    events: Events,
    governor: Governor,
    object_storage: Option<(Arc<Resolved>, RunSecrets)>,
}

/// What a stop of the Run `run_id` in `folder` that its run file could not
/// record answers its waiting call with (ADR 0122): its folder's filesystem
/// as `governor` reads it now, under `writer`'s blocking work, or a full one
/// when it cannot be read.
async fn unrecorded(
    run_id: RunId,
    folder: PathBuf,
    governor: &Governor,
    writer: &TaskOwner,
) -> Box<StorageExhausted> {
    let (governor, probed) = (governor.clone(), folder.clone());
    let filesystem = writer
        .blocking(move || governor.storage_at(&probed))
        .await
        .unwrap_or_else(|| Filesystem {
            folders: vec![folder.clone()],
            level: StorageLevel::Critical,
            free: 0,
            free_inodes: None,
            limit: None,
        });
    Box::new(StorageExhausted {
        run_id,
        folder,
        filesystem,
    })
}

/// Where a Run's end is recorded beside its run file: its Run index row,
/// its axes on the event stream, its Notification (ADR 0027 and 0122), and
/// the registry.
struct Recording {
    index: RunIndex,
    row: RunIndexRow,
    events: Events,
    registry: mpsc::WeakSender<Command>,
    engine: EngineContext,
    product: Product,
    epoch: u64,
    clock: Clock,
}

impl Recording {
    /// Ends `closing`'s Run, then records its end; a stop its run file could
    /// not record goes to the registry alone, its Run index row left as it
    /// was, as after a crash (ADR 0122). Recorded stops deliver ADR 0027's
    /// `run_stopped` / `run_incomplete` Notifications through the Run-end
    /// observers and delivery ledger inside `closing.end()`; only an
    /// unrecorded critical storage stop (where observers did not run)
    /// dispatches `storage_critical_stop_notification` directly.
    async fn end(self, closing: Closing) {
        let run_id = closing.run.identity.id().clone();
        let ended = Box::pin(closing.end()).await;
        if let Ended::Unrecorded(exhausted, _) = &ended {
            let folder = exhausted.folder.display().to_string();
            let notification = crate::notification::storage_critical_stop_notification(
                &run_id,
                self.epoch,
                self.product,
                Some(folder.as_str()),
                self.clock.point_in_time(),
            );
            self.engine.dispatch_notification(notification).await;
        }
        let Some(report) = ended.report() else {
            if matches!(ended, Ended::Interrupted(_)) {
                let row = RunIndexRow {
                    owner: None,
                    ..self.row
                };
                if let Err(error) = self.index.write(row).await {
                    tracing::warn!(%error, "the Run index row was not updated; `runs reindex` restores it");
                }
            }
            if let Some(registry) = self.registry.upgrade() {
                let _ = registry.send(Command::Ended(run_id, Box::new(ended))).await;
            }
            return;
        };
        let row = RunIndexRow {
            lifecycle: report.lifecycle,
            verdict: Some(report.verdict.clone()),
            completeness: Some(report.completeness),
            ended_at: Some(report.ended_at),
            owner: None,
            stop_reason: report.stop_reason.clone(),
            replayed: report.replayed(),
            ..self.row
        };
        if let Err(error) = self.index.write(row).await {
            tracing::warn!(%error, "the Run index row was not written; `runs reindex` restores it");
        }
        self.events
            .publish_axes(RunAxes {
                run_id: run_id.clone(),
                lifecycle: report.lifecycle,
                verdict: Some(report.verdict.clone()),
                completeness: Some(report.completeness),
            })
            .await;
        if let Some(registry) = self.registry.upgrade() {
            let _ = registry.send(Command::Ended(run_id, Box::new(ended))).await;
        }
    }
}

/// The settings `run`'s report keeps, explained. The host's default of
/// `run_state.key_reference` shows only once the Run holds its data key,
/// when the host has answered it; before, the catalog's shows, since
/// asking for it here would open the OS keychain (issue 2204).
fn kept_settings(run: &LiveRun) -> Option<Vec<ExplainedSetting>> {
    let mut settings = run
        .identity
        .settings()?
        .resolved()
        .explain(&[], Vec::new())
        .settings;
    if run.shared.keys.holds_key()
        && let Some(known) = run.engine.settings().known_host_defaults()
        && let Some(default) = settings.iter_mut().find(|explained| {
            explained.key == RUN_STATE_KEY_REFERENCE.name
                && explained.layer == SettingsLayer::Default
        })
    {
        default.value = known.of(&RUN_STATE_KEY_REFERENCE);
    }
    Some(settings)
}

/// A Run on its way to its end.
struct Closing {
    run: LiveRun,
    kind: RunKind,
    tags: Tags,
    writer: Arc<TaskOwner>,
    lock: Arc<File>,
    started_at: SystemTime,
    policy_version: Option<String>,
    weakened: Vec<WeakenedSetting>,
    clock: Clock,
    end: End,
    /// The Lifecycle the Run's table gave its end.
    lifecycle: Lifecycle,
    /// A stop's Checkpoint, written once its end is.
    checkpoint_to: Option<CheckpointTo>,
    /// The last Checkpoint written before.
    last_checkpoint: Option<Checkpoint>,
    /// What the composition's areas add to its report.
    parts: Vec<Arc<dyn ReportPart>>,
    /// What reads the filesystem of a stop its run file could not record.
    governor: Governor,
    /// Observers notified once the Run's end is recorded, while its run state
    /// is still open (ADR 0027).
    run_end_observers: Vec<RunEndObserver>,
    /// Shared engine context handed to `run_end_observers`.
    engine: EngineContext,
    /// Product running this engine.
    product: Product,
    /// The engine's metrics, for counting a writer panic that happens during
    /// the Run's end.
    metrics: Metrics,
    /// Whether this Run's panic was already counted on `metrics`.
    panic_counted: bool,
    /// Concurrent raw ending entries arriving after the Run's end was decided,
    /// drained before the Run trace writer stops (ADR 0099, issue 3183).
    raw_endings: mpsc::Receiver<ClosingEnding>,
}

/// The `engine_panicked` error that fails a Run whose own task panicked
/// (ADR 0148): names the Run and the crash report, never the panic's own text.
fn run_panicked_error(run_id: &RunId, crash_report: Option<String>) -> EndingError {
    let details = EnginePanickedDetails {
        ended: PanicEnded::Run,
        id: Some(run_id.to_string()),
        crash_report,
    };
    let Value::Object(details) =
        serde_json::to_value(details).expect("invariant: `EnginePanickedDetails` serializes")
    else {
        unreachable!("invariant: `EnginePanickedDetails` serializes as a JSON object");
    };
    EndingError {
        code: ENGINE_PANICKED.name.to_owned(),
        message: format!(
            "The engine hit a bug in Goodfetch while it served the Run `{run_id}`, which ended the Run; resume it with its Run ID"
        ),
        details,
    }
}

/// Finishes teardown for a Run whose run-file writer panicked: counts the
/// panic once if not yet counted, stops the trace and writer owners, drops
/// its lock, and leaves the Run interrupted (ADR 0148).
async fn finish_writer_panicked(
    run_id: RunId,
    state: RunState,
    writer: Arc<TaskOwner>,
    trace_owner: &TaskOwner,
    lock: Arc<File>,
    metrics: &Metrics,
    panic_counted: bool,
) -> Ended {
    if !panic_counted {
        metrics.panicked(PanicEnded::Run);
    }
    drop(state);
    trace_owner.stop().await;
    writer.stop().await;
    drop(lock);
    Ended::Interrupted(run_id)
}

/// Finishes teardown for a Run whose end could not be masked because the
/// engine's masks were interrupted by an earlier panic (ADR 0148): stops the
/// trace and writer cleanly, drops the lock, and leaves the Run interrupted
/// without counting a separate Run panic.
async fn finish_masks_interrupted(
    run_id: RunId,
    state: RunState,
    writer: Arc<TaskOwner>,
    trace_owner: &TaskOwner,
    lock: Arc<File>,
) -> Ended {
    drop(state);
    trace_owner.stop().await;
    writer.stop().await;
    drop(lock);
    Ended::Interrupted(run_id)
}

impl Closing {
    /// Stops the Run's tasks, judges each declared Effect's body still
    /// running as cut short, gives back its Slices, writes its end into
    /// run state with its report, assembled there (ADR 0102), as its
    /// writer's last write, a stop's Checkpoint after it, waits for its
    /// writer and frees its lock. An end whose commit meets a full disk or
    /// an I/O error is unrecorded (ADR 0122); one whose run-file writer
    /// panicked leaves the Run interrupted (ADR 0148).
    ///
    /// The end waits for the Run's tasks and for the writes queued before
    /// its record, never for the handles on the Run left anywhere else: its
    /// record closes the writer, which then refuses each of their later
    /// writes as `Closed`, so none can keep the Run from ending or reach
    /// the run file after its end (#1763, #1736).
    async fn end(self) -> Ended {
        let trace_owner = Arc::clone(&self.run.trace_owner);
        if let End::Stopped(reason) = &self.end {
            // Kept, unless one was asked before, as what a call in flight
            // reads once the Run's tasks are cancelled (ADR 0113), waking
            // nothing that waits for a safe point: the Run ends now.
            self.run.shared.stop.at_once(reason.clone());
        }
        self.run.owner.stop().await;
        // Release any Politeness waiters and Delegations (such as proxy limits
        // on Collie Runs without an Admission) once all Run tasks—including
        // spawned `ProxyPermit::drop` give-backs—have finished (ADR 0142).
        self.run
            .shared
            .politeness
            .stop_waiting(self.clock.wall())
            .await;
        if matches!(self.end, End::WriterPanicked) || self.writer.has_panicked() {
            tracing::warn!(
                run_id = %self.run.identity.id(),
                "the Run's run-file writer panicked; its end cannot be written and it is left interrupted"
            );
            let _ = self.run.shared.charging.give_back(&self.writer).await;
            let (run_id, state) = (self.run.identity.id().clone(), self.run.state.clone());
            drop(self.run);
            return finish_writer_panicked(
                run_id,
                state,
                self.writer,
                &trace_owner,
                self.lock,
                &self.metrics,
                self.panic_counted,
            )
            .await;
        }
        if self
            .run
            .shared
            .keys
            .secrets()
            .mask()
            .masks()
            .is_interrupted()
        {
            tracing::warn!(
                run_id = %self.run.identity.id(),
                "the engine's masks were interrupted; the Run's end cannot be masked and it is left interrupted"
            );
            let _ = self.run.shared.charging.give_back(&self.writer).await;
            let (run_id, state) = (self.run.identity.id().clone(), self.run.state.clone());
            drop(self.run);
            return finish_masks_interrupted(run_id, state, self.writer, &trace_owner, self.lock)
                .await;
        }
        Box::pin(self.record_and_finish()).await
    }

    async fn build_end_facts(&mut self, no_trace: Option<run_trace::TraceStopped>) -> EndFacts {
        // Each declared Effect's body still running is cut short now, its
        // judgement in the report (ADR 0106).
        self.run
            .shared
            .send_window
            .settle(Some(self.clock.now()))
            .await;
        let end = std::mem::replace(&mut self.end, End::WriterPanicked);
        let (stop_reason, error, finished) = match end {
            End::Finished(reasons) => (None, None, reasons),
            End::Failed(error) => (None, Some(error), Vec::new()),
            End::Stopped(reason) => (Some(reason), None, Vec::new()),
            End::WriterPanicked => unreachable!("invariant: handled in `end`"),
        };
        let limits = self.run.shared.charging.give_back(&self.writer).await;
        exceptions_used(&self.run, self.clock).await;
        EndFacts {
            run_id: self.run.identity.id().clone(),
            kind: self.kind,
            lifecycle: self.lifecycle,
            stop_reason,
            started_at: self.started_at,
            ended_at: self.clock.point_in_time(),
            policy_version: self.policy_version.take(),
            weakened: std::mem::take(&mut self.weakened),
            settings: kept_settings(&self.run),
            checkpoint: None,
            limits,
            error,
            finished,
            no_trace,
            cache_mode: replay_cache_mode(&self.run.identity),
        }
    }

    /// Settles effects, gives back charging, writes the Run's end and report,
    /// notifies observers, takes any stop Checkpoint, drains the Run trace,
    /// and releases the lock.
    async fn record_and_finish(mut self) -> Ended {
        let trace_owner = Arc::clone(&self.run.trace_owner);
        let trace = self.run.shared.trace.clone();
        let (run_id, folder) = (
            self.run.identity.id().clone(),
            self.run.identity.folder().to_owned(),
        );
        let (end_snapshot, finalize_error) = trace.finalize_for_end_with_partial().await;
        if let Some(error) = finalize_error {
            tracing::warn!(%error, %run_id, "the Run trace failed during end finalization and stopped with write_failed");
        }
        let redaction_enabled = trace.redaction() == crate::mask::Redaction::On;
        let mask_folder = folder.clone();
        let mask_entries = self
            .writer
            .blocking(move || run_trace::collect_mask_map_entries(&mask_folder, redaction_enabled))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, %run_id, "could not hash Run trace files for trace_mask_map");
                Vec::new()
            });
        let no_trace = trace.stopped_info_snapshot();
        let trace_end = TraceEndIndex {
            segments: end_snapshot.segments,
            gaps: end_snapshot.gaps,
            cap_mutated: end_snapshot.cap_mutated,
            keep: trace.keep(),
            no_trace: no_trace
                .as_ref()
                .map(run_trace::TraceStopped::to_no_trace_mark),
            had_takeover: trace.had_takeover(),
            had_effect: trace.had_effect(),
            redaction_enabled,
            mask_entries,
        };
        let facts = self.build_end_facts(no_trace).await;
        let state = self.run.state.clone();
        let rolled_back = state.rolled_back();
        // Keep the Run's resolved settings, Secrets (and its Mask), and SDK
        // handlers alive through report masking and run-end observers (ADR 0027).
        let run_settings = self.run.identity.settings().map(|s| s.resolved().clone());
        let secrets = self.run.shared.keys.secrets().clone();
        let sdk_handlers = self.run.shared.plugins.sdk_handlers().cloned();
        let mask = secrets.mask().clone();
        drop(self.run);
        let Some(unwritten) =
            report::masked_if_live(report::unwritten(&facts, &self.parts), mask.masks())
        else {
            tracing::warn!(
                run_id = %run_id,
                "the engine's masks were interrupted while recording the Run's end; it is left interrupted"
            );
            return finish_masks_interrupted(run_id, state, self.writer, &trace_owner, self.lock)
                .await;
        };
        let ended = write_end_and_notify(
            &state,
            facts,
            trace_end,
            self.parts,
            mask,
            (!rolled_back.is_empty()).then_some(rolled_back),
            &self.run_end_observers,
            RunEndNotificationInputs {
                trace: &trace,
                folder: &folder,
                writer: &self.writer,
                engine: &self.engine,
                product: self.product,
                tags: &self.tags,
                settings: run_settings.as_ref(),
                secrets: &secrets,
                sdk_handlers: sdk_handlers.as_ref(),
            },
            &run_id,
        )
        .await;
        Box::pin(finish_written_end(WrittenEndArgs {
            ended,
            unwritten,
            rolled_back,
            run_id,
            folder,
            state,
            trace,
            trace_owner,
            last_checkpoint: self.last_checkpoint,
            checkpoint_to: self.checkpoint_to,
            clock: self.clock,
            governor: self.governor,
            raw_endings: self.raw_endings,
            writer: self.writer,
            lock: self.lock,
            metrics: self.metrics,
            panic_counted: self.panic_counted,
        }))
        .await
    }
}

struct WrittenEndArgs {
    ended: WriteEnd,
    unwritten: RunReport,
    rolled_back: goodfetch_protocol::run::RedoneReport,
    run_id: RunId,
    folder: PathBuf,
    state: RunState,
    trace: RunTrace,
    trace_owner: Arc<TaskOwner>,
    last_checkpoint: Option<Checkpoint>,
    checkpoint_to: Option<CheckpointTo>,
    clock: Clock,
    governor: Governor,
    raw_endings: mpsc::Receiver<ClosingEnding>,
    writer: Arc<TaskOwner>,
    lock: Arc<File>,
    metrics: Metrics,
    panic_counted: bool,
}

async fn finish_written_end(args: WrittenEndArgs) -> Ended {
    let WrittenEndArgs {
        ended,
        unwritten,
        rolled_back,
        run_id,
        folder,
        state,
        trace,
        trace_owner,
        last_checkpoint,
        checkpoint_to,
        clock,
        governor,
        raw_endings,
        writer,
        lock,
        metrics,
        panic_counted,
    } = args;
    let written = matches!(ended, WriteEnd::Written(_, _));
    // A report its run file holds, or the unwritten one, the only one there is.
    let (mut report, prune_trace, kept): (_, bool, fn(Box<RunReport>) -> Ended) = match ended {
        WriteEnd::Written(report, prune_trace) => (report, prune_trace, Ended::Report),
        WriteEnd::MasksInterrupted => {
            tracing::warn!(run_id = %run_id, "the engine's masks were interrupted while writing the Run's end; it is left interrupted");
            return finish_masks_interrupted(run_id, state, writer, &trace_owner, lock).await;
        }
        WriteEnd::Failed(error) if writer.has_panicked() => {
            tracing::warn!(%error, run_id = %run_id, "the Run's run-file writer panicked while recording its end; it is left interrupted");
            return finish_writer_panicked(
                run_id,
                state,
                writer,
                &trace_owner,
                lock,
                &metrics,
                panic_counted,
            )
            .await;
        }
        WriteEnd::Failed(RunStateError::Storage { message, .. }) => {
            tracing::warn!(%message, run_id = %run_id, "the Run's stop was not recorded: its run file met a full disk or an I/O error, and it is left interrupted");
            drop(state);
            let exhausted = unrecorded(run_id, folder, &governor, &writer).await;
            finish_trace_and_unlock(raw_endings, &trace, &trace_owner, None, &writer, lock).await;
            return Ended::Unrecorded(exhausted, rolled_back);
        }
        WriteEnd::Failed(error) => {
            tracing::warn!(%error, "the Run's end was not written to its run state");
            (Box::new(unwritten), false, Ended::Unwritten)
        }
    };
    report.checkpoint = last_checkpoint;
    let prune_folder = prune_trace.then(|| folder.clone());
    if let Some(to) = checkpoint_to
        && written
    {
        take_closing_checkpoint(
            &mut report,
            run_id,
            folder,
            to,
            clock,
            &writer,
            state.epoch(),
        )
        .await;
    }
    drop(state);
    finish_trace_and_unlock(
        raw_endings,
        &trace,
        &trace_owner,
        prune_folder,
        &writer,
        lock,
    )
    .await;
    kept(report)
}

async fn finish_trace_and_unlock(
    raw_endings: mpsc::Receiver<ClosingEnding>,
    trace: &RunTrace,
    trace_owner: &TaskOwner,
    prune_folder: Option<PathBuf>,
    writer: &TaskOwner,
    lock: Arc<File>,
) {
    finish_trace(raw_endings, trace, trace_owner).await;
    if let Some(folder) = prune_folder {
        let result = writer
            .blocking(move || run_trace::prune_unretained_trace(&folder))
            .await;
        if let Err(error) = result {
            tracing::warn!(%error, "unretained Run trace segments could not be pruned");
        }
    }
    writer.wait().await;
    drop(lock);
}

/// Drains late-arriving concurrent raw ending entries into the Run trace before
/// stopping the trace writer (ADR 0099, issue 3183).
async fn finish_trace(
    mut raw_endings: mpsc::Receiver<ClosingEnding>,
    trace: &RunTrace,
    trace_owner: &TaskOwner,
) {
    raw_endings.close();
    let mut calls_log: Option<CallLog> = None;
    while let Ok(ending) = raw_endings.try_recv() {
        match ending {
            ClosingEnding::Line(line) => line.write(Ok(())),
            ClosingEnding::Meta(meta) => {
                if calls_log.is_none() {
                    match trace.calls().await {
                        Ok(log) => calls_log = Some(log),
                        Err(error) => tracing::warn!(
                            %error,
                            operation = meta.operation,
                            "a late raw ending call is not in the Run trace"
                        ),
                    }
                }
                if let Some(log) = &calls_log {
                    log.raw_call(meta.operation, meta.arrived_at, Ok(()));
                }
            }
        }
    }
    trace_owner.stop().await;
}

async fn take_closing_checkpoint(
    report: &mut RunReport,
    run_id: RunId,
    folder: PathBuf,
    to: CheckpointTo,
    clock: Clock,
    writer: &Arc<TaskOwner>,
    epoch: u64,
) {
    let taking = Taking {
        run_id,
        destination: to.destination,
        vfs: to.vfs,
        nonce: to.nonce,
        clock,
        events: to.events,
        tasks: Arc::clone(writer),
        folder,
        governor: to.governor,
        sealing: None,
        object_storage: to.object_storage,
    };
    match taking.take(Some(epoch)).await {
        Ok(checkpoint) => report.checkpoint = Some(checkpoint),
        Err(error) => {
            tracing::warn!(%error, "the stopping Run's Checkpoint was not written; its run file resumes it");
        }
    }
}

enum WriteEnd {
    Written(Box<RunReport>, bool),
    MasksInterrupted,
    Failed(RunStateError),
}

pub(super) struct TraceEndIndex {
    pub(super) segments: Vec<run_trace::SegmentMeta>,
    pub(super) gaps: Vec<TraceGap>,
    pub(super) cap_mutated: bool,
    pub(super) keep: TraceKeep,
    pub(super) no_trace: Option<NoTraceMark>,
    pub(super) had_takeover: bool,
    pub(super) had_effect: bool,
    pub(super) redaction_enabled: bool,
    pub(super) mask_entries: Vec<run_trace::TraceMaskEntry>,
}

struct RunEndNotificationInputs<'a> {
    trace: &'a RunTrace,
    folder: &'a Path,
    writer: &'a TaskOwner,
    engine: &'a EngineContext,
    product: Product,
    tags: &'a Tags,
    settings: Option<&'a Resolved>,
    secrets: &'a RunSecrets,
    sdk_handlers: Option<&'a SdkHandlers>,
}

/// Evaluates `trace.keep` retention against the assembled Run report and
/// commits `trace_segments`, `trace_gaps`, `trace_mask_map`, and `trace_meta`
/// inside the Run's end transaction. Returns whether unretained diagnostic
/// segments must be pruned from disk once the trace actor stops.
pub(super) fn commit_run_end_trace_index(
    connection: &Connection,
    report: &RunReport,
    trace_end: &TraceEndIndex,
) -> rusqlite::Result<bool> {
    let prior_meta = run_trace::index::read_meta(connection)?;
    let had_takeover =
        trace_end.had_takeover || prior_meta.as_ref().is_some_and(|meta| meta.had_takeover);
    let had_effect = trace_end.had_effect
        || prior_meta.as_ref().is_some_and(|meta| meta.had_effect)
        || run_trace::index::has_effect_journal_rows(connection)?;
    let redaction_enabled = trace_end.redaction_enabled
        && prior_meta
            .as_ref()
            .is_none_or(|meta| meta.redaction_enabled);
    let should_retain = match trace_end.keep {
        TraceKeep::Always => true,
        TraceKeep::Never => false,
        TraceKeep::WhenNeeded => {
            report.lifecycle != Lifecycle::Finished
                || report.verdict != Verdict::Verified
                || had_takeover
                || had_effect
        }
    };
    let mut persisted_mask_entries: Vec<run_trace::TraceMaskEntry> = trace_end
        .mask_entries
        .iter()
        .filter(|entry| should_retain || run_trace::parse_segment_id(&entry.path).is_none())
        .cloned()
        .collect();
    if !redaction_enabled {
        for entry in &mut persisted_mask_entries {
            entry.masking_status = goodfetch_protocol::run_trace::TraceMaskingStatus::UnmaskedRaw;
            entry.scope = run_trace::archive::MASK_SCOPE_UNMASKED.to_owned();
        }
    }
    let mask_map_digest = redaction_enabled
        .then(|| run_trace::archive::mapping_digest_for_entries(&persisted_mask_entries));
    let meta_no_trace = trace_end
        .no_trace
        .clone()
        .or_else(|| {
            prior_meta
                .as_ref()
                .and_then(|meta| meta.no_trace.as_ref())
                .filter(|mark| matches!(mark.reason.as_str(), "storage_critical" | "write_failed"))
                .cloned()
        })
        .or_else(|| {
            (!should_retain).then(|| NoTraceMark {
                mark: "no_trace".to_owned(),
                reason: "not_needed".to_owned(),
                folder: None,
                stopped_at: None,
            })
        });
    let meta = run_trace::TraceMetaRecord {
        keep: trace_end.keep,
        no_trace: meta_no_trace,
        had_takeover,
        had_effect,
        retained: should_retain,
        redaction_enabled,
        mask_map_digest,
    };
    if should_retain {
        let mut merged_gaps = run_trace::index::read_gaps(connection)?;
        merged_gaps.extend(trace_end.gaps.iter().cloned());
        let merged_gaps = run_trace::normalize_gaps(merged_gaps);
        run_trace::index::write_run_end_index(
            connection,
            &trace_end.segments,
            &merged_gaps,
            &meta,
            &persisted_mask_entries,
            trace_end.cap_mutated,
        )?;
    } else {
        run_trace::index::write_run_end_index(
            connection,
            &[],
            &[],
            &meta,
            &persisted_mask_entries,
            true,
        )?;
    }
    Ok(!should_retain && trace_end.keep == TraceKeep::WhenNeeded)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper splitting `end()` so run-end observation stays readable"
)]
async fn write_end_and_notify(
    state: &RunState,
    facts: EndFacts,
    trace_end: TraceEndIndex,
    parts: Vec<Arc<dyn ReportPart>>,
    mask: crate::mask::Mask,
    pending_redone: Option<goodfetch_protocol::run::RedoneReport>,
    observers: &[RunEndObserver],
    inputs: RunEndNotificationInputs<'_>,
    run_id: &RunId,
) -> WriteEnd {
    let check = RunEndCheck {
        engine: inputs.engine,
        product: inputs.product,
        tags: inputs.tags,
        lifecycle: facts.lifecycle,
        settings: inputs.settings,
    };
    let mut active_observers = Vec::new();
    for observer in observers {
        if observer.has_work(&check).await {
            active_observers.push(observer);
        }
    }
    let commit = move |connection: &rusqlite::Connection| {
        let assembled = report::assemble(connection, &facts, &parts)?;
        let Some(report) = report::masked_if_live(assembled, mask.masks()) else {
            return Ok(None);
        };
        write_end(connection, &report)?;
        let prune_diagnostic_trace = commit_run_end_trace_index(connection, &report, &trace_end)?;
        if let Some(pending) = pending_redone {
            crate::run_warnings::add_redone(connection, pending)?;
        }
        Ok(Some((report, prune_diagnostic_trace)))
    };
    let result = if active_observers.is_empty() {
        state.write_last(commit).await
    } else {
        state.write(commit).await
    };
    let written = match result {
        Ok(Some((report, prune_trace))) => WriteEnd::Written(Box::new(report), prune_trace),
        Ok(None) => return WriteEnd::MasksInterrupted,
        Err(error) => WriteEnd::Failed(error),
    };
    if active_observers.is_empty() {
        return written;
    }
    if let WriteEnd::Written(ref report, prune_trace) = written {
        let context = RunEndedContext {
            report,
            state,
            trace: inputs.trace,
            engine: inputs.engine,
            product: inputs.product,
            tags: inputs.tags,
            settings: inputs.settings,
            secrets: inputs.secrets,
            sdk_handlers: inputs.sdk_handlers,
        };
        for observer in active_observers {
            observer.on_run_end(&context).await;
        }
        let _ = inputs.trace.flush_segments_snapshot().await;
        let folder = inputs.folder.to_owned();
        let redaction_enabled = inputs.trace.redaction() == crate::mask::Redaction::On;
        let trace_keep = inputs.trace.keep();
        let updated_entries = inputs
            .writer
            .blocking(move || run_trace::collect_mask_map_entries(&folder, redaction_enabled))
            .await
            .ok();
        let final_commit = move |connection: &rusqlite::Connection| {
            if let Some(entries) = updated_entries {
                let prior = run_trace::index::read_meta(connection)?;
                let effective_redaction =
                    redaction_enabled && prior.as_ref().is_none_or(|meta| meta.redaction_enabled);
                let should_retain = !prune_trace && trace_keep != TraceKeep::Never;
                let mut persisted: Vec<run_trace::TraceMaskEntry> = entries
                    .into_iter()
                    .filter(|entry| {
                        should_retain || run_trace::parse_segment_id(&entry.path).is_none()
                    })
                    .collect();
                if !effective_redaction {
                    for entry in &mut persisted {
                        entry.masking_status =
                            goodfetch_protocol::run_trace::TraceMaskingStatus::UnmaskedRaw;
                        entry.scope = run_trace::archive::MASK_SCOPE_UNMASKED.to_owned();
                    }
                }
                let digest = effective_redaction
                    .then(|| run_trace::archive::mapping_digest_for_entries(&persisted));
                run_trace::index::replace_mask_map(connection, &persisted, digest.as_deref())?;
            }
            Ok(())
        };
        if let Err(error) = state.write_last(final_commit).await {
            tracing::warn!(%error, run_id = %run_id, "the Run's state writer did not close cleanly after run-end observers");
        }
        return written;
    }
    if let Err(error) = state.write_last(|_| Ok(())).await {
        tracing::warn!(%error, run_id = %run_id, "the Run's state writer did not close cleanly after run-end observers");
    }
    written
}
mod beside;
mod clean_up;
mod discard;
mod edit;
mod end;
mod ended;
mod folder;
#[cfg(any(test, fuzzing))]
mod import;
mod keys;
pub mod lifecycle;
mod list;
mod opening;
pub mod outcome;
mod plugin_secret;
mod progress;
mod reader;
mod reindex;
mod report;
mod send_window;
mod slices;
mod takeover;
mod writer;

/// Stops the Run of `identity` at its next safe point through `stop`, as
/// at `critical`, once `failures` reports a write of one of its essential
/// files that met a full disk or an I/O error, naming `folder` (ADR 0122):
/// a watch of the Runs' registry's, the one setter of the stop signal here
/// (ADR 0145's note of 2026-11-10).
fn stop_on_failures(
    identity: &RunIdentity,
    stop: &StopAsker,
    essential_write_failed: &Arc<watch::Sender<Option<StopReason>>>,
    mut failures: watch::Receiver<Option<String>>,
    folder: Option<&Path>,
) {
    let folder = folder.map(|folder| folder.display().to_string());
    let (stop, essential_write_failed, cancelled) = (
        stop.clone(),
        Arc::clone(essential_write_failed),
        identity.owner().child_token(),
    );
    let watch = async move {
        tokio::select! {
            () = cancelled.cancelled() => {}
            failed = failures.wait_for(Option::is_some) => if failed.is_ok() {
                let reason = StopReason::Resources {
                    resource: goodfetch_protocol::run::Resource::Storage,
                    folder,
                };
                record_essential_write_failed(&essential_write_failed, reason.clone());
                stop.at_safe_point(reason);
            },
        }
    };
    identity
        .owner()
        .spawn(watch.instrument(identity.span().clone()));
}

/// What a Run's charging does when the Usage ledger in a folder cannot be
/// stored: it sends [`Command::StorageFailed`] to the registry's loop
/// through `registry`, while the loop runs.
fn report_storage_failed(registry: mpsc::WeakSender<Command>) -> StorageFailed {
    Box::new(move |folder| {
        let registry = registry.clone();
        Box::pin(async move {
            if let Some(commands) = registry.upgrade() {
                let _ = commands.send(Command::StorageFailed(folder)).await;
            }
        })
    })
}

/// What the Politeness of the Run of `identity` does as it opens the
/// Politeness file: [`stop_on_failures`] on the file's failures, through
/// `stop`.
fn stop_on_politeness_failures(
    identity: RunIdentity,
    stop: StopAsker,
    essential_write_failed: Arc<watch::Sender<Option<StopReason>>>,
) -> OnStorageFailures {
    Box::new(move |failures, folder| {
        stop_on_failures(&identity, &stop, &essential_write_failed, failures, folder);
    })
}

/// Watches the Politeness store's degraded status for the Run of `identity`,
/// emitting `politeness.store_degraded` on the Run's event stream and
/// recording `politeness_store_degraded` in its report warnings (ADRs 0024
/// and 0053).
fn watch_politeness_store_degraded(
    identity: RunIdentity,
    events: Events,
    warnings: ReportWarnings,
) -> OnStoreDegraded {
    Box::new(move |mut receiver: watch::Receiver<StoreDegradedStatus>| {
        let run_id = identity.id().clone();
        let events = events.clone();
        let warnings = warnings.clone();
        let cancelled = identity.owner().child_token();
        let span = identity.span().clone();
        let task = async move {
            let mut last_emitted: Option<StoreDegradedStatus> = None;
            let mut warned_degraded = false;
            let mut warned_stopped = false;
            loop {
                let current = receiver.borrow_and_update().clone();
                let should_emit = match &last_emitted {
                    None => current.degraded,
                    Some(prev) => prev != &current,
                };
                if should_emit {
                    let degraded_max_ms =
                        u64::try_from(current.degraded_max.as_millis()).unwrap_or(u64::MAX);
                    let payload = goodfetch_protocol::politeness::PolitenessStoreDegraded {
                        run_id: run_id.clone(),
                        degraded: current.degraded,
                        admission_stopped: current.admission_stopped,
                        degraded_max_ms,
                        reason: current.reason.clone(),
                    };
                    events
                        .publish(
                            &goodfetch_protocol::politeness::POLITENESS_STORE_DEGRADED_EVENT,
                            Some(run_id.as_str()),
                            &payload,
                        )
                        .await;
                    if current.degraded && !warned_degraded {
                        warned_degraded = true;
                        let _ = warnings
                            .warn(RunWarning {
                                code: goodfetch_protocol::run::warning::POLITENESS_STORE_DEGRADED.to_owned(),
                                message: "The Politeness store was unreachable, and the Run took a degraded share.".to_owned(),
                                sessions: Vec::new(),
                                folder: None,
                                path: None,
                                details: None,
                            })
                            .await;
                    }
                    if current.admission_stopped && !warned_stopped {
                        warned_stopped = true;
                        let _ = warnings
                            .warn(RunWarning {
                                code: goodfetch_protocol::run::warning::POLITENESS_STORE_DEGRADED.to_owned(),
                                message: "The Politeness store outage exceeded politeness.degraded_max; admission to shared keys stopped until reconnection.".to_owned(),
                                sessions: Vec::new(),
                                folder: None,
                                path: None,
                                details: None,
                            })
                            .await;
                    }
                    last_emitted = Some(current);
                }
                tokio::select! {
                    () = cancelled.cancelled() => break,
                    changed = receiver.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
            }
        };
        identity.owner().spawn(task.instrument(span));
    })
}

/// How a Run's `settings` write its run file: `run_state.durability`'s
/// preset as the resolver unfolded it into the `run_state.batch.*` keys,
/// with `run_state.commit_interval` at `sync: interval` (ADR 0142); `batch`
/// when it has none.
fn durability_of(settings: Option<&RunSettings>) -> Durability {
    settings.map_or_else(Durability::default, |settings| {
        Durability::from_resolved(settings.resolved())
    })
}

/// Whether the Run in `folder` that took Permits under `epoch` is gone
/// (ADRs 0041 and 0053): its writer lock free, or held while its run file
/// holds a later epoch. It blocks.
fn holder_gone(folder: &Path, epoch: u64) -> bool {
    match test_writer(folder) {
        Ok(Writer::None) => true,
        Ok(Writer::Live) => {
            crate::run_state::epoch_of(&folder.join(RUN_FILE)).is_some_and(|found| found > epoch)
        }
        Err(_) => false,
    }
}

/// Returns `Some("replay")` when the Run ran under `cache.mode: replay`
/// (ADR 0046, issue 803); `None` otherwise.
fn replay_cache_mode(identity: &RunIdentity) -> Option<String> {
    identity
        .settings()
        .and_then(|settings| {
            goodfetch_protocol::response_cache::CacheMode::parse(
                settings
                    .resolved()
                    .get(&goodfetch_protocol::response_cache::CACHE_MODE),
            )
        })
        .filter(|mode| *mode == goodfetch_protocol::response_cache::CacheMode::Replay)
        .map(|mode| mode.as_str().to_owned())
}

/// Why a Run's registered trace copy could not be produced.
#[derive(Debug, thiserror::Error)]
pub enum TraceCopyError {
    /// Storage or run-state failure while writing the copy.
    #[error(transparent)]
    Keep(#[from] KeepError),
    /// Durable capture-time masking or `run-trace` archive contract failure.
    #[error(transparent)]
    Archive(#[from] run_trace::TraceArchiveError),
}

/// Reads the resolved `trace.max_size` setting from an ended Run's stored
/// `RunReport`, if present.
fn read_report_trace_max_size(connection: &Connection) -> Option<u64> {
    let raw: Option<String> = connection
        .prepare_cached("SELECT report FROM run")
        .ok()?
        .query_row([], |row| row.get(0))
        .ok()?;
    let report: Value = serde_json::from_str(&raw?).ok()?;
    report
        .get("settings")?
        .as_array()?
        .iter()
        .find(|entry| entry.get("key").and_then(Value::as_str) == Some(TRACE_MAX_SIZE.name))
        .and_then(|entry| entry.get("value"))
        .and_then(Value::as_u64)
}

struct TraceCopyArgs<'a> {
    folder: &'a Path,
    run_id: &'a RunId,
    governor: &'a Governor,
    plan_only: bool,
    max_size: u64,
    gaps: &'a [TraceGap],
    ended: bool,
    no_trace: Option<NoTraceMark>,
    masking_state: &'a run_trace::RunTraceMaskingState,
}

/// Packages `<folder>/trace/` into a deterministic registered `run-trace` ZIP
/// stored atomically under `<folder>/trace-copies/<sha256>`, or returns
/// `Ok(None)` when no trace files exist.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the Runs TaskOwner blocking policy"
)]
fn build_trace_copy(
    args: TraceCopyArgs<'_>,
) -> Result<Option<goodfetch_protocol::run_trace::RunTrace>, TraceCopyError> {
    use std::io::Cursor;

    let TraceCopyArgs {
        folder,
        run_id,
        governor,
        plan_only,
        max_size,
        gaps,
        ended,
        no_trace,
        masking_state,
    } = args;

    // Fail closed before reading or packaging any trace bytes when capture-time
    // masking cannot be verified.
    run_trace::verify_run_trace_masking(folder, masking_state)?;

    let trace_dir = folder.join("trace");
    let mut files = Vec::new();
    let synthesized_har = if plan_only {
        let plan_path = folder.join(goodfetch_protocol::home::RUN_TRACE_PLAN);
        if plan_path.is_file() {
            files.push(("plan.json".to_owned(), plan_path));
        }
        None
    } else {
        run_trace::archive::collect_trace_files(&trace_dir, &trace_dir, &mut files)
            .map_err(|error| KeepError::io(&error, "read the Run trace folder"))?;
        files.retain(|(name, _)| {
            name != run_trace::TRACE_MANIFEST_FILE
                && !name.split('/').any(|part| part.starts_with('.'))
        });
        run_trace::har::build_har(folder)
            .map_err(|error| KeepError::io(&error, "synthesize trace.har from the Run trace"))?
    };
    if files.is_empty() && synthesized_har.is_none() {
        return Ok(None);
    }
    if governor
        .storage_at(folder)
        .is_some_and(|filesystem| filesystem.is_critical())
    {
        return Err(TraceCopyError::Keep(KeepError::Storage {
            reason: "storage_full",
            os_code: None,
            message: format!(
                "the filesystem of `{}` is at the critical storage level",
                folder.display()
            ),
        }));
    }

    let mut members: Vec<(String, Vec<u8>)> = Vec::with_capacity(files.len() + 1);
    let has_har = files.iter().any(|(name, _)| name == "trace.har");
    for (name, path) in files {
        let bytes =
            std::fs::read(&path).map_err(|error| KeepError::io(&error, "read a Run trace file"))?;
        members.push((name, bytes));
    }
    if !has_har && let Some(har_bytes) = synthesized_har {
        members.push(("trace.har".to_owned(), har_bytes));
    }

    let (bytes, _manifest) = run_trace::build_trace_archive(run_trace::ArchiveBuildInput {
        run_id: run_id.clone(),
        ended,
        plan_only,
        masking_status: goodfetch_protocol::run_trace::TraceMaskingStatus::CaptureMasked,
        redaction_enabled: true,
        gaps: gaps.to_vec(),
        no_trace,
        members,
    })?;
    let mut cursor = Cursor::new(bytes);
    let (digest, size) = run_files::store_trace(folder, &mut cursor)
        .map_err(|error| KeepError::io(&error, "write the Run trace copy in the Run's folder"))?;
    if !plan_only
        && let Err(error) = run_trace::prune_trace_copies_to_cap(folder, max_size, Some(&digest))
    {
        tracing::warn!(%error, %run_id, "older Run trace copies could not be pruned to trace.max_size");
    }
    let location = run_files::trace_copy_file(folder, &digest)
        .expect("invariant: store_trace returns a lowercase hex SHA-256")
        .display()
        .to_string();
    Ok(Some(goodfetch_protocol::run_trace::RunTrace {
        run_id: run_id.clone(),
        location,
        size,
        digest,
    }))
}

/// Resolves extra sampled folders from `resolved` and returns `Some(folders)`
/// whenever the result differs from `last_configured` (including when cleared
/// to empty), updating `last_configured`.
fn resolve_configured_folders(
    resolved: &Resolved,
    resolvers: &[(StorageHolds, SampledFolderResolver)],
    last_configured: &mut Vec<(StorageHolds, PathBuf)>,
) -> Option<Vec<(StorageHolds, PathBuf)>> {
    let configured: Vec<(StorageHolds, PathBuf)> = resolvers
        .iter()
        .filter_map(|(holds, resolve)| Some((*holds, resolve(resolved)?)))
        .collect();
    if configured == *last_configured {
        return None;
    }
    last_configured.clone_from(&configured);
    Some(configured)
}

/// Folds the engine's own folders and any configured or live-Run extra folders
/// into one [`FolderStorage`] series per `holds` label, choosing the worst
/// [`StorageLevel`] (and lowest free bytes on a tie) so duplicate `holds`
/// series are never emitted (ADR 0122).
fn collect_storage_metrics<'a>(
    folders: &'a EngineFolders,
    extra: impl IntoIterator<Item = (StorageHolds, &'a Path)>,
    sample: &StorageSample,
) -> Vec<FolderStorage> {
    let mut by_holds: BTreeMap<StorageHolds, &Filesystem> = BTreeMap::new();
    let all = folders
        .labelled()
        .into_iter()
        .map(|(holds, folder)| (StorageHolds::from(holds), folder.as_path()))
        .chain(extra);
    for (holds, folder) in all {
        let Some(filesystem) = sample.of(folder) else {
            continue;
        };
        by_holds
            .entry(holds)
            .and_modify(|kept| {
                if filesystem.level > kept.level
                    || (filesystem.level == kept.level && filesystem.free < kept.free)
                {
                    *kept = filesystem;
                }
            })
            .or_insert(filesystem);
    }
    by_holds
        .into_iter()
        .map(|(holds, filesystem)| FolderStorage {
            holds,
            level: filesystem.level,
            free: filesystem.free,
            free_inodes: filesystem.free_inodes,
        })
        .collect()
}

#[cfg(test)]
mod storage_metrics_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use goodfetch_protocol::catalog::{Product, ProtocolVersion, SharedType, SharedTypeValue};
    use goodfetch_protocol::ops::ADDRESS;
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_protocol::storage::{SampledFolder, StorageLevel};
    use serde_json::{Value, json};

    use super::{
        EngineFolders, Filesystem, FolderStorage, SampledFolderResolver, StorageHolds,
        StorageSample, collect_storage_metrics, resolve_configured_folders,
    };
    use crate::settings::{Layers, Values, resolve};

    const EXTRA_SAMPLED_FOLDER: SharedTypeValue = SharedTypeValue {
        shared_type: SharedType::SampledFolder,
        name: "extra",
        description: "Test extra sampled folder.",
        arrived_in: ProtocolVersion { major: 0, minor: 1 },
    };

    fn engine_folders() -> EngineFolders {
        EngineFolders {
            run_state: PathBuf::from("/disk/run_state"),
            runs: PathBuf::from("/disk/runs"),
            home: PathBuf::from("/disk/home"),
            temporary: PathBuf::from("/disk/temp"),
        }
    }

    fn filesystem(
        folders: &[&str],
        level: StorageLevel,
        free: u64,
        free_inodes: Option<u64>,
    ) -> Filesystem {
        Filesystem {
            folders: folders.iter().map(PathBuf::from).collect(),
            level,
            free,
            free_inodes,
            limit: None,
        }
    }

    fn by_holds(
        metrics: Vec<FolderStorage>,
    ) -> Vec<(&'static str, StorageLevel, u64, Option<u64>)> {
        metrics
            .into_iter()
            .map(|entry| {
                (
                    entry.holds.as_str(),
                    entry.level,
                    entry.free,
                    entry.free_inodes,
                )
            })
            .collect()
    }

    #[test]
    fn collect_storage_metrics_picks_worst_level_and_lowest_free_bytes_per_holds() {
        let folders = engine_folders();
        let extra = StorageHolds::from_shared_type(&EXTRA_SAMPLED_FOLDER);
        let run_state = StorageHolds::from(SampledFolder::RunState);
        let sample = StorageSample {
            number: 1,
            filesystems: vec![
                filesystem(
                    &["/disk/run_state", "/disk/home", "/disk/temp"],
                    StorageLevel::Normal,
                    10_000,
                    Some(100),
                ),
                filesystem(&["/extra/a"], StorageLevel::Low, 500, Some(50)),
                filesystem(&["/extra/b"], StorageLevel::Critical, 1_000, Some(80)),
                filesystem(&["/extra/c"], StorageLevel::Low, 200, Some(20)),
                filesystem(&["/extra/run_state"], StorageLevel::Low, 300, Some(30)),
            ],
        };

        // Worst level beats lower free bytes (Critical@1000 beats Low@500), and
        // extra folder sharing a built-in holds deduplicates into one series.
        let reported = by_holds(collect_storage_metrics(
            &folders,
            [
                (extra, PathBuf::from("/extra/a").as_path()),
                (extra, PathBuf::from("/extra/b").as_path()),
                (run_state, PathBuf::from("/extra/run_state").as_path()),
            ],
            &sample,
        ));
        assert_eq!(
            reported,
            vec![
                ("extra", StorageLevel::Critical, 1_000, Some(80)),
                ("home", StorageLevel::Normal, 10_000, Some(100)),
                ("run_state", StorageLevel::Low, 300, Some(30)),
                ("temp", StorageLevel::Normal, 10_000, Some(100)),
            ]
        );

        // Equal worst level breaks ties by lowest free bytes (Low@200 beats Low@500).
        let tied = by_holds(collect_storage_metrics(
            &folders,
            [
                (extra, PathBuf::from("/extra/a").as_path()),
                (extra, PathBuf::from("/extra/c").as_path()),
            ],
            &sample,
        ));
        assert_eq!(
            tied,
            vec![
                ("extra", StorageLevel::Low, 200, Some(20)),
                ("home", StorageLevel::Normal, 10_000, Some(100)),
                ("run_state", StorageLevel::Normal, 10_000, Some(100)),
                ("temp", StorageLevel::Normal, 10_000, Some(100)),
            ]
        );
    }

    #[test]
    fn collect_storage_metrics_reports_live_run_extra_without_configured_folder() {
        let folders = engine_folders();
        let extra = StorageHolds::from_shared_type(&EXTRA_SAMPLED_FOLDER);
        let sample = StorageSample {
            number: 1,
            filesystems: vec![
                filesystem(
                    &["/disk/run_state", "/disk/home", "/disk/temp"],
                    StorageLevel::Normal,
                    10_000,
                    Some(100),
                ),
                filesystem(&["/runs/r1/extra"], StorageLevel::Critical, 64, Some(4)),
            ],
        };

        let reported = by_holds(collect_storage_metrics(
            &folders,
            [(extra, PathBuf::from("/runs/r1/extra").as_path())],
            &sample,
        ));
        assert_eq!(
            reported,
            vec![
                ("extra", StorageLevel::Critical, 64, Some(4)),
                ("home", StorageLevel::Normal, 10_000, Some(100)),
                ("run_state", StorageLevel::Normal, 10_000, Some(100)),
                ("temp", StorageLevel::Normal, 10_000, Some(100)),
            ]
        );
    }

    #[test]
    fn resolve_configured_folders_tracks_set_change_and_clear() {
        let extra = StorageHolds::from_shared_type(&EXTRA_SAMPLED_FOLDER);
        let resolver: SampledFolderResolver = Arc::new(|settings| {
            settings
                .get::<Option<&str>>(&ADDRESS)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        });
        let resolvers = vec![(extra, resolver)];
        let mut last = Vec::new();

        let resolve_with = |address: Option<&str>| {
            let value = match address {
                Some(addr) => json!({ "ops": { "address": addr } }),
                None => json!({}),
            };
            let Value::Object(set) = value else {
                panic!("settings are a table");
            };
            let layers = Layers {
                user_configuration: Values::read(
                    SettingsLayer::UserConfiguration,
                    &set,
                    Product::Collie,
                )
                .unwrap(),
                ..Layers::default()
            };
            resolve(&layers, Product::Collie, Product::Collie).unwrap()
        };

        // Initially unset: no change from empty `last`.
        assert_eq!(
            resolve_configured_folders(&resolve_with(None), &resolvers, &mut last),
            None
        );

        // Set at runtime.
        assert_eq!(
            resolve_configured_folders(
                &resolve_with(Some("127.0.0.1:9001")),
                &resolvers,
                &mut last
            ),
            Some(vec![(extra, PathBuf::from("127.0.0.1:9001"))])
        );

        // Unchanged on next sample: no re-registration.
        assert_eq!(
            resolve_configured_folders(
                &resolve_with(Some("127.0.0.1:9001")),
                &resolvers,
                &mut last
            ),
            None
        );

        // Changed to a different value.
        assert_eq!(
            resolve_configured_folders(
                &resolve_with(Some("127.0.0.1:9002")),
                &resolvers,
                &mut last
            ),
            Some(vec![(extra, PathBuf::from("127.0.0.1:9002"))])
        );

        // Cleared back to unset: returns `Some(vec![])` so old watch is dropped.
        assert_eq!(
            resolve_configured_folders(&resolve_with(None), &resolvers, &mut last),
            Some(vec![])
        );
        assert_eq!(last, Vec::new());

        // Still unset: no further update.
        assert_eq!(
            resolve_configured_folders(&resolve_with(None), &resolvers, &mut last),
            None
        );
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests inspect temporary staging files on disk outside async engine workers"
)]
mod staged_checkpoint_tests {
    use std::future::Future as _;
    #[cfg(unix)]
    use std::path::PathBuf;
    use std::task::{Context, Waker};

    use hyper::body::Bytes;

    use super::StagedCheckpointFile;
    use crate::tasks::{BlockingPolicy, TaskOwner};

    #[test]
    fn staged_checkpoint_write_cleans_up_when_future_is_dropped_mid_write() {
        let dir = tempfile::TempDir::new().unwrap();
        let staged = dir.path().join(".resume-checkpoint-cancel.sqlite");
        let payload = Bytes::from(vec![0xAB_u8; 64 * 1024]);

        let runtime = goodfetch_test_support::real_time_runtime();
        runtime.block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let blocking = owner.blocking_threads();

            // Happy path writes the staged file and explicit `remove` deletes it.
            let ok_path = dir.path().join(".resume-checkpoint-ok.sqlite");
            let guard = StagedCheckpointFile::write(&blocking, ok_path.clone(), payload.clone())
                .await
                .unwrap();
            assert_eq!(std::fs::read(guard.path()).unwrap(), payload.as_ref());
            guard.remove(&blocking).await;
            assert!(!ok_path.exists());

            // Poll once to schedule the blocking write, then drop the future
            // before awaiting completion: the blocking closure still owns the
            // guard and must remove the file when its unreceived result drops.
            let mut fut = Box::pin(StagedCheckpointFile::write(
                &blocking,
                staged.clone(),
                payload,
            ));
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            let _ = fut.as_mut().poll(&mut cx);
            drop(fut);

            owner.wait().await;
        });
        drop(runtime);

        assert!(
            !staged.exists(),
            "cancelled staged write must not leak {staged:?}"
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            leftovers.is_empty(),
            "expected no leftover staging files: {leftovers:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn staged_checkpoint_write_cleans_up_on_post_persist_sync_folder_error() {
        use std::os::unix::fs::PermissionsExt as _;

        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }

        let dir = tempfile::TempDir::new().unwrap();
        let run_dir = dir.path().join("run");
        std::fs::create_dir(&run_dir).unwrap();
        // `0o300` (write + execute, no read) allows `NamedTempFile` creation,
        // `file.persist`, and `remove_file`, while `sync_folder` (`File::open`)
        // fails with `EACCES` after `file.persist` has already created `staged`.
        std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        let restore = RestoreMode(run_dir.clone());
        if std::fs::File::open(&run_dir).is_ok() {
            // Running with root/CAP_DAC_OVERRIDE bypasses `0o300` read denial.
            return;
        }

        let staged = run_dir.join(".resume-checkpoint-sync-err.sqlite");
        let runtime = goodfetch_test_support::real_time_runtime();
        let error = runtime.block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let blocking = owner.blocking_threads();
            let result = StagedCheckpointFile::write(
                &blocking,
                staged.clone(),
                Bytes::from_static(b"sqlite-bytes"),
            )
            .await;
            owner.wait().await;
            result.err().expect("sync_folder must fail on 0o300 folder")
        });
        drop(runtime);
        drop(restore);

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(
            !staged.exists(),
            "post-persist sync_folder error must not leak {staged:?}"
        );
    }

    #[test]
    fn unknown_stop_reason_maps_to_stop_event_without_panicking() {
        let unknown: super::StopReason =
            serde_json::from_str(r#"{"kind":"future_reason"}"#).expect("valid unknown stop reason");
        assert!(matches!(unknown, super::StopReason::Unknown(_)));
        let event = super::End::Stopped(unknown).event();
        assert_eq!(
            super::lifecycle::apply(super::Lifecycle::Running, event),
            Ok(super::Next::To(super::Lifecycle::Stopped))
        );
    }
}
