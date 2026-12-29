//! The Run a program drives (ADRs 0078 and 0102): a Connection starts it,
//! the program finishes it for its Run report, and closing it stops it if
//! it still runs. Its members are the ones the catalog gives a Run, which
//! `xtask codegen` writes (ADR 0099); this module adds its start, its
//! close, and the explanation of the settings it runs with, as of the
//! Connection's (ADR 0083). Its handles are cheap clones of one Run, `Send + Sync +
//! 'static`, and closing any of them closes it for all.

mod progress;

pub(crate) use progress::Following;

use std::future::{Future, IntoFuture};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goodfetch_protocol::catalog::{Product, SettingScope};
use goodfetch_protocol::log::LogLevel;
use goodfetch_protocol::page::{PageAttempt, PageId, SessionId};
use goodfetch_protocol::response_cache::{REPLAY_NOT_ALLOWED, ReplayNotAllowedDetails};
use goodfetch_protocol::run::{
    Lifecycle, RECORDING_INVALID, RECORDING_SAVE_AS, RUN_PROGRESS_READ, RUN_START, Recording,
    RecordingInvalidDetails, RecordingMode, RecordingSaveAsParams, RecordingSaved, RunId,
    RunProgress, RunReport, RunStartParams, RunStarted, StartedAs, Tags,
};
use goodfetch_protocol::settings::{
    CONFIG_EXPLAIN, ConfigExplainParams, ProjectSettings, SettingsExplanation,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::answer::Answer;
use crate::call::{Call, Query};
use crate::connection::{ClientConnection, Core};
use crate::error::Error;
use crate::event_stream::EventStream;
use crate::generated::handles::{Page, Run, Session};
use crate::host::{HeldRun, Host, Kept};
use crate::limits::Limits;
use crate::logging::{self, engine_log_level};
use crate::settings::{RunTimeout, Settings, wire_timeout};
use crate::sync::AtomicBool;

/// Authoritative evidence recorded synchronously by the Connection's RPC
/// admission state when a Run-opening call crosses `Admission::dispatch` from
/// queued to sent (used by multi-Run selection starts to distinguish unsent
/// withdrawal from in-flight cancellation, ADR 0081).
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct DispatchEvidence(Arc<AtomicBool>);

impl DispatchEvidence {
    /// Creates an undispatched evidence handle.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    /// Records authoritatively that the request crossed `Admission::dispatch`
    /// from queued to sent under the admission mutex.
    pub(crate) fn mark_dispatched(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Returns whether the Connection's RPC admission transitioned this call
    /// from queued to sent.
    #[must_use]
    pub fn is_dispatched(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Internal transport-dispatch controls for Run-opening calls (`run.start`,
/// `recipe.start`, `catalog_run.start`, `crawl.start`).
///
/// Ordinary single starts keep [`StartDispatch::default`] (`resend = true`,
/// `timeout = None`, `evidence = None`) with zero extra allocation;
/// multi-Run selection starts disable automatic transport replay (`no_resend`)
/// and may attach a queued-wait deadline or authoritative dispatch evidence
/// (ADR 0081).
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct StartDispatch {
    /// Whether the transport may replay the start after a link drop.
    pub resend: bool,
    /// Optional client-side wait/dispatch timeout for the start RPC call.
    pub timeout: Option<Duration>,
    /// Authoritative dispatch evidence updated under the RPC admission mutex.
    pub evidence: Option<DispatchEvidence>,
}

impl Default for StartDispatch {
    fn default() -> Self {
        Self {
            resend: true,
            timeout: None,
            evidence: None,
        }
    }
}

macro_rules! impl_start_dispatch_methods {
    () => {
        /// Suppresses automatic transport replay on reconnect (ADR 0081).
        #[doc(hidden)]
        pub fn no_resend(mut self) -> Self {
            self.dispatch.resend = false;
            self
        }

        /// Bounds the client wait for this start RPC call (including queued wait
        /// behind `max_calls_in_flight` or `hello`, #4870).
        #[doc(hidden)]
        pub fn dispatch_timeout(mut self, timeout: Duration) -> Self {
            self.dispatch.timeout = Some(timeout);
            self
        }

        /// Attaches authoritative Connection dispatch evidence updated
        /// synchronously when RPC admission transitions this start to sent.
        #[doc(hidden)]
        pub fn dispatch_evidence(mut self, evidence: DispatchEvidence) -> Self {
            self.dispatch.evidence = Some(evidence);
            self
        }
    };
}

pub(crate) use impl_start_dispatch_methods;

/// The start of a Run (`run.start`), which awaiting sends. Nothing is sent
/// until it is awaited.
#[must_use = "a start is sent only when it is awaited"]
#[derive(Debug)]
pub struct Start {
    core: Core,
    params: RunStartParams,
    /// The Run's own settings, which its params carry once checked.
    settings: Settings,
    /// The Run's own `timeout`, which its params carry once checked.
    timeout: RunTimeout,
    dispatch: StartDispatch,
}

impl Start {
    /// The start of a Run on `core`, with no Run ID: the engine
    /// names it.
    pub(crate) fn new(core: Core) -> Self {
        Self {
            core,
            params: RunStartParams::default(),
            settings: Settings::new(),
            timeout: RunTimeout::Setting,
            dispatch: StartDispatch::default(),
        }
    }

    /// Bounds how long the Run may last, as `timeout.run` for this Run,
    /// sent in whole milliseconds, rounded up; its setting's value bounds
    /// it when neither this nor [`Start::no_timeout`] is given. Past it,
    /// the Run stops with a Checkpoint, resumable, and a start that resumes
    /// it counts its own on a fresh clock (ADRs 0080 and 0102). A zero
    /// `timeout` fails the start with `setting_invalid` before anything is
    /// sent.
    ///
    /// ```no_run
    /// # async fn start(connection: goodfetch_collie_client::ClientConnection) -> Result<(), goodfetch_collie_client::Error> {
    /// let run = connection.start().timeout(std::time::Duration::from_secs(600)).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = RunTimeout::After(timeout);
        self
    }

    /// Lets the Run last as long as it takes, whatever `timeout.run` says.
    ///
    /// ```no_run
    /// # async fn start(connection: goodfetch_collie_client::ClientConnection) -> Result<(), goodfetch_collie_client::Error> {
    /// let run = connection.start().no_timeout().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn no_timeout(mut self) -> Self {
        self.timeout = RunTimeout::Unbounded;
        self
    }

    /// Names the Plan file the Run follows, by its path relative to the
    /// working directory (ADR 0091): an input of the Run, so a start that
    /// names the Run again with another fails with `run_conflict`.
    ///
    /// ```no_run
    /// # async fn start(connection: goodfetch_collie_client::ClientConnection) -> Result<(), goodfetch_collie_client::Error> {
    /// let run = connection.start().plan("site.plan.json").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn plan(mut self, path: impl Into<String>) -> Self {
        self.params.plan = Some(path.into());
        self
    }

    /// Sets the Response recording the Run replays or records (ADR 0105):
    /// an input of the Run, so a start that names the Run again with
    /// another fails with `run_conflict`.
    ///
    /// ```no_run
    /// # async fn start(connection: goodfetch_collie_client::ClientConnection) -> Result<(), goodfetch_collie_client::Error> {
    /// use goodfetch_protocol::run::Recording;
    ///
    /// let recording = Recording::replay("site.warc");
    /// let run = connection.start().recording(recording).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn recording(mut self, recording: Recording) -> Self {
        self.params.recording = Some(recording);
        self
    }

    /// Accepts a change of the Plugin `name` since the Run last ran, which
    /// a resume honours (ADR 0033). Each call adds one.
    ///
    /// ```no_run
    /// # async fn start(connection: goodfetch_collie_client::ClientConnection) -> Result<(), goodfetch_collie_client::Error> {
    /// let run = connection.start().accept_plugin_change("shop-login").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn accept_plugin_change(mut self, name: impl Into<String>) -> Self {
        self.params.accept_plugin_change.push(name.into());
        self
    }

    /// Pins the Run to the named Group member in a Daemon group (ADR 0055).
    ///
    /// ```no_run
    /// # async fn start(connection: goodfetch_collie_client::ClientConnection) -> Result<(), goodfetch_collie_client::Error> {
    /// let run = connection.start().group_member("member-b").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn group_member(mut self, member: impl Into<String>) -> Self {
        self.params.group_member = Some(member.into());
        self
    }

    /// Names the Run for good: a start with an existing Run ID resumes the
    /// Run if it was interrupted, or returns it as it ended (ADR 0102),
    /// which [`Run::started_as`] says; the engine names it when none is
    /// given. A Run another engine writes fails with `run_in_use`, one
    /// begun with other inputs with `run_conflict`.
    pub fn run_id(mut self, run_id: &RunId) -> Self {
        self.params.run_id = Some(run_id.as_str().to_owned());
        self
    }

    /// Tags the Run, in place of any tags given before (ADR 0036).
    pub fn tags(mut self, tags: Tags) -> Self {
        self.params.tags = tags;
        self
    }

    /// Sets the Run's own `limits`, in place of any given before: each only
    /// lowers what covers the Run, and a start that names the Run again
    /// lowers its Limits and never raises them (ADRs 0080 and 0102).
    pub fn limits(mut self, limits: Limits) -> Self {
        self.params.limits = limits.into();
        self
    }

    /// Sets the Run's own settings, in place of any given before: what
    /// they leave out the connection's settings give, and the Run's
    /// Sessions and pages inherit them (ADR 0083). A key a Run's start does
    /// not set, as `timeout.run`, fails the start with
    /// `setting_not_applicable` before anything is sent: a Run's own
    /// `timeout.run` is [`Start::timeout`].
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    impl_start_dispatch_methods!();
}

impl IntoFuture for Start {
    type Output = Result<Run, Error>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<Run, Error>> + Send + 'static>>;

    /// Reads the level the program's subscriber records for the engine
    /// on the calling thread, which the start tells the engine first when
    /// it changed (ADR 0078). The start carries the project file the
    /// Connection carries (ADR 0083).
    fn into_future(mut self) -> Self::IntoFuture {
        let checked = self
            .settings
            .within(SettingScope::Run)
            .and_then(|settings| Ok((settings, wire_timeout(self.timeout)?)));
        let recording = self.params.recording.take();
        let dispatch = self.dispatch;
        Box::pin(start_recorded(
            self.core,
            RUN_START.name,
            recording,
            false,
            dispatch,
            checked,
            move |(settings, timeout), recording, recording_bytes, project| {
                self.params.settings = settings;
                self.params.timeout = timeout;
                self.params.project = project;
                self.params.recording = recording;
                self.params.recording_bytes = recording_bytes;
                self.params
            },
        ))
    }
}

/// Prepares `recording` (reading any replay file on `core`'s blocking pool and
/// deriving any Daemon record path), builds the opener params with the resolved
/// recording and project fields, and starts the Run on `core`.
///
/// Captures `engine_log_level()` synchronously on the calling thread before
/// returning the future so blocking starts on an owned Tokio runtime follow the
/// caller's subscriber level (ADR 0078).
pub(crate) fn start_recorded<C, P>(
    core: Core,
    opener: &'static str,
    recording: Option<Recording>,
    detached: bool,
    dispatch: StartDispatch,
    checked: Result<C, Error>,
    build_params: impl FnOnce(C, Option<Recording>, Option<String>, Option<ProjectSettings>) -> P
    + Send
    + 'static,
) -> impl Future<Output = Result<Run, Error>> + Send + 'static
where
    C: Send + 'static,
    P: Serialize + Send + 'static,
{
    let log_level = engine_log_level();
    async move {
        let checked = checked?;
        let (recording, recording_bytes) = prepare_recording(&core, recording).await?;
        let record_path = daemon_record_path(&core, recording.as_ref());
        let project = core.project().cloned();
        let params = build_params(checked, recording, recording_bytes, project);
        start_on_core(
            core,
            opener,
            params,
            detached,
            dispatch,
            record_path,
            log_level,
            |started: RunStarted| (started, ()),
        )
        .await
        .map(|(run, ())| run)
    }
}

/// Returns the local file path to stream on Run end when `recording` is in
/// `record` mode against a Daemon (`Endpoint::Daemon` / `Endpoint::Exposed`).
fn daemon_record_path(core: &Core, recording: Option<&Recording>) -> Option<PathBuf> {
    recording
        .filter(|recording| recording.mode == RecordingMode::Record && core.is_daemon())
        .map(|recording| PathBuf::from(&recording.path))
}

/// Prepares a Response recording on the program's machine (ADR 0105, #4868):
/// - `mode: "replay"`: reads the local WARC file and sends its Base64 bytes.
/// - `mode: "strict_replay"`: local engines (Attached / local Daemon) read the
///   resolved local path directly without IPC transfer; Exposed/remote Daemons
///   refuse with `replay_not_allowed` unless `allow_remote_transfer: true` is
///   explicitly set, in which case the file bytes are transferred explicitly.
/// - absent on a `TestEngine`: produces an empty replay recording.
async fn prepare_recording(
    core: &Core,
    recording: Option<Recording>,
) -> Result<(Option<Recording>, Option<String>), Error> {
    let Some(mut recording) = recording else {
        return Ok(if core.default_empty_replay() {
            (Some(Recording::replay("")), Some(String::new()))
        } else {
            (None, None)
        });
    };
    match recording.mode {
        RecordingMode::Record => Ok((Some(recording), None)),
        RecordingMode::StrictReplay => {
            if core.is_exposed() {
                if !recording.allow_remote_transfer {
                    let details = serde_json::to_value(ReplayNotAllowedDetails {
                        reason: Some("remote_transfer_not_allowed".to_owned()),
                        setting: None,
                        service: Some("remote_engine".to_owned()),
                        layer: None,
                        fix: Some(
                            "Run strict replay locally, or set `allow_remote_transfer: true` on `recording` to explicitly transfer the archive."
                                .to_owned(),
                        ),
                    })
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                    return Err(Error::of_protocol_details(
                        &REPLAY_NOT_ALLOWED,
                        "Strict replay refuses transferring a local Response recording to a remote engine unless `allow_remote_transfer: true` is explicitly set.".to_owned(),
                        details,
                    ));
                }
                let encoded = read_recording_bytes_base64(core, recording.path.clone()).await?;
                Ok((Some(recording), Some(encoded)))
            } else {
                if !recording.path.is_empty()
                    && Path::new(&recording.path).is_relative()
                    && let Ok(cwd) = std::env::current_dir()
                {
                    recording.path = cwd.join(&recording.path).to_string_lossy().into_owned();
                }
                Ok((Some(recording), None))
            }
        }
        RecordingMode::Replay => {
            let encoded = read_recording_bytes_base64(core, recording.path.clone()).await?;
            Ok((Some(recording), Some(encoded)))
        }
    }
}

async fn read_recording_bytes_base64(core: &Core, path: String) -> Result<String, Error> {
    core.run_blocking(move || {
        #[expect(
            clippy::disallowed_methods,
            reason = "runs on the Connection's tracked blocking thread pool, off the Tokio async worker (ADR 0060)"
        )]
        let bytes = std::fs::read(&path).map_err(|error| {
            let reason = error.to_string();
            let mut details = serde_json::to_value(&RecordingInvalidDetails {
                recording: path.clone(),
                reason: reason.clone(),
            })
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
            details.insert(
                "fix".to_owned(),
                serde_json::Value::String("Record the file again, or name another.".to_owned()),
            );
            Error::of_protocol_details(
                &RECORDING_INVALID,
                format!("Could not read the Response recording `{path}`: {reason}"),
                details,
            )
        })?;
        Ok(data_encoding::BASE64.encode(&bytes))
    })
    .await
}

/// Starts a Run on `core` with `opener`, `params`, `detached`, `dispatch`,
/// optional Daemon `record_path`, and `log_level` captured on the calling thread.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper bundling the start opener's pre-captured context without allocating"
)]
async fn start_on_core<T, U, F>(
    core: Core,
    opener: &'static str,
    params: impl Serialize + Send + 'static,
    detached: bool,
    dispatch: StartDispatch,
    record_path: Option<PathBuf>,
    log_level: LogLevel,
    split: F,
) -> Result<(Run, U), Error>
where
    T: serde::de::DeserializeOwned + Send + 'static,
    U: Send + 'static,
    F: FnOnce(T) -> (RunStarted, U) + Send + 'static,
{
    core.follow_log_level(log_level).await?;
    let mut call = core.call(opener, &params);
    call = match dispatch.timeout {
        Some(timeout) => call.timeout(timeout),
        None => call.no_timeout(),
    };
    if !dispatch.resend {
        call = call.no_resend();
    }
    if let Some(evidence) = dispatch.evidence {
        call = call.record_dispatch(evidence);
    }
    let answer: T = call.await?;
    let (started, extra) = split(answer);
    log_start(&started);
    let held = HeldRun::new(
        core,
        started.run_id.clone(),
        started.lifecycle,
        detached,
        record_path,
    );
    Ok((
        Run {
            host: Host::run(held),
            opened: Arc::new(started),
            sessions: Kept::default(),
        },
        extra,
    ))
}

impl ClientConnection {
    /// Starts a Run with `opener`, a Product's own call that opens a Run
    /// and answers `RunStarted`, such as Foxhound's `crawl.start` (ADR
    /// 0102), sending `params`: the Run it answers is held as a start's
    /// is, closed with the Connection. Reads the level the program's
    /// subscriber records for the engine on the calling thread, which the
    /// start tells the engine first when it changed (ADR 0078).
    ///
    /// # Errors
    ///
    /// What `opener` fails with, such as `invalid_params`, and `closed`
    /// once the Connection has ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before `opener` is answered may leave the Run
    /// started or not; a start under a Run ID of the program's own then
    /// resumes it (ADR 0102).
    pub fn start_with(
        &self,
        opener: &'static str,
        params: impl Serialize + Send + 'static,
    ) -> impl Future<Output = Result<Run, Error>> + Send + 'static {
        self.start_held(opener, params, false)
    }

    /// Starts a Run with `opener` as [`ClientConnection::start_with`]
    /// does, held `detached` when it outlives the program: closing or
    /// dropping its value then sends no `run.abort` (ADR 0102).
    ///
    /// # Errors
    ///
    /// What `opener` fails with, such as `invalid_params` or, on an engine
    /// that is no Daemon, `detach_unsupported`, and `closed` once the
    /// Connection has ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before `opener` is answered may leave the Run
    /// started or not; a start under a Run ID of the program's own then
    /// resumes it (ADR 0102).
    pub fn start_held(
        &self,
        opener: &'static str,
        params: impl Serialize + Send + 'static,
        detached: bool,
    ) -> impl Future<Output = Result<Run, Error>> + Send + 'static {
        let future = self.start_held_with(opener, params, detached, |started: RunStarted| {
            (started, ())
        });
        async move { future.await.map(|(run, ())| run) }
    }

    /// As [`ClientConnection::start_held`], decoding the opener's answer as
    /// `T` and returning its extra payload `U` alongside the opened [`Run`],
    /// so `crawl.start` returns its initial seeds without a second round trip.
    pub fn start_held_with<T, U, F>(
        &self,
        opener: &'static str,
        params: impl Serialize + Send + 'static,
        detached: bool,
        split: F,
    ) -> impl Future<Output = Result<(Run, U), Error>> + Send + 'static
    where
        T: serde::de::DeserializeOwned + Send + 'static,
        U: Send + 'static,
        F: FnOnce(T) -> (RunStarted, U) + Send + 'static,
    {
        let core = self.core().clone();
        let log_level = engine_log_level();
        start_on_core(
            core,
            opener,
            params,
            detached,
            StartDispatch::default(),
            None,
            log_level,
            split,
        )
    }

    /// As [`ClientConnection::start_held_with`], preparing `recording` on the
    /// program's machine (reading replay bytes on the blocking pool or applying
    /// `TestEngine`'s empty replay default) and streaming the recording on Run
    /// end when recording against a Daemon (ADR 0105).
    #[doc(hidden)]
    pub fn start_held_with_recording<P, T, U, B, F>(
        &self,
        opener: &'static str,
        recording: Option<Recording>,
        detached: bool,
        dispatch: StartDispatch,
        build_params: B,
        split: F,
    ) -> impl Future<Output = Result<(Run, U), Error>> + Send + 'static
    where
        P: Serialize + Send + 'static,
        T: serde::de::DeserializeOwned + Send + 'static,
        U: Send + 'static,
        B: FnOnce(Option<Recording>, Option<String>) -> P + Send + 'static,
        F: FnOnce(T) -> (RunStarted, U) + Send + 'static,
    {
        let core = self.core().clone();
        let log_level = engine_log_level();
        async move {
            let record_path = daemon_record_path(&core, recording.as_ref());
            let (recording, recording_bytes) = prepare_recording(&core, recording).await?;
            let params = build_params(recording, recording_bytes);
            start_on_core(
                core,
                opener,
                params,
                detached,
                dispatch,
                record_path,
                log_level,
                split,
            )
            .await
        }
    }

    /// Reads a replay recording's bytes on this Connection's blocking pool
    /// (ADR 0105), or returns an empty replay recording when `recording` is
    /// `None` on a `TestEngine`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels the wait without mutating connection state;
    /// any file read already dispatched on the blocking pool runs to completion
    /// and discards its bytes.
    #[doc(hidden)]
    pub async fn prepare_recording(
        &self,
        recording: Option<Recording>,
    ) -> Result<(Option<Recording>, Option<String>), Error> {
        prepare_recording(self.core(), recording).await
    }

    /// Builds a detached [`Run`] handle for an engine-owned ephemeral Run (such
    /// as `crawl.run_handler`, ADR 0105) so handlers can reach its pages and
    /// attempt-scoped Run calls without sending `run.abort` when dropped.
    #[doc(hidden)]
    #[must_use]
    pub fn ephemeral_run(&self, run_id: RunId, needs: Product) -> Run {
        let core = self.core().clone();
        let started = RunStarted {
            run_id: run_id.clone(),
            started_as: StartedAs::New,
            lifecycle: Lifecycle::Running,
            needs,
        };
        let held = HeldRun::new(core, run_id, Lifecycle::Running, true, None);
        Run {
            host: Host::run(held),
            opened: Arc::new(started),
            sessions: Kept::default(),
        }
    }
}

/// Tells the host how a start with an existing Run ID reached its Run:
/// resumed at info, ended at warning, since the Run then takes no new work
/// (ADR 0102). A new Run is not logged.
fn log_start(started: &RunStarted) {
    let run_id = &started.run_id;
    match started.started_as {
        StartedAs::New => {}
        StartedAs::Resumed => tracing::info!(
            target: logging::RUN,
            %run_id,
            started_as = "resumed",
            "The start resumed the Run `{run_id}` from its committed state."
        ),
        StartedAs::Ended => tracing::warn!(
            target: logging::RUN,
            %run_id,
            started_as = "ended",
            "The start found the Run `{run_id}` ended: it is returned as it ended and takes no new work."
        ),
    }
}

impl Run {
    /// Leaving the scope or `close()` stops the Run with a Checkpoint.
    /// `finish()` ends it.
    ///
    /// Closes the Run for every clone: a Run that still runs is aborted by
    /// its program (`run.abort`), resumable by its Run ID; an ended one
    /// stays as it is. Any later call on it, or on a handle it opened,
    /// fails with `closed`. Closing again does nothing.
    ///
    /// Stops a Run at its next safe point, `stopped` and `incomplete`: no
    /// attempt in flight commits, and its work items return to pending.
    /// Answers its Run report; an ended Run's report is answered as it is.
    /// A Run whose engine died is stopped by this engine, which takes its
    /// writer role at the next run epoch; a Run another engine writes is
    /// stopped by that engine, the owner the Run index names.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Errors
    ///
    /// What `run.abort` fails with, unless the Connection is closed: its
    /// engine then stops the Run itself. `deadline_exceeded` once
    /// `timeout.close` has run out, the value closed all the same.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after its first poll leaves the value closed
    /// and the abort sent.
    pub async fn close(&self) -> Result<(), Error> {
        crate::markers::warn_operation("run.abort");
        self.host.close_run().await
    }

    /// Reads a Run's progress: what it does and why it waits. Without
    /// `after`, it answers at once; given `after`, the position of the value
    /// the reader last read, it waits for a change and answers the latest
    /// value, so values in between are coalesced. The value whose `last` is
    /// true ends the sequence: the Run ended, and its `lifecycle` and
    /// `stop_reason` say how, or no engine works it (`writer: none`) until a
    /// start with its Run ID resumes it. A Run another engine works is read
    /// through that engine, the owner the Run index names, and one no engine
    /// works from its committed state; a read never takes the Run's writer
    /// lock. A Run ID the Run index does not list fails with
    /// `run_not_found`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The stream (`run.progress`, ADR 0102) sends its first read when it
    /// is first polled; each next read gives `after`, so each next value is
    /// the latest once a newer one comes, read when the program asks for
    /// it. The stream ends after the value whose `last` is true.
    ///
    /// ```no_run
    /// # async fn follow(run: goodfetch_collie_client::Run) -> Result<(), goodfetch_collie_client::Error> {
    /// let mut progress = run.progress();
    /// while let Some(value) = progress.next().await {
    ///     let value = value?;
    ///     tracing::info!(lifecycle = ?value.lifecycle, pauses = value.pauses.len(), "the Run's progress");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// An item is `closed` once the Run or the Connection is closed, or
    /// the engine's error, such as `run_not_found`, after which the stream
    /// ends.
    ///
    /// # Cancel safety
    ///
    /// Dropping the stream cancels its read in flight, and leaves the Run
    /// as it is.
    pub fn progress(&self) -> EventStream<Answer<RunProgress>> {
        crate::markers::warn_operation(RUN_PROGRESS_READ.name);
        EventStream::from_items(progress::Following::new(self.host.clone()))
    }

    /// Saves a Run's recorded Response recording as a WARC 1.1 file, whole or
    /// not at all (ADRs 0105 and 0116). An Attached engine given the program's
    /// path writes it through a hidden temporary file beside it, synced and
    /// renamed over it, creating missing folders and replacing a file there;
    /// any other engine writes nothing on its own machine and sends the file
    /// in `$/chunk` notifications of at most 64 KiB, one per credit granted
    /// with `$/credit`, for the SDK to write. A Run that recorded no responses
    /// raises `recording_invalid`. Before replacement, a path that cannot be
    /// written raises `path_not_writable` and full or failing storage
    /// `file_write_failed`, leaving the path as it was; if folder
    /// synchronization fails after replacement, raises `file_write_failed`
    /// with `replaced: true` and `durability: "uncertain"`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn save_recording(
        &self,
        path: impl AsRef<Path>,
    ) -> crate::connection::SaveFile<RecordingSaved> {
        crate::markers::warn_operation(RECORDING_SAVE_AS.name);
        let path = path.as_ref();
        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        self.host.save_file(
            RECORDING_SAVE_AS.name,
            &RecordingSaveAsParams {
                run_id: self.host.id().clone(),
                path: None,
                filename,
            },
            path,
            "save_recording",
        )
    }

    /// The handle of the Run's page `page_id` in its Session `session_id`,
    /// which the engine opened rather than the program, such as the page a
    /// Product serves a crawl attempt's document on (ADR 0093). It sends
    /// nothing, and dropping it leaves the page open: what opened the page
    /// closes it. When `attempt` is `Some`, its [`Page::session`] is bound to
    /// that attempt so pages opened through it carry `(crawl_request_id,
    /// lease_epoch)` and never collide with concurrent attempts in the same
    /// Session; when `None`, it shares the Run's Session handle for
    /// `session_id`.
    #[must_use]
    pub fn page_of(
        &self,
        page_id: PageId,
        session_id: SessionId,
        attempt: Option<PageAttempt>,
    ) -> Page {
        let session = match attempt {
            Some(attempt) => Session {
                host: self.host.reached(session_id).with_attempt(Some(attempt)),
            },
            None => self.sessions.share(session_id, |id| Session {
                host: self.host.reached(id),
            }),
        };
        Page {
            host: session.host.reached(page_id),
            session,
        }
    }

    /// Shows each setting's effective value, the layer that set it and the
    /// layer that locked it, from the built-in defaults, the Operator
    /// policy, user configuration, the project configuration given and the
    /// run layer: the Connection's own settings with the run values given
    /// over them, a live Run's as it opened when `run_id` names one, or an
    /// open Session's over its Run's and Connection's when `session_id`
    /// names one; and lists the keys only the other Product honours as that
    /// Product's.
    ///
    /// What the Run runs with (ADR 0083), as `config explain` shows it
    /// (`config.explain`), which awaiting asks, naming this Run: each
    /// setting, or those [`Query::keys`] names, with the origin that set
    /// it, its own settings over its Connection's. A Run that is no longer
    /// live fails with `run_not_found`, and a closed Run's value with
    /// `closed`.
    pub fn explain_settings(&self) -> Query<SettingsExplanation, ConfigExplainParams> {
        crate::markers::warn_operation(CONFIG_EXPLAIN.name);
        self.host.query(
            CONFIG_EXPLAIN.name,
            ConfigExplainParams {
                run_id: Some(self.host.id().as_str().to_owned()),
                ..ConfigExplainParams::default()
            },
        )
    }
}

impl<P> Call<Answer<RunReport>, P> {
    /// The call whose Run report is read into `R`, a Product's own report
    /// that holds every Run's and adds what its kind reports, such as
    /// Foxhound's `CrawlRunReport` (ADR 0102); its raw value stays as the
    /// engine sent it.
    ///
    /// # Errors
    ///
    /// Once sent, `internal` when the report does not fit `R`, and the
    /// errors of the call.
    pub fn typed<R: DeserializeOwned + Send + 'static>(self) -> Call<Answer<R>, P> {
        self.try_map(retyped)
    }
}

impl EventStream<Answer<RunProgress>> {
    /// The stream whose progress values are read into `R`, a Product's own
    /// progress that holds every Run's and adds what its kind reports, such
    /// as Foxhound's `CrawlRunProgress` (ADR 0102).
    ///
    /// # Errors
    ///
    /// An item is `internal` when its value does not fit `R`, and the
    /// stream's own errors.
    pub fn typed<R: DeserializeOwned + Send + Sync + 'static>(self) -> EventStream<Answer<R>> {
        self.and_then(retyped)
    }
}

/// `answer`'s raw value read into `R`, kept as its raw value.
fn retyped<T, R: DeserializeOwned>(answer: Answer<T>) -> Result<Answer<R>, Error> {
    serde_json::from_value(answer.into_parts().1).map_err(Error::shape)
}

impl<T> Query<T, ConfigExplainParams> {
    /// Explains only `keys`, each a key, such as `timeout.wait`, or a
    /// prefix of keys, such as `timeout`, in place of any given before;
    /// left out, every key is explained.
    pub fn keys(self, keys: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let keys: Vec<String> = keys.into_iter().map(Into::into).collect();
        self.edit(|params| params.keys = keys)
    }
}

impl ClientConnection {
    /// Leaving the scope or `close()` stops the Run with a Checkpoint.
    /// `finish()` ends it.
    ///
    /// In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK
    /// installs no signal handler, and a signal the program does not handle
    /// ends it as a crash would (ADRs 0078, 0093).
    ///
    /// Starts a Run its program drives, and answers once it is started. A
    /// Run ID names the Run for good, and a start under one acts on what
    /// the Run index holds (ADR 0102): no such Run begins it, `new`; an
    /// interrupted Run, stopped, failed, or running with no live writer,
    /// resumes from its committed state at the next run epoch, `resumed`,
    /// as `run.resume` does; a finished Run is answered as it ended with no
    /// handler called, `ended`. A Run live with a writer, in this engine or
    /// another, fails with `run_in_use`; a Run started with other inputs or
    /// by another caller with `run_conflict` listing each difference; a Run
    /// the Run index lists whose state is missing or unreadable with
    /// `run_state_unavailable`, never starting afresh.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The start of a Run this Connection drives (`run.start`), which
    /// awaiting sends.
    pub fn start(&self) -> Start {
        crate::markers::warn_operation("run.start");
        Start::new(self.core().clone())
    }

    /// Shows each setting's effective value, the layer that set it and the
    /// layer that locked it, from the built-in defaults, the Operator
    /// policy, user configuration, the project configuration given and the
    /// run layer: the Connection's own settings with the run values given
    /// over them, a live Run's as it opened when `run_id` names one, or an
    /// open Session's over its Run's and Connection's when `session_id`
    /// names one; and lists the keys only the other Product honours as that
    /// Product's.
    ///
    /// What the Connection runs with (ADR 0083), as `config explain` shows
    /// it (`config.explain`), which awaiting asks: each setting, or those
    /// [`Query::keys`] names, with the origin that set it, the
    /// Connection's own settings over the project file it carries, which
    /// each Run it starts inherits. Once the Connection is closed it fails
    /// with `closed`.
    pub fn explain_settings(&self) -> Query<SettingsExplanation, ConfigExplainParams> {
        crate::markers::warn_operation(CONFIG_EXPLAIN.name);
        Query::new(
            self.sender(),
            self.redirect_slot(),
            CONFIG_EXPLAIN.name,
            Ok(ConfigExplainParams {
                project: self.project().cloned(),
                ..ConfigExplainParams::default()
            }),
        )
    }
}

/// C-SEND-SYNC: a Run's handles and its start move between threads, are
/// shared between them and outlive the borrow that made them (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    const fn send_static<T: Send + 'static>() {}
    send_sync_static::<Run>();
    send_sync_static::<crate::generated::handles::Page>();
    send_static::<Start>();
    send_static::<<Start as IntoFuture>::IntoFuture>();
};
