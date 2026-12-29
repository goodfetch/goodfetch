//! The `run.*` operations every Product carries (ADRs 0002, 0029, 0036,
//! 0102 and 0116): `run.start` begins a Run its program drives, or returns
//! the one its Run ID names; `run.finish` answers a Run's report once it
//! ended; `run.abort` stops it; `run.checkpoint` writes a Checkpoint;
//! `run.pause` and `run.migrate` checkpoint a Run and stop it, resumable;
//! `run.resume` takes the next run epoch of an interrupted Run and starts
//! its kind's driver again; `run.set_progress_message` sets the program's
//! own status line about its Run; `run.progress` and `run.report` read a
//! Run, through the engine that works it when that is another (ADR 0102).
//! Also the one translation of a start's, a Run's
//! or a setting's failure into its Error code, which a Product's own start,
//! such as Foxhound's `crawl.start`, answers with too.
//!
//! Size: one concern, the `run.*` handlers over the Run registry, a few
//! lines each, and the one failure translation they all answer through.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::PathBuf;

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::catalog::Operation;
use goodfetch_protocol::catalog::{Product, Setting, SettingScope};
use goodfetch_protocol::checkpoint::{
    CHECKPOINT_BEHIND, CHECKPOINT_INTERVAL, CheckpointBehindDetails, FILE_WRITE_FAILED,
    FileWriteFailedDetails, RUN_CHECKPOINT, RUN_MIGRATE, RUN_PAUSE, RUN_RESUME,
    RunCheckpointParams, RunMigrateParams, RunResumeParams, SESSION_BOUND_TO_MACHINE,
    SessionBoundToMachineDetails, WriteSide,
};
use goodfetch_protocol::connection::{StoppedBy, WaitedFor};
use goodfetch_protocol::entries::{
    STRICT_HTTP_RULE, operations_of, strict_http_browser_required_details,
};
use goodfetch_protocol::formats::Compatibility;
use goodfetch_protocol::group::{ErasureTarget, LEAD_UNREACHABLE};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{
    Checkpoint, EndingError, Lifecycle, RESOURCES_EXHAUSTED, Resource, ResourcesExhaustedDetails,
};
use goodfetch_protocol::run::{RESERVED_TAG_PREFIX, Tags};
use goodfetch_protocol::run::{
    RUN_ABORT, RUN_BUSY, RUN_CONFLICT, RUN_DISCARD, RUN_FINISH, RUN_ID_INVALID, RUN_ID_PATTERN,
    RUN_IN_USE, RUN_LIVE, RUN_NOT_FOUND, RUN_NOT_OWNED, RUN_SET_PROGRESS_MESSAGE, RUN_START,
    RUN_STATE_UNAVAILABLE, RUN_STOP, RUN_USAGE, RunAbortParams, RunConflictDetails,
    RunConflictReason, RunDetails, RunDiscarded, RunFinishParams, RunId, RunIdInvalidDetails,
    RunKind, RunLimit, RunParams, RunProgress, RunReport, RunSetProgressMessageParams,
    RunStartParams, RunStarted, RunStopParams, RunUsage, StartInput, StartedAs, StopReason,
};
use goodfetch_protocol::run::{
    RUN_INTERRUPTED, RUN_LIST, RUN_LIST_REPORT_LIMIT, RUN_PROGRESS_READ, RUN_REPORT,
    RunInterruptedDetails, RunList, RunListParams, RunListReport, RunProgressParams,
};
use goodfetch_protocol::run::{
    RUN_STATE_FILESYSTEM_UNSUPPORTED, RUN_STATE_LOCATION, RunStateFilesystemUnsupportedDetails,
};
use goodfetch_protocol::run::{Recording, RecordingMode};
use goodfetch_protocol::secret_reference::SecretReference;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use goodfetch_protocol::connection::{NOT_IN_PRODUCT, PERSON_REQUIRED, PersonRequiredDetails};
use goodfetch_protocol::daemon::{DAEMON_DRAINING, DaemonDrainingDetails};
use goodfetch_protocol::page::browser_host::BROWSER_HOST;
use goodfetch_protocol::plugin::{PLUGIN_CHANGED, PluginChangedDetails};
use goodfetch_protocol::secrets::{
    RUN_KEY_MISMATCH, RUN_STATE_KEY_REFERENCE, RunKeyMismatchDetails,
};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{
    CONSENT_HANDLING, CONSENT_ON_WALL, RunOrigin, SESSION_ALLOWED_SOURCES, SESSION_SOURCE,
    SETTING_NOT_APPLICABLE, SettingNotApplicableDetails, SettingsLayer, TIMEOUT_CLOSE, TIMEOUT_RUN,
};

use crate::call_error::{CallError, format_refusal, store_refusal};
use crate::composition::{CallContext, Handler};
use crate::deadline::Deadline;
use crate::product::Requested;
use crate::recipe::validate_manifest as validate_recipe_manifest;
use crate::run_identity::RunIdentity;
use crate::run_state::RunStateError;
use crate::runs::{
    Aborter, Behind, EndedBy, Ending, FixedSettingChanged, Forwarded, FromCheckpoint, ListError,
    RecordedResume, ReopenRedeclared, Resume, Resumed, RollbackBy, RunError, SafeStop, Start,
    StartError, Started, StopTimeout, StorageExhausted, UnsupportedFolder,
};
use crate::secrets::secret_error;
use crate::settings::{
    Opening, Resolved, ResumeSettings, RunRecipe, RunSettings, SessionSourcePolicy, SettingsError,
    check_scope, check_session_source_policy, split_connection_for_run,
    split_connection_for_staging,
};
use crate::settings_error::{run_origin, settings_error, settings_error_for_recipe};

pub mod accounts;
mod detached;
mod starts;

pub use detached::{InProgram, check_detached_resolved, client_start, client_start_preflight};

/// The minimal `run.*` handlers a Browser host serves beside Collie's page
/// handlers (ADRs 0022 and 0096): only starting, finishing and aborting its
/// ephemeral Session Run, with no Run index, Schedule or Daemon operations.
pub(crate) fn browser_host_handlers() -> [Handler; 3] {
    [
        Handler::new(&RUN_START, start),
        Handler::new(&RUN_FINISH, finish),
        Handler::new(&RUN_ABORT, abort),
    ]
}

/// The `run.*` handlers, and the starts of Runs with no handler in the
/// program.
pub(crate) fn handlers() -> [Handler; 16] {
    let [recipe_start, catalog_run_start] = starts::handlers();
    [
        Handler::new(&RUN_START, start),
        recipe_start,
        catalog_run_start,
        Handler::new(&RUN_FINISH, finish),
        Handler::new(&RUN_STOP, stop),
        Handler::new(&RUN_USAGE, usage),
        Handler::new(&RUN_ABORT, abort),
        Handler::new(&RUN_CHECKPOINT, checkpoint),
        Handler::new(&RUN_PAUSE, pause),
        Handler::new(&RUN_MIGRATE, migrate),
        Handler::new(&RUN_RESUME, resume),
        Handler::new(&RUN_SET_PROGRESS_MESSAGE, set_progress_message),
        Handler::new(&RUN_DISCARD, discard),
        Handler::new(&RUN_PROGRESS_READ, progress),
        Handler::new(&RUN_REPORT, report),
        Handler::new(&RUN_LIST, list),
    ]
}

/// How often a Run whose settings resolved as `resolved` writes a
/// Checkpoint, from `checkpoint.interval`.
pub fn checkpoint_interval(resolved: &Resolved) -> Option<std::time::Duration> {
    resolved.get(&CHECKPOINT_INTERVAL)
}

/// Reads a start's Run ID, refusing one that is not with `run_id_invalid`.
///
/// # Errors
///
/// `run_id_invalid` when `run_id` is no Run ID.
pub fn run_id(run_id: Option<&str>) -> Result<Option<RunId>, CallError> {
    run_id
        .map(|text| {
            RunId::parse(text).map_err(|reason| {
                CallError::new(
                    &RUN_ID_INVALID,
                    format!("`{text}` is not a Run ID: {reason}."),
                    &RunIdInvalidDetails {
                        pattern: RUN_ID_PATTERN.to_owned(),
                    },
                )
            })
        })
        .transpose()
}

/// Checks the tags a start from a Client gives its Run: the reserved tags
/// of a Schedule's run, [`goodfetch_protocol::run::SCHEDULER_TAGS`], are
/// the Daemon's scheduler's alone (ADR 0036), which starts its Runs
/// without a Client.
///
/// # Errors
///
/// `invalid_params` naming the first such tag.
fn client_tags(tags: &Tags) -> Result<(), CallError> {
    match tags.scheduler_reserved() {
        Some(tag) => Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "The tag `{tag}` is reserved for the Daemon's scheduler; tag the Run without the prefix `{RESERVED_TAG_PREFIX}`.",
                tag = tag.as_str()
            ),
        )),
        None => Ok(()),
    }
}

/// The Limits a start gives its Run (ADRs 0041, 0080 and 0102), which every
/// Product's start, `run.start` and Foxhound's `crawl.start`, applies alike:
/// checked before the Run starts, then given to it once it started.
#[derive(Debug)]
pub struct StartLimits(Vec<RunLimit>);

impl StartLimits {
    /// `given`, each checked as `usage.set` checks a Client's Limit, at
    /// most one per Usage kind and currency, and, when the start names the
    /// Run `run_id`, raising none of its Limits as they stand.
    ///
    /// # Errors
    ///
    /// `invalid_params` or `not_in_product` as `usage.set` refuses a
    /// Limit, `invalid_params` for two Limits on one Usage kind and
    /// currency, `limit_raise_refused` for a raise, and an internal error
    /// when the Usage ledger cannot be read.
    pub async fn checked(
        given: Vec<RunLimit>,
        run_id: Option<&RunId>,
        context: &CallContext,
    ) -> Result<Self, CallError> {
        let limits = crate::usage::run_limits(given, context)?;
        if let Some(run_id) = run_id {
            crate::usage::check_run_limits(run_id, &limits, context).await?;
        }
        Ok(Self(limits))
    }

    /// Gives them to the Run the start `started`: as the values it began
    /// with when the start began it, else lowering its Limits as ADR 0102
    /// says.
    ///
    /// # Errors
    ///
    /// `limit_raise_refused` when one raises a Limit that was lowered since
    /// the check, and an internal error when the Usage ledger cannot be
    /// written.
    pub async fn give(self, started: &RunStarted, context: &CallContext) -> Result<(), CallError> {
        let began = started.started_as == StartedAs::New;
        crate::usage::give_run_limits(&started.run_id, self.0, began, context).await
    }
}

/// The Error code a start's failure answers with.
pub fn start_error(error: StartError) -> CallError {
    match error {
        StartError::Conflict {
            run_id,
            differences,
        } => CallError::new(
            &RUN_CONFLICT,
            format!(
                "The Run ID `{run_id}` names a Run started with other inputs; start under another Run ID."
            ),
            &RunConflictDetails {
                run_id,
                differences,
                reason: None,
            },
        ),
        StartError::InUse { run_id, folder } => in_use(run_id, &folder),
        StartError::Live { run_id, folder } => running_here(run_id, &folder),
        StartError::FilesystemUnsupported(run_id, refused) => {
            filesystem_unsupported(run_id, &refused)
        }
        StartError::Unavailable {
            run_id,
            folder,
            error,
        } => CallError::new(
            &RUN_STATE_UNAVAILABLE,
            format!("The state of the Run `{run_id}` is unavailable: {error}"),
            &RunDetails {
                run_id,
                path: Some(folder.display().to_string()),
            },
        ),
        StartError::LimitReached(reached) => limit_reached(&reached),
        StartError::LimitNotUnderstood(limit) => limit_not_understood(*limit),
        StartError::LeadUnreachable(message) => {
            CallError::new(&LEAD_UNREACHABLE, message, &serde_json::json!({}))
        }
        StartError::Internal { message, .. } => internal(message),
        StartError::Format {
            format,
            found,
            compatibility,
            install,
        } => {
            let format = goodfetch_protocol::formats::FORMATS
                .iter()
                .find(|known| known.name == format)
                .copied()
                .unwrap_or(&goodfetch_protocol::formats::RUN_INDEX);
            match install {
                Some(install) => store_refusal(format, &found, &install),
                None => format_refusal(format, &found, compatibility),
            }
        }
        StartError::Draining { run_id } => draining(run_id),
        StartError::Discarding { run_id, folder } => discarding(run_id, &folder),
        StartError::ResourcesExhausted(exhausted) => storage_exhausted(&exhausted),
        StartError::Secret(error) => secret_error(&error),
        StartError::Stopped => stopped(),
        StartError::Refused(refused) => *refused,
        StartError::FixedSetting(changed) => changed.into(),
    }
}

pub use crate::runs::{limit_not_understood, limit_reached};

/// A run a draining Daemon refuses to start or resume (ADR 0049).
fn draining(run_id: Option<RunId>) -> CallError {
    CallError::new(
        &DAEMON_DRAINING,
        "The Daemon is draining on `SIGTERM` and takes no run; start or resume it on the Daemon that replaces this one.",
        &DaemonDrainingDetails {
            run_id: run_id.map(|run_id| run_id.to_string()),
        },
    )
}

/// Validates `own`, a Run's own `settings` at the Run scope, and returns
/// `(connection_settings, own_settings)` so [`Opening`] resolves trusted
/// Connection settings beneath per-call restrictions (ADR 0092).
///
/// # Errors
///
/// `setting_not_applicable` for a key outside the Run scope, and
/// `setting_unknown`, `setting_invalid` or `not_in_product` as reading
/// `own` refuses it.
pub fn run_opening_layers(
    own: &Map<String, Value>,
    context: &CallContext,
) -> Result<crate::settings::SplitSettings, CallError> {
    let engine = context.identity().product;
    let refused = |error: SettingsError| settings_error(&error, context);
    check_scope(own, SettingScope::Run, engine).map_err(refused)?;
    Ok((context.connection_settings().clone(), own.clone()))
}

/// Opens a Run's settings without a Recipe, with the supplied run layer
/// over the Connection's settings and the Client's project configuration.
///
/// # Errors
///
/// Returns the setting refusal for the caller's Product and surface.
///
/// # Cancel safety
///
/// Dropping the future leaves the Run's settings unresolved.
pub async fn open_run_settings(
    product: Product,
    settings: &Map<String, Value>,
    project: Option<goodfetch_protocol::settings::ProjectSettings>,
    context: &CallContext,
) -> Result<RunSettings, CallError> {
    let (connection_settings, run_settings) = run_opening_layers(settings, context)?;
    let (opened, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(product),
            project,
            recipe: None,
            connection_settings,
            connection_acting_for_model: context.connection_acts_for_model(),
            settings: run_settings,
            origin: Some(RunOrigin::Settings),
            registered: context.registered_settings().clone(),
            acting_for_model: context.acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(|error| settings_error(&error, context))?;
    Ok(opened)
}

/// `setting_not_applicable` for a start or a resume that changes a key
/// fixed for the Run's life (ADRs 0102 and 0120): only a new Run takes the
/// value.
impl From<FixedSettingChanged> for CallError {
    fn from(changed: FixedSettingChanged) -> Self {
        let FixedSettingChanged { run_id, key, layer } = changed;
        Self::new(
            &SETTING_NOT_APPLICABLE,
            format!(
                "The Run `{run_id}` began with another `{key}`, which is fixed for a Run's life: give the value it began with, or start a new Run under another Run ID to use this one."
            ),
            &SettingNotApplicableDetails {
                key: key.to_owned(),
                layer,
                fix: "a new Run".to_owned(),
            },
        )
    }
}

/// `resources_exhausted` for a Run whose filesystem is at the `critical`
/// storage level (ADR 0122): its folder, its free space and the setting,
/// with a fix that names the folder to free or the setting to lower.
fn storage_exhausted(exhausted: &StorageExhausted) -> CallError {
    let folder = exhausted.folder.display().to_string();
    let filesystem = &exhausted.filesystem;
    CallError::new(
        &RESOURCES_EXHAUSTED,
        format!(
            "The filesystem of `{folder}` has {} bytes free, below `storage.critical_free`: the Run `{}` cannot write there.",
            filesystem.free, exhausted.run_id
        ),
        &ResourcesExhaustedDetails {
            resource: Resource::Storage,
            run_id: Some(exhausted.run_id.clone()),
            path: Some(folder.clone()),
            free_bytes: Some(filesystem.free),
            limit: filesystem.limit.clone(),
            fix: format!(
                "Free space on the filesystem of `{folder}`, or lower `storage.critical_free`, then start the Run `{}` again.",
                exhausted.run_id
            ),
        },
    )
}

/// A failure only a bug in Goodfetch causes, such as a transition a Run's
/// table refuses, already logged at `error` (ADR 0128).
fn internal(message: String) -> CallError {
    CallError::protocol(
        goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
        message,
    )
}

fn stopped() -> CallError {
    CallError::protocol(
        goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
        "the engine's Runs have stopped",
    )
}

/// `session_bound_to_machine` for the Run `run_id` (ADR 0056).
fn bound_to_machine(run_id: RunId) -> CallError {
    CallError::new(
        &SESSION_BOUND_TO_MACHINE,
        format!(
            "The Run `{run_id}` is bound to the machine its Session source is on; resume it there, or serve its Session source through a Browser host."
        ),
        &SessionBoundToMachineDetails { run_id },
    )
}

/// `checkpoint_behind` for a Checkpoint behind the run file here (ADR
/// 0002's note of #2322).
fn checkpoint_behind(behind: Behind) -> CallError {
    let Behind {
        run_id,
        checkpoint,
        run_file,
    } = behind;
    CallError::new(
        &CHECKPOINT_BEHIND,
        format!(
            "The Checkpoint given stands behind the run file of the Run `{run_id}` on this machine, so resuming from it would lose the work done since; nothing was changed."
        ),
        &CheckpointBehindDetails {
            run_id,
            checkpoint,
            run_file,
            fix: "Resume without `checkpoint` to go on from the run file here, or pass `rollback` to replace it with the Checkpoint, as the Audit log records.".to_owned(),
        },
    )
}

/// `plugin_changed` for a third-party Plugin whose digest changed before a
/// resume without `--accept-plugin-change` (ADR 0033).
fn plugin_changed(changed: crate::runs::PluginChanged) -> CallError {
    CallError::new(
        &PLUGIN_CHANGED,
        format!(
            "The third-party Plugin `{}` recorded in Run `{}` changed digest since the Run used it, so the resume was refused rather than switching third-party code silently.",
            changed.plugin, changed.run_id
        ),
        &PluginChangedDetails {
            fix: format!(
                "Pass `--accept-plugin-change {}` on `run start` to accept the changed Plugin on resume, or restore `{}`.",
                changed.plugin, changed.recorded_digest
            ),
            run_id: changed.run_id,
            plugin: changed.plugin,
            recorded_digest: changed.recorded_digest,
            current_digest: changed.current_digest,
        },
    )
}

/// The Error code a Run's failure answers `context`'s call with.
fn missing_sdk_handler(run_id: &RunId, handler: &str) -> CallError {
    CallError::new(
        &goodfetch_protocol::settings::SETTING_INVALID,
        format!(
            "Run `{run_id}` used SDK handler `{handler}`, which is not registered on this Connection."
        ),
        &goodfetch_protocol::settings::SettingInvalidDetails {
            key: "handlers".to_owned(),
            layer: Some(goodfetch_protocol::settings::SettingsLayer::Run),
            reason: format!("missing SDK handler `{handler}` on resume"),
            limit: None,
            fix: Some(format!(
                "Register SDK handler `{handler}` on `connect()`, or install a Plugin named `{handler}`, before resuming Run `{run_id}`."
            )),
        },
    )
}

pub fn run_error(error: RunError, context: &CallContext) -> CallError {
    match error {
        RunError::NotFound(run_id) => CallError::new(
            &RUN_NOT_FOUND,
            format!("No Run has the Run ID `{run_id}`."),
            &RunDetails { run_id, path: None },
        ),
        RunError::Busy { run_id, folder } => CallError::new(
            &RUN_BUSY,
            format!(
                "Another engine writes the Run `{run_id}`, and the owner the Run index names did not answer that it took the action, which it may still be taking; try again later."
            ),
            &RunDetails {
                run_id,
                path: Some(folder.display().to_string()),
            },
        ),
        RunError::NotOwned(run_id) => CallError::new(
            &RUN_NOT_OWNED,
            format!("This engine does not own the Run `{run_id}`."),
            &RunDetails { run_id, path: None },
        ),
        RunError::NotInProduct { needs, .. } => {
            let (message, details) = context.identity().not_in_product(
                Requested::Name(context.operation().name),
                needs,
                false,
            );
            CallError::new(&NOT_IN_PRODUCT, message, &details)
        }
        RunError::InUse { run_id, folder } => in_use(run_id, &folder),
        RunError::Format {
            format,
            found,
            compatibility,
            install,
            ..
        } => run_format_error(format, &found, compatibility, install.as_deref()),
        RunError::ReopenRefused(refused) => *refused,
        RunError::BoundToMachine(run_id) => bound_to_machine(run_id),
        RunError::Behind(behind) => checkpoint_behind(behind),
        RunError::PluginChanged(changed) => plugin_changed(changed),
        RunError::MissingSdkHandler { run_id, handler } => missing_sdk_handler(&run_id, &handler),
        RunError::WriteFailed {
            run_id,
            folder,
            reason,
            os_code,
            message,
        } => file_write_failed(
            format!(
                "A Checkpoint of the Run `{run_id}` could not be written ({message}); free space where the engine keeps its Runs, or ask the Daemon's operator, then checkpoint again."
            ),
            &folder,
            reason,
            os_code,
        ),
        RunError::TraceWriteFailed {
            run_id,
            folder,
            reason,
            os_code,
            message,
        } => file_write_failed(
            format!(
                "A Run trace copy of the Run `{run_id}` could not be written ({message}); free space where the engine keeps its Runs, or ask the Daemon's operator, then copy the trace again."
            ),
            &folder,
            reason,
            os_code,
        ),
        RunError::FilesystemUnsupported(run_id, refused) => {
            filesystem_unsupported(run_id, &refused)
        }
        RunError::Unavailable {
            run_id,
            folder,
            error,
        } => state_unavailable(run_id, &folder, &error),
        RunError::Internal { message, .. } => internal(message),
        RunError::Draining(run_id) => draining(Some(run_id)),
        RunError::Secret { error, .. } => secret_error(&error),
        RunError::KeyMismatch {
            run_id,
            reference,
            wrapped_by,
        } => key_mismatch(run_id, &reference, wrapped_by),
        RunError::ResourcesExhausted(exhausted) => storage_exhausted(&exhausted),
        RunError::Live(run_id) => live(run_id, context.operation().name),
        RunError::Interrupted(run_id) => interrupted(run_id),
        RunError::Discarding { run_id, folder } => discarding(run_id, &folder),
        RunError::Forwarded(failure) => forwarded(*failure),
        RunError::ContinuityMismatch { run_id, reason } => continuity_mismatch(run_id, reason),
        RunError::FixedSetting(changed) => changed.into(),
        RunError::Stopped => stopped(),
    }
}

fn continuity_mismatch(run_id: RunId, reason: RunConflictReason) -> CallError {
    let message = match reason {
        RunConflictReason::RunReplaced => format!(
            "The Run ID `{run_id}` now names a different Run instance; select the Run again before stopping it."
        ),
        RunConflictReason::ContinuityUnproved => format!(
            "Continuity of the Run `{run_id}` could not be proved; select the Run again before stopping it."
        ),
        _ => format!(
            "Continuity verification failed for the Run `{run_id}`; select the Run again before stopping it."
        ),
    };
    CallError::new(
        &RUN_CONFLICT,
        message,
        &RunConflictDetails {
            run_id,
            differences: Vec::new(),
            reason: Some(reason),
        },
    )
}

/// Refusal for a run-file or install-store format mismatch.
fn run_format_error(
    format: &str,
    found: &str,
    compatibility: Compatibility,
    install: Option<&str>,
) -> CallError {
    let format = goodfetch_protocol::formats::FORMATS
        .iter()
        .find(|known| known.name == format)
        .copied()
        .unwrap_or(&goodfetch_protocol::formats::RUN_STATE);
    match install {
        Some(install) => store_refusal(format, found, install),
        None => format_refusal(format, found, compatibility),
    }
}

/// `file_write_failed` on the engine side for `folder`.
fn file_write_failed(
    message: String,
    folder: &std::path::Path,
    reason: &str,
    os_code: Option<&str>,
) -> CallError {
    CallError::new(
        &FILE_WRITE_FAILED,
        message,
        &FileWriteFailedDetails::before_replacement(
            reason,
            os_code.map(str::to_owned),
            Some(folder.display().to_string()),
            WriteSide::Engine,
        ),
    )
}

/// `run_state_unavailable`: the state of `run_id` in `folder` failed with
/// `error`.
pub fn state_unavailable(run_id: RunId, folder: &std::path::Path, error: &str) -> CallError {
    CallError::new(
        &RUN_STATE_UNAVAILABLE,
        format!("The state of the Run `{run_id}` is unavailable: {error}"),
        &RunDetails {
            run_id,
            path: Some(folder.display().to_string()),
        },
    )
}

/// The Error code `context`'s call answers with once writing `run`'s
/// state failed with `error`: the Run is unavailable.
pub(crate) fn unwritten(
    run: &RunIdentity,
    error: &RunStateError,
    context: &CallContext,
) -> CallError {
    run_error(
        RunError::Unavailable {
            run_id: run.id().clone(),
            folder: run.folder().to_owned(),
            error: error.to_string(),
        },
        context,
    )
}

/// `run_in_use`: another engine writes the Run `run_id` in `folder`.
fn in_use(run_id: RunId, folder: &std::path::Path) -> CallError {
    CallError::new(
        &RUN_IN_USE,
        format!("Another engine writes the Run `{run_id}`."),
        &RunDetails {
            run_id,
            path: Some(folder.display().to_string()),
        },
    )
}

/// `run_state_filesystem_unsupported`: the folder of `run_id` is on a
/// filesystem the engine keeps no run state on (ADR 0049).
fn filesystem_unsupported(run_id: RunId, refused: &UnsupportedFolder) -> CallError {
    CallError::new(
        &RUN_STATE_FILESYSTEM_UNSUPPORTED,
        format!(
            "The folder of the Run `{run_id}` is on {}, whose locking SQLite cannot rely on, so the engine keeps no run state there.",
            refused.found
        ),
        &RunStateFilesystemUnsupportedDetails {
            run_id,
            path: refused.folder.display().to_string(),
            filesystem: refused.filesystem,
            fix: format!(
                "Set `{}` to a folder on a local disk or a block volume, such as EBS, a Persistent Disk or an Azure managed disk.",
                RUN_STATE_LOCATION.name
            ),
        },
    )
}

/// The failure the owner of a Run answered a forwarded call with.
fn forwarded(failure: goodfetch_protocol::jsonrpc::ErrorObject) -> CallError {
    match goodfetch_protocol::entries::error_code(&failure.data.code) {
        Some(definition) => CallError::new(definition, failure.message, &failure.data.details),
        None => internal(format!("{}: {}", failure.data.code, failure.message)),
    }
}

/// `run_in_use`: this engine discards the Run `run_id`, holding its lock.
fn discarding(run_id: RunId, folder: &std::path::Path) -> CallError {
    CallError::new(
        &RUN_IN_USE,
        format!(
            "This engine is discarding the Run `{run_id}`; once the discard ends, the Run is gone."
        ),
        &RunDetails {
            run_id,
            path: Some(folder.display().to_string()),
        },
    )
}

/// `run_interrupted`: `run_id` has no live writer and has not ended.
fn interrupted(run_id: RunId) -> CallError {
    CallError::new(
        &RUN_INTERRUPTED,
        format!("The Run `{run_id}` has no live writer and has not ended, so it has no report."),
        &RunInterruptedDetails {
            fix: format!("Start the Run with its Run ID `{run_id}` to resume it."),
            run_id,
        },
    )
}

/// Forwards `operation` with `params` of the Run `run_id` to the engine that
/// works it, when that is another engine (ADRs 0031 and 0102): its answer, or
/// `None` for the caller to go on here (from the Run's committed state for
/// reads, or lock-checked local handling for actions like `run.checkpoint`).
///
/// # Errors
///
/// The failure the owner answered, or `engine_stopped` if the registry stopped.
///
/// # Cancel safety
///
/// Dropping the future stops waiting; the owner may still complete the
/// forwarded read or live action.
pub async fn through_owner<R: DeserializeOwned>(
    context: &CallContext,
    operation: &'static Operation,
    run_id: &RunId,
    params: &impl Serialize,
) -> Result<Option<R>, CallError> {
    let (needs, params) = owner_call(operation, params);
    let answer = context
        .runs()
        .through_owner(run_id, needs, operation.name, params)
        .await
        .map_err(|error| run_error(error, context))?;
    decode_owner_answer(operation.name, answer)
}

/// As [`through_owner`], for a live action (such as `run.pause`) that must
/// answer `run_busy` rather than falling back to local state when another
/// engine keeps the Run's writer lock and did not answer.
async fn through_owner_or_busy<R: DeserializeOwned>(
    context: &CallContext,
    operation: &'static Operation,
    run_id: &RunId,
    params: &impl Serialize,
) -> Result<Option<R>, CallError> {
    let (needs, params) = owner_call(operation, params);
    let answer = context
        .runs()
        .through_owner_or_busy(run_id, needs, operation.name, params)
        .await
        .map_err(|error| run_error(error, context))?;
    decode_owner_answer(operation.name, answer)
}

fn owner_call(operation: &'static Operation, params: &impl Serialize) -> (Product, Value) {
    let needs = if operations_of(Product::Collie).any(|known| known.name == operation.name) {
        Product::Collie
    } else {
        Product::Foxhound
    };
    let params = serde_json::to_value(params).expect("invariant: params encode");
    (needs, params)
}

fn decode_owner_answer<R: DeserializeOwned>(
    operation: &str,
    answer: Option<Value>,
) -> Result<Option<R>, CallError> {
    answer
        .map(|answer| {
            serde_json::from_value(answer).map_err(|error| {
                internal(format!(
                    "the Run's owner answered `{operation}` with no value of its result: {error}",
                ))
            })
        })
        .transpose()
}

async fn progress(
    params: RunProgressParams,
    context: CallContext,
) -> Result<RunProgress, CallError> {
    if let Some(answer) =
        through_owner(&context, &RUN_PROGRESS_READ, &params.run_id, &params).await?
    {
        return Ok(answer);
    }
    context
        .runs()
        .progress(params.run_id, params.after)
        .await
        .map_err(|error| run_error(error, &context))
}

async fn list(mut params: RunListParams, context: CallContext) -> Result<RunList, CallError> {
    if params.include_report {
        context.check_operation_authority(&RUN_REPORT)?;
        if params.run_ids.is_empty() || params.run_ids.len() > RUN_LIST_REPORT_LIMIT {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "`include_report` requires between 1 and {RUN_LIST_REPORT_LIMIT} `run_ids` (got {}).",
                    params.run_ids.len()
                ),
            ));
        }
        let mut seen = HashSet::with_capacity(params.run_ids.len());
        params.run_ids.retain(|id| seen.insert(id.clone()));
    }
    let include_report = params.include_report;
    let runs = match context.runs().list(params).await {
        Ok(runs) => runs,
        Err(ListError::Stopped) => return Err(stopped()),
        Err(ListError::Format {
            format,
            found,
            compatibility,
            install,
        }) => {
            let format = goodfetch_protocol::formats::FORMATS
                .iter()
                .find(|known| known.name == format)
                .copied()
                .unwrap_or(&goodfetch_protocol::formats::RUN_INDEX);
            return Err(match install {
                Some(install) => store_refusal(format, &found, &install),
                None => format_refusal(format, &found, compatibility),
            });
        }
        Err(error @ ListError::Unreadable(_)) => return Err(internal(error.to_string())),
    };
    if !include_report {
        return Ok(RunList {
            runs,
            reports: BTreeMap::new(),
        });
    }
    let mut reports = BTreeMap::new();
    for row in &runs {
        if row.lifecycle == Lifecycle::Running {
            continue;
        }
        match context.runs().ended_report_now(row.run_id.clone()).await {
            Ok(Some(report)) => {
                reports.insert(
                    row.run_id.clone(),
                    RunListReport::Available {
                        report: Box::new(report),
                    },
                );
            }
            Ok(None) => {}
            Err(RunError::Stopped) => return Err(stopped()),
            Err(error) => {
                let error = run_error(error, &context).to_error_object_in(context.form());
                reports.insert(row.run_id.clone(), RunListReport::Unavailable { error });
            }
        }
    }
    Ok(RunList { runs, reports })
}

async fn report(params: RunParams, context: CallContext) -> Result<RunReport, CallError> {
    if let Some(answer) = through_owner(&context, &RUN_REPORT, &params.run_id, &params).await? {
        return Ok(answer);
    }
    context
        .runs()
        .report(params.run_id)
        .await
        .map_err(|error| run_error(error, &context))
}

/// `run_in_use`: this engine runs `run_id` already, so a start or resume
/// under its ID does not take it over (ADR 0102).
fn running_here(run_id: RunId, folder: &std::path::Path) -> CallError {
    CallError::new(
        &RUN_IN_USE,
        format!(
            "This engine runs the Run `{run_id}` already; wait for its end, or stop it with `run.stop`, then start it again."
        ),
        &RunDetails {
            run_id,
            path: Some(folder.display().to_string()),
        },
    )
}

/// `run_live`: this engine still runs `run_id`, so the call `operation`,
/// a discard or an erase, does not write it.
fn live(run_id: RunId, operation: &str) -> CallError {
    CallError::new(
        &RUN_LIVE,
        format!(
            "This engine still runs the Run `{run_id}`; stop it with `run.stop` or `run.abort`, or let it finish, then call `{operation}` again."
        ),
        &RunDetails { run_id, path: None },
    )
}

/// `run_key_mismatch`: the key-encryption key `reference` does not open
/// the data key of `run_id`, which the key `wrapped_by` names wrapped.
fn key_mismatch(run_id: RunId, reference: &SecretReference, wrapped_by: String) -> CallError {
    CallError::new(
        &RUN_KEY_MISMATCH,
        format!(
            "The key-encryption key `{reference}` does not open the data key of the Run `{run_id}`, which `{wrapped_by}` wrapped where the Run began."
        ),
        &RunKeyMismatchDetails {
            run_id,
            setting: RUN_STATE_KEY_REFERENCE.name.to_owned(),
            reference: reference.to_string(),
            wrapped_by,
            fix: format!(
                "Set `{}` to a Secret reference that gives the key that wrapped it, in project configuration or configuration, then resume again.",
                RUN_STATE_KEY_REFERENCE.name
            ),
        },
    )
}

/// Refuses a Collie Run or a Collie-named Recipe run (on either engine) whose
/// explicit `plugins` setting (Recipe manifest or Run/Connection settings; never
/// shared Operator policy, user, group-member, or project configuration files
/// per ADRs 0087 and 0098) names an installed Plugin whose kinds are all outside
/// Collie (such as a Foxhound Sink or Fetch backend Plugin) with
/// `not_in_product`, leaving the shared Plugin store untouched (ADRs 0094, 0096
/// and 0098; issue 928).
async fn check_run_plugins_in_product(
    resolved: &crate::settings::Resolved,
    recipe: Option<&RunRecipe>,
    context: &CallContext,
) -> Result<(), CallError> {
    let effective_product = recipe.map_or(context.identity().product, |recipe| recipe.product);
    if effective_product == Product::Foxhound {
        return Ok(());
    }
    let names: Vec<String> = match resolved.value(&goodfetch_protocol::plugin::settings::PLUGINS) {
        Value::Object(plugins) => plugins
            .keys()
            .filter(|name| {
                matches!(
                    resolved.entry_layer(&goodfetch_protocol::plugin::settings::PLUGINS, name),
                    Some(SettingsLayer::Recipe | SettingsLayer::Run)
                )
            })
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    if names.is_empty() {
        return Ok(());
    }
    let folder = context.engine().home().plugins();
    let blocking = context.engine().owner().blocking_threads();
    let refused = blocking
        .run(move || {
            for name in names {
                if let Some(kinds) = crate::plugin_kinds::run_plugins::unsupported_only_kinds(
                    folder.clone(),
                    &name,
                    effective_product,
                ) {
                    return Some((name, kinds));
                }
            }
            None
        })
        .await;
    if let Some((name, kinds)) = refused {
        return Err(crate::plugin_kinds::run_plugins::plugin_not_in_product(
            context.identity(),
            context.behind_gateway(),
            &name,
            &kinds,
            recipe,
        ));
    }
    Ok(())
}

/// Checks that `content.extractor`, when resolved to a non-built-in name on
/// `run.start`, names either an installed Extractor Plugin or an SDK handler
/// registered on this Connection (ADR 0104).
async fn check_run_extractor_known(
    resolved: &crate::settings::Resolved,
    context: &CallContext,
) -> Result<(), CallError> {
    let resolved = resolved.clone();
    let handlers = context.sdk_handlers().clone();
    let store = crate::plugin_store::PluginStore::new(context.engine().home().plugins());
    context
        .engine()
        .owner()
        .blocking(move || crate::sdk_handlers::check_extractor_known(&resolved, &handlers, &store))
        .await
}

fn check_accept_plugin_change_surface(
    accept_plugin_change: &[String],
    context: &CallContext,
) -> Result<(), CallError> {
    if !accept_plugin_change.is_empty() && context.acts_for_model() {
        let executable = context.identity().product.executable_name();
        return Err(CallError::new(
            &PERSON_REQUIRED,
            "`accept_plugin_change` is kept off agent surfaces: accept a third-party Plugin change as a person or from your program.",
            &PersonRequiredDetails {
                fix: format!(
                    "Run `{executable} run start --run-id <id> --accept-plugin-change <name>` as a person."
                ),
            },
        ));
    }
    Ok(())
}

/// Builds ADR 0056's [`SessionSourcePolicy`] from `resolved` settings and
/// the calling `context`.
#[must_use]
pub fn session_source_policy(
    resolved: &Resolved,
    context: &CallContext,
    acting_for_model_or_recipe: bool,
    for_import: bool,
) -> SessionSourcePolicy {
    let allowed_sources = resolved
        .value(&SESSION_ALLOWED_SOURCES)
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|entry| entry.as_str().map(str::to_owned))
                .collect()
        });
    let browser_host_served = !for_import
        && resolved
            .effective(&BROWSER_HOST)
            .is_some_and(|effective| !effective.value.is_null());
    SessionSourcePolicy {
        daemon_with_accounts: context.serves_accounts()
            || context.engine().in_group()
            || (!context.is_daemon() && context.exposed()),
        allowed_sources,
        browser_host_served,
        require_cdp_url_domains: acting_for_model_or_recipe || for_import,
    }
}

/// Checks `resolved`'s effective `session.source`, when set, against ADR
/// 0056's rules for `context` where a Run starts (whichever Client started it).
///
/// # Errors
///
/// `setting_invalid`, `setting_not_applicable`, or `setting_locked`, each
/// naming its fix.
pub fn check_run_session_source(
    resolved: &Resolved,
    context: &CallContext,
) -> Result<(), CallError> {
    let Some(effective) = resolved.effective(&SESSION_SOURCE) else {
        return Ok(());
    };
    if effective.value.is_null() {
        return Ok(());
    }
    let Ok(source) = serde_json::from_value::<SessionSource>(effective.value.clone()) else {
        return Ok(());
    };
    let acting_for_model_or_recipe =
        effective.for_model || context.acts_for_model() || resolved.recipe_run();
    let policy = session_source_policy(resolved, context, acting_for_model_or_recipe, false);
    check_session_source_policy(&source, effective.layer, &policy)
        .map_err(|error| settings_error(&error, context))
}

async fn open_collie_run_settings(
    project: Option<goodfetch_protocol::settings::ProjectSettings>,
    recipe: Option<goodfetch_protocol::recipe::RecipeManifest>,
    raw_settings: &serde_json::Map<String, serde_json::Value>,
    context: &CallContext,
) -> Result<crate::settings::RunSettings, CallError> {
    let engine = context.identity().product;
    let run_recipe = recipe.as_ref().map(|manifest| RunRecipe {
        name: manifest.name.clone(),
        product: manifest.product,
    });
    let run_product = recipe
        .as_ref()
        .map_or(Product::Collie, |manifest| manifest.product);
    let refused =
        |error: SettingsError| settings_error_for_recipe(&error, run_recipe.as_ref(), context);
    check_scope(raw_settings, SettingScope::Run, engine).map_err(refused)?;
    let (connection_settings, collie_settings, inherited_unapplied) = split_connection_for_run(
        context.connection_settings(),
        raw_settings,
        engine,
        run_product,
    )
    .map_err(refused)?;
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(run_product),
            project,
            recipe: recipe.clone(),
            connection_settings,
            connection_acting_for_model: context.connection_acts_for_model(),
            settings: collie_settings,
            origin: Some(run_origin(context.surface())),
            registered: context.registered_settings().clone(),
            acting_for_model: context.acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(refused)?;
    let settings = settings.with_unapplied(inherited_unapplied);
    check_run_session_source(settings.resolved(), context)?;
    check_run_plugins_in_product(settings.resolved(), run_recipe.as_ref(), context).await?;
    check_run_extractor_known(settings.resolved(), context).await?;
    refuse_strict_http_run_conflicts(settings.resolved())?;
    Ok(settings)
}

/// Builds a `browser_required` [`CallError`] for a browser operation refused
/// because `fetch.strict_http` is enabled on the Run (Spec #4754 / #4850;
/// ADR 0087).
#[must_use]
pub fn strict_http_browser_required(call: &str) -> CallError {
    let (message, details) = strict_http_browser_required_details(call);
    CallError::new(STRICT_HTTP_RULE.browser_required, message, &details)
}

/// Whether `source` requires launching or attaching to a browser.
#[must_use]
pub fn source_requires_browser(source: &SessionSource) -> bool {
    match source {
        SessionSource::ProfileDirectory { .. }
        | SessionSource::InstalledBrowser { .. }
        | SessionSource::RunningBrowser { .. }
        | SessionSource::CdpUrl { .. } => true,
        SessionSource::SavedIdentity { .. }
        | SessionSource::StateFile { .. }
        | SessionSource::CookieHeader { .. } => false,
    }
}

/// The setting and remedy for one conflict with strict HTTP. Each scope
/// supplies the explanation for its own value, including any Label name.
pub struct StrictHttpConflict {
    setting: &'static Setting,
    fix: &'static str,
}

impl StrictHttpConflict {
    const CONSENT: Self = Self {
        setting: &CONSENT_HANDLING,
        fix: "`consent.handling: off` or `fetch.strict_http: false`",
    };
    const ON_WALL: Self = Self {
        setting: &CONSENT_ON_WALL,
        fix: "`consent.on_wall: report` or `fetch.strict_http: false`",
    };
    const TIER_RACE: Self = Self {
        setting: STRICT_HTTP_RULE.tier_race,
        fix: "`fetch.tier_race: false` or `fetch.strict_http: false`",
    };
    const LIGHT_BROWSER: Self = Self {
        setting: STRICT_HTTP_RULE.light_browser,
        fix: "`fetch.light_browser: false` or `fetch.strict_http: false`",
    };
    /// A browser-backed value of `fetch.tier`.
    pub const TIER: Self = Self {
        setting: STRICT_HTTP_RULE.tier,
        fix: "`fetch.tier: http` or `fetch.strict_http: false`",
    };
    /// A browser-backed value of `fetch.http_from`.
    pub const HTTP_FROM: Self = Self {
        setting: STRICT_HTTP_RULE.http_from,
        fix: "`fetch.http_from: learned` or `fetch.strict_http: false`",
    };
    /// A browser-backed value of `session.source`.
    pub const SOURCE: Self = Self {
        setting: &SESSION_SOURCE,
        fix: "`fetch.strict_http: false` or remove the browser `session.source`",
    };
    /// A browser-backed value of `session.pool.sources`.
    pub const POOL_SOURCES: Self = Self {
        setting: STRICT_HTTP_RULE.pool_sources,
        fix: "`fetch.strict_http: false` or remove the browser `session.pool.sources` entry",
    };

    fn in_run(&self, settings: &Resolved, conflict: impl std::fmt::Display) -> CallError {
        let layer = settings
            .effective(self.setting)
            .or_else(|| settings.effective(STRICT_HTTP_RULE.setting))
            .map_or(SettingsLayer::Run, |effective| effective.layer);
        self.at(layer, conflict)
    }

    /// Report a strict HTTP refusal at the layer that set the conflicting value.
    #[must_use]
    pub fn at(&self, layer: SettingsLayer, conflict: impl std::fmt::Display) -> CallError {
        CallError::new(
            &SETTING_NOT_APPLICABLE,
            format!("`fetch.strict_http` prohibits browser work, which conflicts with {conflict}"),
            &SettingNotApplicableDetails {
                key: self.setting.name.to_owned(),
                layer,
                fix: self.fix.to_owned(),
            },
        )
    }
}

/// Rejects any Run-level resolved setting that requires a browser when
/// `fetch.strict_http` is enabled (Spec #4754 / #4850; ADR 0048). No-op when
/// `fetch.strict_http` is off (including plain `Product::Collie` Runs).
///
/// # Errors
///
/// `setting_not_applicable` naming the conflicting setting key.
pub fn refuse_strict_http_run_conflicts(settings: &Resolved) -> Result<(), CallError> {
    if !settings.is_strict_http() {
        return Ok(());
    }
    let consent = settings.get::<&str>(StrictHttpConflict::CONSENT.setting);
    if consent != "off" {
        return Err(StrictHttpConflict::CONSENT.in_run(
            settings,
            format_args!(
                "`consent.handling: {consent}` (the consent prompt runner and wall test require a browser, and strict HTTP never weakens consent policy): set `consent.handling: off` where authorized, or disable `fetch.strict_http`."
            ),
        ));
    }
    let on_wall = settings.get::<&str>(StrictHttpConflict::ON_WALL.setting);
    if on_wall != "report" {
        return Err(StrictHttpConflict::ON_WALL.in_run(
            settings,
            format_args!(
                "`consent.on_wall: {on_wall}`: set `consent.on_wall: report` or disable `fetch.strict_http`."
            ),
        ));
    }
    if settings.get::<bool>(StrictHttpConflict::TIER_RACE.setting) {
        return Err(StrictHttpConflict::TIER_RACE.in_run(
            settings,
            "`fetch.tier_race: true`: switch `fetch.tier_race` off or disable `fetch.strict_http`.",
        ));
    }
    if settings.get::<bool>(StrictHttpConflict::LIGHT_BROWSER.setting) {
        return Err(StrictHttpConflict::LIGHT_BROWSER.in_run(
            settings,
            "`fetch.light_browser: true`: switch `fetch.light_browser` off or disable `fetch.strict_http`.",
        ));
    }
    if let Some(effective) = settings.effective(StrictHttpConflict::TIER.setting)
        && let Some(tier) = effective.value.as_str()
        && tier != "auto"
        && tier != "http"
    {
        return Err(StrictHttpConflict::TIER.at(
            effective.layer,
            format_args!(
                "the Run's `fetch.tier: {tier}`: set `fetch.tier` to `http` or `auto`, or disable `fetch.strict_http`."
            ),
        ));
    }
    if settings.get::<&str>(StrictHttpConflict::HTTP_FROM.setting) == "browser" {
        return Err(StrictHttpConflict::HTTP_FROM.in_run(
            settings,
            "`fetch.http_from: browser`: leave `fetch.http_from` at `learned`/`transport` or disable `fetch.strict_http`.",
        ));
    }
    refuse_strict_http_session_sources(settings)
}

fn refuse_strict_http_session_sources(settings: &Resolved) -> Result<(), CallError> {
    if let Some(effective) = settings.effective(StrictHttpConflict::SOURCE.setting)
        && let Ok(Some(source)) =
            serde_json::from_value::<Option<SessionSource>>(effective.value.clone())
        && source_requires_browser(&source)
    {
        return Err(StrictHttpConflict::SOURCE.at(
            effective.layer,
            "a browser-backed `session.source`: unset `session.source` or disable `fetch.strict_http`.",
        ));
    }
    if let Some(effective) = settings.effective(StrictHttpConflict::POOL_SOURCES.setting)
        && let Ok(sources) = serde_json::from_value::<Vec<SessionSource>>(effective.value.clone())
        && sources.iter().any(source_requires_browser)
    {
        return Err(StrictHttpConflict::POOL_SOURCES.at(
            effective.layer,
            "a browser-backed entry in `session.pool.sources`: remove browser sources or disable `fetch.strict_http`.",
        ));
    }
    Ok(())
}

async fn start(params: RunStartParams, context: CallContext) -> Result<RunStarted, CallError> {
    check_accept_plugin_change_surface(&params.accept_plugin_change, &context)?;
    if let Some(manifest) = &params.recipe {
        validate_recipe_manifest(manifest)?;
    }
    let run_id = run_id(params.run_id.as_deref())?;
    client_tags(&params.tags)?;
    // A `timeout` of 0 is refused before any Run starts; one given is the
    // Run's `timeout.run`, over what its settings say (ADR 0080).
    let given_timeout = params
        .timeout
        .map(|given| {
            given
                .map(|millis| Deadline::argument(&TIMEOUT_RUN, millis).map(|own| own.duration()))
                .transpose()
        })
        .transpose()?;
    let recording_mode = params.recording.clone();
    let recording_bytes = params.recording_bytes;
    let limits = StartLimits::checked(params.limits, run_id.as_ref(), &context).await?;
    let run_product = params
        .recipe
        .as_ref()
        .map_or(Product::Collie, |manifest| manifest.product);
    let recipe_ref = params.recipe.clone();
    let settings =
        open_collie_run_settings(params.project, params.recipe, &params.settings, &context).await?;
    let prepared = prepare_recording(
        recording_mode.as_ref(),
        recording_bytes.as_deref(),
        settings.resolved(),
        None,
        &context,
    )
    .await?;
    let inputs = start_inputs(
        params.plan,
        prepared.recording_input().cloned(),
        recipe_ref.as_ref(),
    );
    let timeout = given_timeout.unwrap_or_else(|| settings.resolved().get(&TIMEOUT_RUN));
    let started = context
        .runs()
        .start(Start {
            run_id,
            tags: params.tags,
            kind: RunKind::Collie,
            needs: run_product,
            inputs,
            ended_by: EndedBy::Finish,
            initialize: None,
            policy_version: settings.resolved().policy_version().map(str::to_owned),
            weakened: settings.resolved().weakened(),
            binding: None,
            clean_up_digest: None,
            checkpoint_interval: checkpoint_interval(settings.resolved()),
            timeout,
            settings: Some(settings.clone()),
            detached: false,
        })
        .await
        .map_err(start_error)?;
    let started = match started {
        Started::New(run) => {
            let started = RunStarted {
                run_id: run.identity.id().clone(),
                started_as: StartedAs::New,
                lifecycle: goodfetch_protocol::run::Lifecycle::Running,
                needs: run_product,
            };
            install_start_limits_or_fail(&run, &started, limits, &context).await?;
            prepared.attach(&context, run.identity.id(), false, Some(run.state.clone()));
            started
        }
        // The resumed Run counts its timeout on a fresh clock (ADR 0102).
        Started::Interrupted(run_id) => {
            resume_run(
                &context,
                None,
                ResumeSource::Start(Box::new(StartResume {
                    run_id,
                    settings,
                    timeout,
                    redeclared: ReopenRedeclared::ALL,
                    detached: false,
                    recorded: None,
                    recording: prepared,
                    limits,
                })),
                params.accept_plugin_change,
            )
            .await?
        }
        Started::Ended(ended) => {
            limits.give(&ended, &context).await?;
            ended
        }
    };
    Ok(started)
}

/// Prepared Response recording state shared across Collie and Foxhound Run
/// starts and resumes (ADR 0105, #4868): owns replay-vs-record mode selection,
/// Base64 decoding, `strict_replay` validation and digest pinning,
/// `StartInput::Recording` JSON encoding, software header formatting, and
/// attachment onto the engine's `Recordings` table.
pub struct PreparedRecording {
    replayed: Option<crate::response_recording::Replayed>,
    record_path: Option<String>,
    recording_input: Option<Value>,
    strict_input: Option<crate::response_recording::StrictRecordingInput>,
    software: String,
}

/// Opens a Response recording for replay from Base64-encoded bytes (when sent
/// from a remote Client, preserving `recording_path` metadata even for
/// zero-byte archives per ADR 0105) or from `recording_path` on the engine's
/// machine.
///
/// # Errors
///
/// Returns `recording_invalid` when `recording_bytes` is invalid Base64 or when
/// reading, decoding, or parsing the WARC recording fails.
///
/// # Cancel safety
///
/// Read-only decode and blocking WARC parse; dropping the future attaches
/// nothing to any Run.
pub async fn open_replay_bytes_or_path(
    recording_path: &str,
    recording_bytes: Option<&str>,
    settings: &Resolved,
    context: &CallContext,
) -> Result<crate::response_recording::Replayed, CallError> {
    if let Some(encoded) = recording_bytes {
        let bytes = data_encoding::BASE64
            .decode(encoded.as_bytes())
            .map_err(|error| {
                crate::response_recording::recording_invalid_error(
                    recording_path,
                    format!("invalid base64 recording bytes: {error}"),
                )
            })?;
        return context
            .engine()
            .open_replay_bytes(recording_path, bytes::Bytes::from(bytes), settings)
            .await;
    }
    context.engine().open_replay(recording_path, settings).await
}

/// Validates a `strict_replay` Run's effective settings, Plugins, callbacks,
/// and endpoint exposure using `context` and returns its canonical
/// `restrictions_fingerprint` SHA-256 hex digest (#4868).
///
/// # Errors
///
/// Returns `replay_not_allowed` with structured details naming the first
/// incompatible setting, service, layer, and fix.
///
/// # Cancel safety
///
/// Read-only inspection of Connection SDK handlers and installed Plugin
/// manifests; dropping the future before completion mutates nothing.
pub async fn validate_strict_replay_for_context(
    settings: &crate::settings::Resolved,
    allow_remote_transfer: bool,
    checkpoint: Option<&str>,
    context: &CallContext,
) -> Result<String, CallError> {
    let sdk_handlers = context.runs().sdk_handlers().await;
    let plugin_store = crate::plugin_store::PluginStore::new(context.engine().home().plugins());
    crate::response_recording::validate_strict_replay(
        &crate::response_recording::StrictReplayContext {
            resolved: settings,
            exposed: context.exposed(),
            allow_remote_transfer,
            checkpoint,
            plugin_store: &plugin_store,
            sandbox_probe: context.engine().sandbox_probe(),
            sdk_handlers: sdk_handlers
                .as_ref()
                .map(crate::plugin_kinds::SdkHandlers::declared),
            owner: context.engine().owner(),
        },
    )
    .await
}

/// Verifies a persisted `strict_replay` `StartInput::Recording` JSON value on
/// resume: validates effective settings against every outbound service, checks
/// unchanged `restrictions_fingerprint`, re-opens the local archive, and checks
/// unchanged `archive_sha256` before starting any work (#4868).
///
/// # Errors
///
/// Returns `recording_invalid` if the persisted record is malformed or the
/// archive cannot be read, `replay_not_allowed` if effective settings include
/// an incompatible service, or `run_conflict` if the restrictions fingerprint
/// or archive digest changed since the Run started.
///
/// # Cancel safety
///
/// Read-only validation and local archive opening; dropping the future before
/// completion leaves the Run and recording table unmodified.
pub async fn verify_strict_replay_resume(
    run_id: &RunId,
    recording_val: &Value,
    settings: &crate::settings::Resolved,
    checkpoint: Option<&str>,
    context: &CallContext,
) -> Result<Option<crate::response_recording::Replayed>, CallError> {
    if recording_val.get("mode").and_then(Value::as_str) != Some("strict_replay") {
        return Ok(None);
    }
    let stored: crate::response_recording::StrictRecordingInput =
        serde_json::from_value(recording_val.clone()).map_err(|error| {
            let path = recording_val
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default();
            crate::response_recording::recording_invalid_error(
                path,
                format!("stored strict_replay input is corrupt or missing pinned digests: {error}"),
            )
        })?;
    let fingerprint = validate_strict_replay_for_context(
        settings,
        stored.allow_remote_transfer,
        checkpoint,
        context,
    )
    .await?;
    if fingerprint != stored.restrictions_fingerprint {
        return Err(strict_recording_conflict(
            run_id,
            "Effective restrictions changed since this `strict_replay` Run started.",
        ));
    }
    let replayed = context
        .engine()
        .open_replay(&stored.path, settings)
        .await?
        .with_strict(true);
    if replayed.archive_sha256() != stored.archive_sha256 {
        return Err(strict_recording_conflict(
            run_id,
            "The Response recording archive bytes changed since this `strict_replay` Run started.",
        ));
    }
    Ok(Some(replayed))
}

fn strict_recording_conflict(run_id: &RunId, message: &str) -> CallError {
    CallError::new(
        &RUN_CONFLICT,
        format!("The `strict_replay` Run `{run_id}` cannot resume: {message}"),
        &RunConflictDetails {
            run_id: run_id.clone(),
            differences: vec![StartInput::Recording],
            reason: None,
        },
    )
}

/// Prepares a Response recording for a Run start or resume (ADR 0105, #4868),
/// handling replay-vs-record mode selection, Base64 decoding, `strict_replay`
/// validation and digest pinning, `StartInput::Recording` JSON encoding, and
/// software header formatting.
///
/// # Errors
///
/// Returns `replay_not_allowed` when `strict_replay` validation fails or
/// `recording_invalid` when the replay archive or Base64 bytes cannot be read.
///
/// # Cancel safety
///
/// Read-only validation and archive opening; dropping the future attaches
/// nothing to any Run.
pub async fn prepare_recording(
    recording: Option<&Recording>,
    recording_bytes: Option<&str>,
    settings: &Resolved,
    checkpoint: Option<&str>,
    context: &CallContext,
) -> Result<PreparedRecording, CallError> {
    prepare_recording_with_strict_check(
        recording,
        recording_bytes,
        settings,
        checkpoint,
        context,
        |_| std::future::ready(Ok(None)),
    )
    .await
}

/// As [`prepare_recording`], running a caller-supplied `strict_check` step when
/// `recording` is in [`RecordingMode::StrictReplay`] (for Product-level checks
/// such as Foxhound's crawl-Hook refusal and per-Label restriction digest,
/// without coupling `goodfetch-engine` to Product types; ADR 0087).
///
/// `strict_check` runs only in `strict_replay` mode and returns an optional
/// `label_restrictions_fingerprint` digest pinned into
/// [`StrictRecordingInput`](crate::response_recording::StrictRecordingInput).
///
/// # Errors
///
/// Returns any `replay_not_allowed` error from engine or caller strict-replay
/// validation, or `recording_invalid` if the replay archive or Base64 bytes
/// cannot be read.
///
/// # Cancel safety
///
/// Read-only validation and archive opening; dropping the future attaches
/// nothing to any Run.
pub async fn prepare_recording_with_strict_check<'r, F, Fut>(
    recording: Option<&'r Recording>,
    recording_bytes: Option<&str>,
    settings: &Resolved,
    checkpoint: Option<&str>,
    context: &CallContext,
    strict_check: F,
) -> Result<PreparedRecording, CallError>
where
    F: FnOnce(&'r Recording) -> Fut,
    Fut: Future<Output = Result<Option<String>, CallError>>,
{
    let (replayed, strict_input, recording_input) = match recording {
        Some(recording)
            if matches!(
                recording.mode,
                RecordingMode::Replay | RecordingMode::StrictReplay
            ) =>
        {
            let strict = recording.mode == RecordingMode::StrictReplay;
            let fingerprints = if strict {
                let base_fp = validate_strict_replay_for_context(
                    settings,
                    recording.allow_remote_transfer,
                    checkpoint,
                    context,
                )
                .await?;
                let label_fp = strict_check(recording).await?;
                Some((base_fp, label_fp))
            } else {
                None
            };
            let replayed =
                open_replay_bytes_or_path(&recording.path, recording_bytes, settings, context)
                    .await?
                    .with_strict(strict);
            let strict_input = fingerprints.map(|(restrictions_fingerprint, label_fingerprint)| {
                crate::response_recording::StrictRecordingInput::new(
                    recording,
                    replayed.archive_sha256().to_owned(),
                    restrictions_fingerprint,
                )
                .with_label_restrictions_fingerprint(label_fingerprint)
            });
            let input_value = if let Some(ref strict_input) = strict_input {
                serde_json::to_value(strict_input)
                    .expect("invariant: strict recording input encodes as JSON")
            } else {
                serde_json::to_value(recording).expect("invariant: a recording encodes as JSON")
            };
            (Some(replayed), strict_input, Some(input_value))
        }
        Some(recording) => (
            None,
            None,
            Some(serde_json::to_value(recording).expect("invariant: a recording encodes as JSON")),
        ),
        None => (None, None, None),
    };
    let record_path = recording
        .filter(|recording| recording.mode == RecordingMode::Record)
        .map(|recording| recording.path.clone());
    let software = format!(
        "{} {}",
        context.identity().product.name(),
        context.identity().product_version
    );
    Ok(PreparedRecording {
        replayed,
        record_path,
        recording_input,
        strict_input,
        software,
    })
}

impl PreparedRecording {
    /// Whether this prepared recording replays a WARC archive (`replay` or
    /// `strict_replay`).
    #[must_use]
    pub const fn is_replaying(&self) -> bool {
        self.replayed.is_some()
    }

    /// Encoded `StartInput::Recording` JSON value (`StrictRecordingInput` when
    /// in `strict_replay` mode, otherwise the base `Recording`).
    #[must_use]
    pub const fn recording_input(&self) -> Option<&Value> {
        self.recording_input.as_ref()
    }

    /// Pinned `StrictRecordingInput` when prepared for `strict_replay`.
    #[must_use]
    pub const fn strict_input(&self) -> Option<&crate::response_recording::StrictRecordingInput> {
        self.strict_input.as_ref()
    }

    /// Consumes the preparation and returns its opened replay archive, if any.
    #[must_use]
    pub fn into_replayed(self) -> Option<crate::response_recording::Replayed> {
        self.replayed
    }

    /// Directly attaches the prepared replay archive or recorder to a newly
    /// started Run, binding `state` when recording.
    pub fn attach(
        self,
        context: &CallContext,
        run_id: &RunId,
        stage_for_attempt: bool,
        state: Option<crate::run_state::RunState>,
    ) {
        if let Some(replayed) = self.replayed {
            context
                .engine()
                .recordings()
                .attach(run_id.clone(), replayed);
        } else if let Some(path) = self.record_path {
            let recorder = context.engine().new_recorder(
                path,
                run_id.clone(),
                self.software,
                stage_for_attempt,
                !context.is_daemon(),
            );
            if let Some(state) = state {
                recorder.attach_run_state(state);
            }
            context
                .engine()
                .recordings()
                .attach_recorder(run_id.clone(), recorder);
        }
    }
}

/// A Collie Run's inputs, which a start naming it again gives unchanged
/// (ADR 0102): its Plan file's path, its Response recording, and its Recipe
/// identity (`name`, `product`, ADR 0096), each when given.
fn start_inputs(
    plan: Option<String>,
    recording: Option<Value>,
    recipe: Option<&goodfetch_protocol::recipe::RecipeManifest>,
) -> BTreeMap<StartInput, Value> {
    let mut inputs = BTreeMap::new();
    if let Some(plan) = plan {
        inputs.insert(StartInput::Plan, Value::String(plan));
    }
    if let Some(recording) = recording {
        inputs.insert(StartInput::Recording, recording);
    }
    if let Some(recipe) = recipe {
        inputs.insert(
            StartInput::Recipe,
            serde_json::to_value(RunRecipe {
                name: recipe.name.clone(),
                product: recipe.product,
            })
            .expect("invariant: a RunRecipe encodes as JSON"),
        );
    }
    inputs
}

async fn finish(params: RunFinishParams, context: CallContext) -> Result<RunReport, CallError> {
    // A `timeout` of 0 is refused before the Run is let finish.
    let deadline = params
        .timeout
        .flatten()
        .map(|millis| Deadline::argument(&TIMEOUT_RUN, millis))
        .transpose()?;
    let finishing = context.runs().finish(params.run_id);
    let report = match deadline {
        Some(deadline) => {
            deadline
                .within(&context.engine().clock(), WaitedFor::RUN_END, finishing)
                .await?
        }
        None => finishing.await,
    };
    ending(report.map_err(|error| run_error(error, &context))?)
}

/// `run.stop`: the Run stops at its next safe point as an abort by its
/// program; by default waiting for the safe point is bounded by
/// `timeout.close`, the safe point then waits up to `timeout.close` for
/// live Effect bodies to settle without `run.stop` answering
/// `deadline_exceeded` during settlement, and the final close is bounded
/// by `timeout.close` (#3537). An explicit call `timeout` bounds the whole
/// wait, or none when `null`, and only the wait ends past it (ADRs 0080
/// and 0102).
async fn stop(params: RunStopParams, context: CallContext) -> Result<RunReport, CallError> {
    // A `timeout` of 0 is refused before the stop is asked.
    let (given, forward_timeout) = match params.timeout {
        Some(Some(millis)) => (
            Some(Some(Deadline::argument(&TIMEOUT_CLOSE, millis)?)),
            StopTimeout::Millis(millis),
        ),
        Some(None) => (Some(None), StopTimeout::None),
        None => (None, StopTimeout::Default),
    };
    // The stop is asked before the call's first await, so a call its Client
    // cancels still stops the Run; only the wait ends with it (#1743).
    let stopping = context.runs().stop_at_safe_point_matching(
        params.run_id.clone(),
        StoppedBy::Program,
        forward_timeout,
        params.expected_instance,
    );
    let report = match given {
        Some(Some(deadline)) => {
            deadline
                .within(
                    &context.engine().clock(),
                    WaitedFor::RUN_SAFE_POINT,
                    stopping.wait(),
                )
                .await?
        }
        Some(None) => stopping.wait().await,
        None => match stopping.resolve().await {
            Ok(SafeStop::Local {
                report,
                settings,
                phase,
            }) => {
                let deadline = Deadline::of_resolved(settings.as_ref(), &TIMEOUT_CLOSE);
                wait_stop_phases(&deadline, &context, phase, report.wait()).await?
            }
            Ok(SafeStop::Remote(taken)) => taken.await.unwrap_or(Err(RunError::Stopped)),
            Err(error) => Err(error),
        },
    };
    ending(report.map_err(|error| run_error(error, &context))?)
}

/// Waits for `stopping` under default `timeout.close` bounds across the stop's
/// phases (#3537): at most `deadline` to reach the safe point, through Effect
/// settlement (which `settle_run` itself bounds to `timeout.close`), and at
/// most `deadline` for the final close after Effects settle.
async fn wait_stop_phases<T>(
    deadline: &Deadline,
    context: &CallContext,
    phase: Option<tokio::sync::watch::Receiver<crate::runs::StopPhase>>,
    stopping: impl std::future::Future<Output = T>,
) -> Result<T, CallError> {
    use crate::runs::StopPhase;
    let Some(mut phase) = phase else {
        return deadline
            .within(
                &context.engine().clock(),
                WaitedFor::RUN_SAFE_POINT,
                stopping,
            )
            .await;
    };
    tokio::pin!(stopping);
    // Phase 1: wait for the Run to reach its safe point (or end directly).
    if *phase.borrow() == StopPhase::Running {
        enum Phase1<T> {
            Ended(T),
            Reached(bool),
        }
        let step = deadline
            .within(
                &context.engine().clock(),
                WaitedFor::RUN_SAFE_POINT,
                async {
                    tokio::select! {
                        biased;
                        answer = &mut stopping => Phase1::Ended(answer),
                        changed = phase.wait_for(|state| *state != StopPhase::Running) => {
                            Phase1::Reached(changed.is_ok())
                        }
                    }
                },
            )
            .await?;
        match step {
            Phase1::Ended(answer) => return Ok(answer),
            Phase1::Reached(false) => {
                return deadline
                    .within(
                        &context.engine().clock(),
                        WaitedFor::RUN_SAFE_POINT,
                        stopping,
                    )
                    .await;
            }
            Phase1::Reached(true) => {}
        }
    }
    // Phase 2: while the safe point settles running Effect bodies, wait without
    // racing `settle_run`'s own `timeout.close` bound.
    if *phase.borrow() == StopPhase::SettlingEffects {
        tokio::select! {
            biased;
            answer = &mut stopping => return Ok(answer),
            _ = phase.wait_for(|state| *state == StopPhase::Closing) => {}
        }
    }
    // Phase 3: Effects are settled; wait for the Run's final end commit.
    deadline
        .within(
            &context.engine().clock(),
            WaitedFor::RUN_SAFE_POINT,
            stopping,
        )
        .await
}

/// What a call that ends a Run answers once it ended: its report, or the
/// error its ending raises, the one that failed a `failed` Run or a write
/// at its end that failed (ADRs 0102 and 0116).
fn ending(report: RunReport) -> Result<RunReport, CallError> {
    let Some(error) = &report.error else {
        return Ok(report);
    };
    Err(match goodfetch_protocol::entries::error_code(&error.code) {
        Some(definition) => CallError::new(definition, error.message.clone(), &error.details),
        None => internal(format!("{}: {}", error.code, error.message)),
    })
}

async fn usage(params: RunParams, context: CallContext) -> Result<RunUsage, CallError> {
    context
        .runs()
        .usage(params.run_id)
        .await
        .map_err(|error| run_error(error, &context))
}

async fn discard(params: RunParams, context: CallContext) -> Result<RunDiscarded, CallError> {
    let run_id = params.run_id;
    context
        .runs()
        .discard(run_id.clone())
        .await
        .map_err(|error| run_error(error, &context))?;
    if let Err(error) = context
        .engine()
        .broadcast_erasure(ErasureTarget::Run {
            run_id: run_id.clone(),
        })
        .await
    {
        tracing::warn!(%run_id, %error, "the discarded Run's group erasure broadcast did not finish immediately");
    }
    Ok(RunDiscarded { run_id })
}

async fn set_progress_message(
    params: RunSetProgressMessageParams,
    context: CallContext,
) -> Result<RunProgress, CallError> {
    context
        .runs()
        .set_progress_message(params.run_id, params.message)
        .await
        .map_err(|error| run_error(error, &context))
}

async fn checkpoint(
    params: RunCheckpointParams,
    context: CallContext,
) -> Result<Checkpoint, CallError> {
    if let Some(checkpoint) =
        through_owner(&context, &RUN_CHECKPOINT, &params.run_id, &params).await?
    {
        return Ok(checkpoint);
    }
    context
        .runs()
        .checkpoint(params.run_id, params.location.map(PathBuf::from))
        .await
        .map_err(|error| run_error(error, &context))
}

async fn pause(params: RunParams, context: CallContext) -> Result<RunReport, CallError> {
    if let Some(report) =
        through_owner_or_busy(&context, &RUN_PAUSE, &params.run_id, &params).await?
    {
        return Ok(report);
    }
    context
        .runs()
        .stop(params.run_id, StopReason::Pause, None)
        .await
        .map_err(|error| run_error(error, &context))
}

async fn migrate(params: RunMigrateParams, context: CallContext) -> Result<RunReport, CallError> {
    context
        .runs()
        .stop(
            params.run_id,
            StopReason::Migrate,
            params.location.map(PathBuf::from),
        )
        .await
        .map_err(|error| run_error(error, &context))
}

async fn resume(params: RunResumeParams, context: CallContext) -> Result<RunStarted, CallError> {
    let raw_checkpoint = params.checkpoint.clone();
    if let Some(raw) = raw_checkpoint.as_deref()
        && crate::runs::is_remote_checkpoint(raw)
        && context
            .runs()
            .recorded_start(&params.run_id, None)
            .await
            .map_err(|error| run_error(error, &context))?
            .as_ref()
            .and_then(RecordedResume::recording)
            .and_then(|value| value.get("mode"))
            .and_then(Value::as_str)
            == Some("strict_replay")
    {
        return Err(CallError::new(
            &goodfetch_protocol::response_cache::REPLAY_NOT_ALLOWED,
            format!(
                "Strict replay cannot load remote Checkpoint `{raw}`; only local Checkpoint files are allowed."
            ),
            &goodfetch_protocol::response_cache::ReplayNotAllowedDetails {
                reason: Some("remote_checkpoint_not_allowed".to_owned()),
                setting: None,
                service: Some("checkpoint_storage".to_owned()),
                layer: None,
                fix: Some(
                    "Copy the Checkpoint to a local file before resuming a `strict_replay` Run."
                        .to_owned(),
                ),
            },
        ));
    }
    let staged_checkpoint = match params.checkpoint.as_deref() {
        Some(raw) if crate::runs::is_remote_checkpoint(raw) => {
            let (connection_staging, own_staging) =
                split_connection_for_staging(context.connection_settings(), &params.settings)
                    .map_err(|error| settings_error(&error, &context))?;
            let (staging_settings, _) = context
                .engine()
                .settings()
                .open(Opening {
                    run: Some(Product::Collie),
                    project: params.project.clone(),
                    recipe: None,
                    connection_settings: connection_staging,
                    connection_acting_for_model: context.connection_acts_for_model(),
                    settings: own_staging,
                    origin: Some(run_origin(context.surface())),
                    registered: Map::new(),
                    acting_for_model: context.acts_for_model(),
                    exposed: context.exposed(),
                })
                .await
                .map_err(|error| settings_error(&error, &context))?;
            context
                .runs()
                .stage_remote_checkpoint(&params.run_id, raw, Some(&staging_settings))
                .await
                .map_err(|error| run_error(error, &context))?
        }
        _ => None,
    };
    let effective_checkpoint = staged_checkpoint
        .as_ref()
        .map(|staged| staged.path().to_path_buf())
        .or_else(|| params.checkpoint.as_ref().map(PathBuf::from));
    let result = Box::pin(resume_with_recipe(
        params,
        context.clone(),
        effective_checkpoint,
        raw_checkpoint,
    ))
    .await;
    if let Some(staged) = staged_checkpoint {
        staged
            .remove(&context.engine().owner().blocking_threads())
            .await;
    }
    result
}

async fn resume_with_recipe(
    params: RunResumeParams,
    context: CallContext,
    checkpoint_path: Option<PathBuf>,
    raw_checkpoint: Option<String>,
) -> Result<RunStarted, CallError> {
    let checked = prepare_resume(
        &context,
        &params.run_id,
        &params.settings,
        params.project,
        checkpoint_path.as_deref().zip(raw_checkpoint.as_deref()),
        run_origin(context.surface()),
    )
    .await?;
    // A roll-back is recorded as the caller's (ADR 0002's note of #2322).
    let rollback = params.rollback.then(|| RollbackBy {
        actor: Actor::Person {
            name: context.person(),
        },
        surface: context.surface(),
    });
    let checkpoint = checkpoint_path.map(|path| FromCheckpoint { path, rollback });
    resume_run(
        &context,
        checkpoint,
        ResumeSource::Resume(Box::new(checked)),
        Vec::new(),
    )
    .await
}

/// The preflight that checked the Run ID, resolved settings, derived opening
/// parameters, persisted state, and any verified `strict_replay` archive a
/// resume or retry must still find.
pub struct ResumePreflight {
    run_id: RunId,
    settings: RunSettings,
    checkpoint_interval: Option<std::time::Duration>,
    timeout: Option<std::time::Duration>,
    recorded: RecordedResume,
    replayed: Option<crate::response_recording::Replayed>,
}

/// Caller-owned reopen options passed to [`ResumePreflight::reopen`].
#[derive(Debug, Default)]
pub struct ReopenOptions {
    /// A Checkpoint to restore from, with optional rollback attribution.
    pub checkpoint: Option<FromCheckpoint>,
    /// Whether reopening under the `RetryFailed` lifecycle event.
    pub retry_failed: bool,
    /// Persisted declarations the caller redeclared.
    pub redeclared: ReopenRedeclared,
    /// Whether the reopened Run outlives the Connection that opened it.
    pub detached: bool,
    /// Plugins whose changed digest the caller explicitly accepted.
    pub accept_plugin_change: Vec<String>,
    /// Who accepted plugin digest changes, when `accept_plugin_change` is non-empty.
    pub accepted_by: Option<RollbackBy>,
}

/// Outcome of [`ResumePreflight::reopen`], carrying both the activated
/// [`Resumed`] result and the checked [`RunSettings`] needed for driver
/// startup.
pub struct Reopened {
    /// Outcome of reopening the Run in the registry.
    pub resumed: Resumed,
    /// Checked resolved settings retained from [`prepare_resume`].
    pub settings: RunSettings,
}

/// Resolve and validate the settings and recording before reopening or
/// claiming a crawl's declarations. A staged Checkpoint still has its
/// original location for the strict replay policy.
///
/// # Errors
///
/// The Run's read error or the refusal of its settings or recording.
///
/// # Cancel safety
///
/// Dropping the future takes no writer role.
pub async fn prepare_resume(
    context: &CallContext,
    run_id: &RunId,
    requested: &Map<String, Value>,
    project: Option<goodfetch_protocol::settings::ProjectSettings>,
    checkpoint: Option<(&std::path::Path, &str)>,
    origin: RunOrigin,
) -> Result<ResumePreflight, CallError> {
    let (path, raw) = checkpoint.unzip();
    let recorded = match context.runs().recorded_for_resume(run_id, path).await {
        Ok(recorded) => Ok(recorded),
        Err(error @ RunError::NotFound(_)) => Err(error),
        Err(error) => return Err(run_error(error, context)),
    };
    let default_settings = ResumeSettings::default();
    let resume_settings = recorded
        .as_ref()
        .map_or(&default_settings, |recorded| &recorded.settings);
    let engine = context.identity().product;
    let recorded_recipe = resume_settings.recipe.as_ref();
    let refused =
        |error: SettingsError| settings_error_for_recipe(&error, recorded_recipe, context);
    let (connection_settings, run_settings_map, inherited_unapplied) = match recorded_recipe {
        Some(recipe) if !recipe.product.contains(Product::Foxhound) => {
            check_scope(requested, SettingScope::Run, engine).map_err(refused)?;
            split_connection_for_run(
                context.connection_settings(),
                requested,
                engine,
                recipe.product,
            )
            .map_err(refused)?
        }
        _ => {
            let (connection_settings, run_settings) = run_opening_layers(requested, context)?;
            (connection_settings, run_settings, Vec::new())
        }
    };
    let (settings, required) = context
        .engine()
        .settings()
        .open_resumed(
            Opening {
                run: recorded_recipe.map(|recipe| recipe.product),
                project,
                recipe: None,
                connection_settings,
                connection_acting_for_model: context.connection_acts_for_model(),
                settings: run_settings_map,
                origin: Some(origin),
                registered: context.registered_settings().clone(),
                acting_for_model: context.acts_for_model(),
                exposed: context.exposed(),
            },
            resume_settings,
        )
        .await
        .map_err(refused)?;
    let settings = settings.with_unapplied(inherited_unapplied);
    check_run_plugins_in_product(settings.resolved(), recorded_recipe, context).await?;
    crate::response_limits::check_analysis_budget(settings.resolved())?;
    refuse_strict_http_run_conflicts(settings.resolved())?;
    context
        .runs()
        .check_rotating_providers(settings.resolved())
        .map_err(|error| secret_error(&error))?;
    let ready = required.map_err(refused);
    let mut recorded = recorded.map_err(|error| run_error(error, context))?;
    recorded.ready = ready;
    let replayed = match (&recorded.ready, recorded.recording.as_ref()) {
        (Ok(()), Some(value)) => {
            verify_strict_replay_resume(run_id, value, settings.resolved(), raw, context).await?
        }
        _ => None,
    };
    let checkpoint_interval = checkpoint_interval(settings.resolved());
    let timeout = settings.resolved().get(&TIMEOUT_RUN);
    Ok(ResumePreflight {
        run_id: run_id.clone(),
        settings,
        checkpoint_interval,
        timeout,
        recorded,
        replayed,
    })
}

impl ResumePreflight {
    /// Read-only view of the checked effective settings for pre-activation
    /// checks.
    #[must_use]
    pub fn resolved(&self) -> &Resolved {
        self.settings.resolved()
    }

    /// Reopen only the checked state, constructing the registry [`Resume`]
    /// request from this preflight's checked `RunId`, `RunSettings`,
    /// `checkpoint_interval`, and `timeout`, and attaching any verified or
    /// persisted recording to the reopened Run.
    ///
    /// # Errors
    ///
    /// The resume or recording's refusal.
    ///
    /// # Cancel safety
    ///
    /// Called only from non-cancellable openers. Once sent, the resume may
    /// take the writer role even if the caller stops waiting.
    pub async fn reopen(
        mut self,
        context: &CallContext,
        options: ReopenOptions,
    ) -> Result<Reopened, CallError> {
        let retry = options.retry_failed;
        let recording = self.recorded.recording.take();
        let resume = Resume {
            run_id: self.run_id,
            checkpoint: options.checkpoint,
            checkpoint_interval: self.checkpoint_interval,
            timeout: self.timeout,
            settings: Some(self.settings.clone()),
            retry_failed: options.retry_failed,
            redeclared: options.redeclared,
            detached: options.detached,
            accept_plugin_change: options.accept_plugin_change,
            accepted_by: options.accepted_by,
        };
        let resumed = context
            .runs()
            .resume_checked(resume, Some(self.recorded))
            .await
            .map_err(|error| run_error(error, context))?;
        if let Resumed::New { run, kind, .. } = &resumed {
            if let Some(replayed) = self.replayed {
                context
                    .engine()
                    .recordings()
                    .attach(run.identity.id().clone(), replayed);
            } else if !retry
                && let Some(value) = recording
                && let Ok(recording) = serde_json::from_value::<Recording>(value)
            {
                let prepared = prepare_recording(
                    Some(&recording),
                    None,
                    self.settings.resolved(),
                    None,
                    context,
                )
                .await?;
                prepared.attach(
                    context,
                    run.identity.id(),
                    matches!(kind, RunKind::Crawl),
                    Some(run.state.clone()),
                );
            }
        }
        Ok(Reopened {
            resumed,
            settings: self.settings,
        })
    }
}

/// Start-owned parameters for resuming an interrupted Run from `run.start` or
/// `crawl.start`.
pub struct StartResume {
    /// Run ID to resume.
    pub run_id: RunId,
    /// Resolved settings from the start call.
    pub settings: RunSettings,
    /// Optional per-call timeout override (on a fresh clock, ADR 0102).
    pub timeout: Option<std::time::Duration>,
    /// Which persisted declarations this start redeclared.
    pub redeclared: ReopenRedeclared,
    /// Whether the resumed Run outlives the Connection that started it.
    pub detached: bool,
    /// A local Checkpoint already checked against the start's recording.
    pub recorded: Option<RecordedResume>,
    /// Prepared Response recording attached only after exclusive Run ownership
    /// is acquired (`Resumed::New`) and Limits are installed, before any
    /// resumed driver starts.
    pub recording: PreparedRecording,
    /// Run Limits checked at start, installed inside exclusive `Resumed::New`
    /// activation before attaching `recording` or spawning any resumed driver
    /// (and on `Resumed::Unchanged`, ADR 0102).
    pub limits: StartLimits,
}

/// How [`resume_run`] was reached: directly from `run.resume` (which uses the
/// checked settings, opening parameters, and recording from
/// [`ResumePreflight`]), or from a `*.start` operation (which supplies its own
/// start settings, per-call timeout override, and Response recording, and skips
/// individual persisted checks in `reopen_check` according to `redeclared`).
pub enum ResumeSource {
    /// `run.resume` uses the Run ID, settings, opening parameters, and
    /// recording retained in its preflight.
    Resume(Box<ResumePreflight>),
    /// `run.start` or `crawl.start`: owns its own start settings, timeout
    /// override, and recording; skips individual persisted checks in
    /// `reopen_check` according to `redeclared`, and detaches the resumed Run
    /// from its Connection when `detached` is `true`.
    Start(Box<StartResume>),
}

async fn install_start_limits_or_fail(
    run: &crate::runs::RunParts,
    started: &RunStarted,
    limits: StartLimits,
    context: &CallContext,
) -> Result<(), CallError> {
    if let Err(error) = limits.give(started, context).await {
        run.end
            .end(Ending::Failed(EndingError {
                code: error.code().to_owned(),
                message: error.message().to_owned(),
                details: error.details().cloned().unwrap_or_default(),
            }))
            .await;
        return Err(error);
    }
    Ok(())
}

fn resume_accepted_by(
    context: &CallContext,
    accept_plugin_change: &[String],
) -> Option<RollbackBy> {
    (!accept_plugin_change.is_empty()).then(|| RollbackBy {
        actor: if context.answers_as_a_person() {
            Actor::Person {
                name: context.person(),
            }
        } else {
            Actor::ClientSurface {
                surface: context.surface(),
            }
        },
        surface: context.surface(),
    })
}

async fn reopen_resume_source(
    context: &CallContext,
    checkpoint: Option<FromCheckpoint>,
    source: ResumeSource,
    accept_plugin_change: Vec<String>,
) -> Result<(Reopened, Option<(PreparedRecording, StartLimits)>), CallError> {
    let accepted_by = resume_accepted_by(context, &accept_plugin_change);
    match source {
        ResumeSource::Resume(checked) => Ok((
            checked
                .reopen(
                    context,
                    ReopenOptions {
                        checkpoint,
                        retry_failed: false,
                        redeclared: ReopenRedeclared::NONE,
                        detached: false,
                        accept_plugin_change,
                        accepted_by,
                    },
                )
                .await?,
            None,
        )),
        ResumeSource::Start(start) => {
            let StartResume {
                run_id,
                settings,
                timeout,
                redeclared,
                detached,
                recorded,
                recording,
                limits,
            } = *start;
            let request = Resume {
                run_id,
                checkpoint,
                checkpoint_interval: checkpoint_interval(settings.resolved()),
                timeout,
                settings: Some(settings.clone()),
                retry_failed: false,
                redeclared,
                detached,
                accept_plugin_change,
                accepted_by,
            };
            let resumed = context
                .runs()
                .resume_checked(request, recorded)
                .await
                .map_err(|error| run_error(error, context))?;
            Ok((Reopened { resumed, settings }, Some((recording, limits))))
        }
    }
}

/// Resumes the Run named by `source` from its run file, or the Checkpoint at
/// `checkpoint`, under its checked settings and timeout on a fresh clock, and
/// starts its kind's driver, as `run.resume` does and a start under the ID of
/// an interrupted Run does (ADR 0102), `source` naming whether a start
/// redeclared what its program holds: a Run this engine runs already raises
/// `run_in_use`, a finished one is answered as it ended, and one its kind's
/// [`Driving::reopen_check`](crate::runs::Driving::reopen_check) refuses
/// when no start redeclared stays as it is.
///
/// # Errors
///
/// As [`run_error`] maps the resume's failure.
///
/// # Cancel safety
///
/// Called only from non-cancellable openers. Once sent, the resume may take
/// the writer role even if the caller stops waiting.
pub async fn resume_run(
    context: &CallContext,
    checkpoint: Option<FromCheckpoint>,
    source: ResumeSource,
    accept_plugin_change: Vec<String>,
) -> Result<RunStarted, CallError> {
    resume_run_with(
        context,
        checkpoint,
        source,
        accept_plugin_change,
        crate::engine_context::ResumePurpose::Standalone,
        |driver, run, context, settings| {
            let identity = run.identity.clone();
            identity.spawn(driver(run, context, settings));
        },
    )
    .await
}

/// Like [`resume_run`], threading [`crate::engine_context::ResumePurpose`] into
/// [`prepare_resumed_driver`] and invoking `spawn_driver` synchronously when
/// exclusive `Resumed::New` activation acquires a Run whose kind has a driver
/// (#5205).
///
/// # Errors
///
/// As [`run_error`] maps the resume's failure.
///
/// # Cancel safety
///
/// Called only from non-cancellable openers. Once sent, the resume may take
/// the writer role even if the caller stops waiting.
pub async fn resume_run_with<F>(
    context: &CallContext,
    checkpoint: Option<FromCheckpoint>,
    source: ResumeSource,
    accept_plugin_change: Vec<String>,
    purpose: crate::engine_context::ResumePurpose,
    spawn_driver: F,
) -> Result<RunStarted, CallError>
where
    F: FnOnce(crate::Driver, crate::runs::RunParts, CallContext, RunSettings),
{
    let (Reopened { resumed, settings }, start_payload) =
        reopen_resume_source(context, checkpoint, source, accept_plugin_change).await?;
    match resumed {
        Resumed::New {
            run, kind, needs, ..
        } => {
            let identity = &run.identity;
            let started = RunStarted {
                run_id: identity.id().clone(),
                started_as: StartedAs::Resumed,
                lifecycle: Lifecycle::Running,
                needs,
            };
            let recording = if let Some((recording, limits)) = start_payload {
                install_start_limits_or_fail(&run, &started, limits, context).await?;
                Some(recording)
            } else {
                None
            };
            let driver =
                prepare_resumed_driver(context, identity.id(), kind, settings.resolved(), purpose)
                    .await?;
            if let Some(recording) = recording {
                recording.attach(
                    context,
                    identity.id(),
                    matches!(kind, RunKind::Crawl),
                    Some(run.state.clone()),
                );
            }
            if let Some(driver) = driver {
                spawn_driver(driver, *run.clone(), context.clone(), settings);
            }
            Ok(started)
        }
        Resumed::Live { run_id, folder } => Err(running_here(run_id, &folder)),
        // A resume leaves only a finished Run unchanged.
        Resumed::Unchanged {
            run_id,
            lifecycle,
            needs,
        } => {
            let started = RunStarted {
                run_id,
                started_as: StartedAs::Ended,
                lifecycle,
                needs,
            };
            if let Some((_, limits)) = start_payload {
                limits.give(&started, context).await?;
            }
            Ok(started)
        }
    }
}

/// Prepare the newly activated Run before spawning its driver or re-admitting
/// failed work. The calling program drives a Collie Run itself.
///
/// # Errors
///
/// A refused Group member update stops the Run for another resume.
/// Activation has already taken the new epoch.
///
/// # Cancel safety
///
/// Call only from a non-cancellable opener or retry. A queued write or stop
/// may finish after a dropped future, without starting the driver.
pub async fn prepare_resumed_driver(
    context: &CallContext,
    run_id: &RunId,
    kind: RunKind,
    settings: &Resolved,
    purpose: crate::engine_context::ResumePurpose,
) -> Result<Option<crate::Driver>, CallError> {
    let driver = context.driver(kind);
    if driver.is_none() {
        return Ok(driver);
    }
    for hook in context.engine().group_membership_hooks().iter() {
        if let Err(refusal) = hook.prepare_resume(run_id, settings, purpose).await {
            if let Err(error) = context
                .runs()
                .stop(run_id.clone(), StopReason::Pause, None)
                .await
            {
                tracing::error!(%run_id, %error, "could not stop a Run after resume preparation failed");
            }
            return Err(refusal);
        }
    }
    Ok(driver)
}

async fn abort(params: RunAbortParams, context: CallContext) -> Result<RunReport, CallError> {
    let forwarded = if params.forwarded {
        Forwarded::Yes
    } else {
        Forwarded::No
    };
    // A person's Client aborts as the person it acts for (ADRs 0031 and
    // 0113), whom the calls the abort cancels name; a remote Client is a
    // Client, whatever surface it claims (ADR 0149).
    let by = if context.answers_as_a_person() {
        Aborter::person(context.person())
    } else {
        Aborter::by(StoppedBy::Client)
    };
    let report = context
        .runs()
        .abort(params.run_id, by, forwarded)
        .await
        .map_err(|error| run_error(error, &context))?;
    // On a clean abort (`Stopped`) whose end-of-run file publication failed
    // (ADR 0116), raise the file error so `run.close()` matches `run.finish()`,
    // `run.stop()`, and Daemon `close()`, without turning an already-ended
    // (`Finished` or `Failed`) Run's report into an error on `run.abort`.
    if report.lifecycle == goodfetch_protocol::run::Lifecycle::Stopped
        && report.error.as_ref().is_some_and(|error| {
            error.code == goodfetch_protocol::checkpoint::PATH_NOT_WRITABLE.name
                || error.code == goodfetch_protocol::checkpoint::FILE_WRITE_FAILED.name
        })
    {
        return ending(report);
    }
    Ok(report)
}

#[cfg(test)]
mod tests;
