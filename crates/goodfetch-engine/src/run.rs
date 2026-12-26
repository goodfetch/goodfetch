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

use std::collections::BTreeMap;
use std::path::PathBuf;

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::catalog::Operation;
use goodfetch_protocol::catalog::{Product, Setting, SettingScope};
use goodfetch_protocol::checkpoint::{
    CHECKPOINT_BEHIND, CHECKPOINT_INTERVAL, CheckpointBehindDetails, FILE_WRITE_FAILED,
    FORMAT_VERSION_UNSUPPORTED, FileWriteFailedDetails, FormatVersionUnsupportedDetails,
    RUN_CHECKPOINT, RUN_MIGRATE, RUN_PAUSE, RUN_RESUME, RunCheckpointParams, RunMigrateParams,
    RunResumeParams, SESSION_BOUND_TO_MACHINE, SessionBoundToMachineDetails, WriteSide,
};
use goodfetch_protocol::connection::{StoppedBy, WaitedFor};
use goodfetch_protocol::entries::{
    STRICT_HTTP_RULE, operations_of, strict_http_browser_required_details,
};
use goodfetch_protocol::formats::{Compatibility, Format};
use goodfetch_protocol::group::{ErasureTarget, LEAD_UNREACHABLE};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{
    Checkpoint, Lifecycle, RESOURCES_EXHAUSTED, Resource, ResourcesExhaustedDetails,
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
    RUN_INTERRUPTED, RUN_LIST, RUN_PROGRESS_READ, RUN_REPORT, RunInterruptedDetails, RunList,
    RunListParams, RunProgressParams,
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
use goodfetch_protocol::plugin::{PLUGIN_CHANGED, PluginChangedDetails};
use goodfetch_protocol::secrets::{
    RUN_KEY_MISMATCH, RUN_STATE_KEY_REFERENCE, RunKeyMismatchDetails,
};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CONSENT_HANDLING, CONSENT_ON_WALL, CapabilityUnavailableDetails,
    RunOrigin, SESSION_SOURCE, SETTING_INVALID, SETTING_LOCKED, SETTING_NOT_APPLICABLE,
    SETTING_UNKNOWN, SettingInvalidDetails, SettingLockedDetails, SettingNotApplicableDetails,
    SettingUnknownDetails, SettingsLayer, TIMEOUT_CLOSE, TIMEOUT_RUN,
};

use crate::call_error::{CallError, named};
use crate::composition::{CallContext, Handler};
use crate::deadline::Deadline;
use crate::product::{Identity, Requested};
use crate::run_identity::RunIdentity;
use crate::run_state::RunStateError;
use crate::runs::{
    Aborter, Behind, EndedBy, FixedSettingChanged, Forwarded, FromCheckpoint, ListError,
    ReopenRedeclared, Resume, Resumed, RollbackBy, RunError, SafeStop, Start, StartError, Started,
    StopTimeout, StorageExhausted, UnsupportedFolder,
};
use crate::secrets::secret_error;
use crate::settings::{
    self, Opening, Resolved, RunRecipe, RunSettings, SettingsError, beneath_connection,
    beneath_connection_for_run, beneath_connection_for_staging, check_scope,
};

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

/// The refusal of a file of `format` at the version `found`, which this
/// engine, reading `format`'s own version, makes `compatibility` of: what
/// to upgrade, or `upgrade-files` for an older major (ADRs 0030 and 0066).
pub fn format_refusal(format: &Format, found: &str, compatibility: Compatibility) -> CallError {
    let supported = format.version.to_string();
    let (message, fix) = match compatibility {
        Compatibility::OlderMajor => (
            format!(
                "The file is {} {found}, of an older major than this engine's {supported}; run `upgrade-files` to upgrade it.",
                format.name
            ),
            "Run `upgrade-files`, then try again.".to_owned(),
        ),
        Compatibility::NewerMinor | Compatibility::NewerMajor | Compatibility::Compatible => (
            format!(
                "The file is {} {found}, newer than this engine's {supported}; upgrade Goodfetch to read it.",
                format.name
            ),
            format!(
                "Upgrade Goodfetch to a version that reads {} {found}.",
                format.name
            ),
        ),
    };
    CallError::new(
        &FORMAT_VERSION_UNSUPPORTED,
        message,
        &FormatVersionUnsupportedDetails {
            format: format.name.to_owned(),
            found: found.to_owned(),
            supported,
            fix,
        },
    )
}

/// Turns [`goodfetch_protocol::recipe::RecipeInvalidDetails`] into a
/// `recipe_invalid` [`CallError`].
pub(crate) fn recipe_invalid(
    details: &goodfetch_protocol::recipe::RecipeInvalidDetails,
) -> CallError {
    let message = format!(
        "The Recipe is not valid: `{}`: {}. Fix: {}.",
        details.field, details.reason, details.fix
    );
    CallError::new(
        &goodfetch_protocol::recipe::RECIPE_INVALID,
        message,
        details,
    )
}

/// Validates an already-deserialized
/// [`goodfetch_protocol::recipe::RecipeManifest`] (such as one passed inline
/// to `run.start`): checks its format version under the registry's rule for
/// `recipe-manifest` (ADR 0030), then its name, entry, runtime, and Product
/// invariants via [`goodfetch_protocol::recipe::check`].
///
/// # Errors
///
/// `format_version_unsupported` for a manifest of a version this engine does
/// not read; `recipe_invalid` for any invalid field or cross-field rule.
pub(crate) fn validate_recipe_manifest(
    manifest: &goodfetch_protocol::recipe::RecipeManifest,
) -> Result<(), CallError> {
    let format = &goodfetch_protocol::formats::RECIPE_MANIFEST;
    match format.rule.compatibility(format.version, manifest.version) {
        Compatibility::Compatible => {
            goodfetch_protocol::recipe::check(manifest).map_err(|details| recipe_invalid(&details))
        }
        refused => Err(format_refusal(
            format,
            &manifest.version.to_string(),
            refused,
        )),
    }
}

/// The refusal of a shared store of `format` at the version `found` whose
/// lowest minor is newer than this engine (ADR 0098): the Product version
/// `install` and newer can use it.
pub fn store_refusal(format: &Format, found: &str, install: &str) -> CallError {
    CallError::new(
        &FORMAT_VERSION_UNSUPPORTED,
        format!(
            "The {} ({found}) was last written by a newer engine and can be used from Goodfetch {install} on, newer than this engine; install Goodfetch {install} or newer to use it.",
            format.name
        ),
        &FormatVersionUnsupportedDetails {
            format: format.name.to_owned(),
            found: found.to_owned(),
            supported: format.version.to_string(),
            fix: format!("Install Goodfetch {install} or newer, then try again."),
        },
    )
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

/// The failure a call on `context`'s Connection answers with for a refused
/// setting: the one translation of each refusal into its Error code. A
/// setting the engine's Product lacks is worded for Goodfetch Cloud's
/// gateway when the Connection's `hello` came from it, naming the run's
/// Product rather than an install that would not help there (ADR 0096).
pub fn settings_error(error: &SettingsError, context: &CallContext) -> CallError {
    translated(error, context.identity(), context.behind_gateway())
}

/// The failure a call on `context`'s Connection answers with for a refused
/// setting during a Recipe's run (ADR 0096): a `not_in_product` refusal whose
/// needed Product is outside `recipe`'s declared Product names the Recipe and
/// tells the author to name that Product in the manifest (adding the install
/// command only on a local engine that lacks it). A Recipe that names Foxhound
/// on a local Collie engine keeps ADR 0087's `fix`.
pub fn settings_error_for_recipe(
    error: &SettingsError,
    recipe: Option<&RunRecipe>,
    context: &CallContext,
) -> CallError {
    if let (SettingsError::NotInProduct { key, needs }, Some(recipe)) = (error, recipe)
        && !recipe.product.contains(*needs)
    {
        let (message, details) = context.identity().not_in_product_for_recipe(
            &recipe.name,
            recipe.product,
            key,
            *needs,
            context.behind_gateway(),
        );
        return CallError::new(&NOT_IN_PRODUCT, message, &details);
    }
    settings_error(error, context)
}

/// The run layer of a Run that `context`'s Connection starts or resumes,
/// from `own`, the settings its call gives: refused when one sets a key
/// the Run scope does not take, such as `timeout.run`, which only the
/// Connection sets; otherwise `own` over the Connection's own settings, key
/// by key (ADR 0083).
///
/// # Errors
///
/// `setting_not_applicable` for a key outside the Run scope, and
/// `setting_unknown`, `setting_invalid` or `not_in_product` as reading
/// `own` refuses it.
pub fn run_layer(
    own: &Map<String, Value>,
    context: &CallContext,
) -> Result<Map<String, Value>, CallError> {
    let engine = context.identity().product;
    let refused = |error: SettingsError| settings_error(&error, context);
    check_scope(own, SettingScope::Run, engine).map_err(refused)?;
    beneath_connection(context.connection_settings(), own, engine).map_err(refused)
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
    let (opened, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(product),
            project,
            recipe: None,
            settings: run_layer(settings, context)?,
            origin: Some(RunOrigin::Settings),
            registered: context.registered_settings().clone(),
            acting_for_model: context.surface().acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(|error| settings_error(&error, context))?;
    Ok(opened)
}

/// The failure a command of the executable itself answers with for a
/// refused setting, outside any Connection: no gateway relays it, so a
/// setting the engine's Product lacks names the install that carries it.
pub fn local_settings_error(error: &SettingsError, identity: &Identity) -> CallError {
    translated(error, identity, false)
}

/// `setting_invalid` for the setting `key`, set in `layer`, that lists
/// `domain` in its `domains`, below its `registrable` domain, which the
/// `fix` gives instead.
pub fn below_registrable(
    message: String,
    (key, layer): (&str, Option<SettingsLayer>),
    domain: &str,
    registrable: &str,
) -> CallError {
    CallError::new(
        &SETTING_INVALID,
        message,
        &SettingInvalidDetails {
            key: key.to_owned(),
            layer,
            reason: settings::not_registrable(domain, registrable),
            limit: None,
            fix: Some(format!("Give `{registrable}` in `domains`")),
        },
    )
}

/// `capability_unavailable` for the setting `key`, set in `layer`, whose
/// `feature` the engine does not build yet, with its default as the `fix`.
fn unbuilt(
    message: String,
    (key, layer): (&str, SettingsLayer),
    feature: &str,
    fix: &str,
) -> CallError {
    CallError::new(
        &CAPABILITY_UNAVAILABLE,
        message,
        &CapabilityUnavailableDetails {
            key: key.to_owned(),
            layer,
            kind: feature.to_owned(),
            fix: fix.to_owned(),
        },
    )
}

/// `error`'s message with the setting keys the Client set marked, which the
/// Client reads in its own form (ADR 0099): the key refused at the Run's
/// layer where the message first names it, and the closest one an unknown
/// key gets. A key read from a file or the environment reads as written
/// there, canonically, as does a key a `fix` names in a file to edit, and
/// one the catalog lacks, as a Client may write one, as written.
fn keys_marked(error: &SettingsError) -> String {
    let message = error.to_string();
    let (layer, keys) = match error {
        SettingsError::Unknown {
            key,
            layer,
            closest,
        } => (*layer, [Some(key.as_str()), closest.as_deref()]),
        SettingsError::Invalid { key, layer, .. }
        | SettingsError::NotRegistrable { key, layer, .. } => (*layer, [Some(key.as_str()), None]),
        SettingsError::NotApplicable { key, layer, .. }
        | SettingsError::Locked { key, layer, .. }
        | SettingsError::Unavailable { key, layer, .. } => {
            (Some(*layer), [Some(key.as_str()), None])
        }
        SettingsError::NotInProduct { .. }
        | SettingsError::HookDuplicate { .. }
        | SettingsError::Format { .. }
        | SettingsError::OlderMajorPolicy { .. } => (None, [None, None]),
    };
    if layer != Some(SettingsLayer::Run) {
        return message;
    }
    keys.into_iter()
        .flatten()
        .filter(|key| settings::setting(key).is_some())
        .fold(message, |message, key| {
            message.replacen(
                &format!("`{key}`"),
                &format!("`{}`", named::setting(key)),
                1,
            )
        })
}

/// [`settings_error`]'s translation, for the engine `identity` names,
/// behind Goodfetch Cloud's gateway or not: the setting its message names,
/// and the closest one an unknown key gets, in its Client's form (ADR 0099).
pub(crate) fn translated(
    error: &SettingsError,
    identity: &Identity,
    behind_gateway: bool,
) -> CallError {
    let message = keys_marked(error);
    match error {
        SettingsError::Unknown {
            key,
            layer,
            closest,
        } => CallError::new(
            &SETTING_UNKNOWN,
            message,
            &SettingUnknownDetails {
                key: key.clone(),
                layer: *layer,
                closest: closest.clone(),
            },
        ),
        SettingsError::Invalid { key, layer, reason } => CallError::new(
            &SETTING_INVALID,
            message,
            &SettingInvalidDetails {
                key: key.clone(),
                layer: *layer,
                reason: reason.clone(),
                limit: None,
                fix: None,
            },
        ),
        SettingsError::NotRegistrable {
            key,
            layer,
            domain,
            registrable,
        } => below_registrable(message, (key, *layer), domain, registrable),
        SettingsError::NotApplicable { key, layer, fix } => CallError::new(
            &SETTING_NOT_APPLICABLE,
            message,
            &SettingNotApplicableDetails {
                key: key.clone(),
                layer: *layer,
                fix: fix.clone(),
            },
        ),
        SettingsError::Locked {
            key,
            layer,
            limit,
            fix,
        } => CallError::new(
            &SETTING_LOCKED,
            message,
            &SettingLockedDetails {
                key: key.clone(),
                layer: *layer,
                limit: limit.clone(),
                fix: fix.clone(),
            },
        ),
        SettingsError::Unavailable {
            key,
            layer,
            feature,
            fix,
        } => unbuilt(message, (key, *layer), feature, fix),
        SettingsError::NotInProduct { key, needs } => {
            let (message, details) =
                identity.not_in_product(Requested::Name(key), *needs, behind_gateway);
            CallError::new(&NOT_IN_PRODUCT, message, &details)
        }
        SettingsError::HookDuplicate { hook, stage } => CallError::new(
            &goodfetch_protocol::hook::HOOK_DUPLICATE,
            message,
            &goodfetch_protocol::hook::HookDuplicateDetails {
                hook: hook.clone(),
                stage: stage.clone(),
            },
        ),
        SettingsError::Format {
            format,
            found,
            supported,
            install,
            ..
        } => format_unsupported(error, message, format, found, supported, install.as_deref()),
        SettingsError::OlderMajorPolicy { major, current, .. } => CallError::new(
            &FORMAT_VERSION_UNSUPPORTED,
            message,
            &FormatVersionUnsupportedDetails {
                format: goodfetch_protocol::formats::OPERATOR_POLICY.name.to_owned(),
                found: major.clone(),
                supported: current.clone(),
                fix: "Run `upgrade-files` with this Goodfetch, then try again.".to_owned(),
            },
        ),
    }
}

fn format_unsupported(
    error: &SettingsError,
    message: String,
    format: &'static str,
    found: &str,
    supported: &str,
    install: Option<&str>,
) -> CallError {
    CallError::new(
        &FORMAT_VERSION_UNSUPPORTED,
        message,
        &FormatVersionUnsupportedDetails {
            format: format.to_owned(),
            found: found.to_owned(),
            supported: supported.to_owned(),
            fix: format_fix(error, install, format, found),
        },
    )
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

/// What a settings file of the `format` version `found`, which `error`
/// refuses, asks of its user: the Product version to `install`, the upgrade
/// of an older major's file, or a Goodfetch that reads it.
fn format_fix(error: &SettingsError, install: Option<&str>, format: &str, found: &str) -> String {
    match install {
        Some(install) => format!("Install Goodfetch {install} or newer, then try again."),
        None if error_is_older_major(error) => "Run `upgrade-files`, then try again.".to_owned(),
        None => format!("Upgrade Goodfetch to a version that reads {format} {found}."),
    }
}

fn error_is_older_major(error: &SettingsError) -> bool {
    matches!(
        error,
        SettingsError::Format {
            compatibility: Compatibility::OlderMajor,
            ..
        }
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

async fn list(params: RunListParams, context: CallContext) -> Result<RunList, CallError> {
    match context.runs().list(params).await {
        Ok(runs) => Ok(RunList { runs }),
        Err(ListError::Stopped) => Err(stopped()),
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
            Err(match install {
                Some(install) => store_refusal(format, &found, &install),
                None => format_refusal(format, &found, compatibility),
            })
        }
        Err(error @ ListError::Unreadable(_)) => Err(internal(error.to_string())),
    }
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

/// Where run-layer values from `surface` come from (ADR 0083; issue 1403):
/// an Integration reaching the HTTP listener supplies values from its form;
/// every other surface supplies values from its `settings` option.
pub(crate) fn run_origin(surface: goodfetch_protocol::connection::Surface) -> RunOrigin {
    match surface {
        goodfetch_protocol::connection::Surface::HttpListener => RunOrigin::Form,
        goodfetch_protocol::connection::Surface::SdkTypescript
        | goodfetch_protocol::connection::Surface::SdkPython
        | goodfetch_protocol::connection::Surface::Rust
        | goodfetch_protocol::connection::Surface::Cli
        | goodfetch_protocol::connection::Surface::Mcp
        | goodfetch_protocol::connection::Surface::Kennel
        | goodfetch_protocol::connection::Surface::Cloud
        | goodfetch_protocol::connection::Surface::BrowserHost
        | goodfetch_protocol::connection::Surface::Worker => RunOrigin::Settings,
    }
}

fn check_accept_plugin_change_surface(
    accept_plugin_change: &[String],
    context: &CallContext,
) -> Result<(), CallError> {
    if !accept_plugin_change.is_empty() && context.surface().acts_for_model() {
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
    let (collie_settings, inherited_unapplied) = beneath_connection_for_run(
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
            settings: collie_settings,
            origin: Some(run_origin(context.surface())),
            registered: context.registered_settings().clone(),
            acting_for_model: context.surface().acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(refused)?;
    let settings = settings.with_unapplied(inherited_unapplied);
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
        recording_mode,
        recording_bytes,
        settings.resolved(),
        None,
        &context,
    )
    .await?;
    let inputs = start_inputs(
        params.plan,
        prepared.recording_input.clone(),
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
            prepared.attach(&context, run.identity.id(), Some(run.state.clone()));
            RunStarted {
                run_id: run.identity.id().clone(),
                started_as: StartedAs::New,
                lifecycle: goodfetch_protocol::run::Lifecycle::Running,
                needs: run_product,
            }
        }
        // The resumed Run counts its timeout on a fresh clock (ADR 0102).
        Started::Interrupted(run_id) => {
            let started = resume_run(
                &context,
                run_id,
                None,
                settings,
                timeout,
                ResumeSource::Start {
                    redeclared: ReopenRedeclared::ALL,
                    detached: false,
                },
                params.accept_plugin_change,
            )
            .await?;
            let state = context
                .runs()
                .live(started.run_id.clone())
                .await
                .ok()
                .map(|live| live.state.clone());
            prepared.attach(&context, &started.run_id, state);
            started
        }
        Started::Ended(ended) => ended,
    };
    limits.give(&started, &context).await?;
    Ok(started)
}

struct PreparedRecording {
    replayed: Option<crate::response_recording::Replayed>,
    record_path: Option<String>,
    recording_input: Option<Value>,
    software: String,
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

async fn restore_recording(
    run: &crate::runs::RunParts,
    settings: &crate::settings::Resolved,
    context: &CallContext,
) -> Result<(), CallError> {
    let inputs_json: Option<String> = run
        .state
        .read(|connection| {
            use rusqlite::OptionalExtension as _;
            connection
                .prepare_cached("SELECT inputs FROM run")?
                .query_row([], |row| row.get(0))
                .optional()
        })
        .await
        .ok()
        .flatten();
    let Some(inputs_json) = inputs_json else {
        return Ok(());
    };
    let Ok(inputs) = serde_json::from_str::<BTreeMap<StartInput, Value>>(&inputs_json) else {
        return Ok(());
    };
    let Some(recording_val) = inputs.get(&StartInput::Recording) else {
        return Ok(());
    };
    if let Some(replayed) =
        verify_strict_replay_resume(run.identity.id(), recording_val, settings, None, context)
            .await?
    {
        context
            .engine()
            .recordings()
            .attach(run.identity.id().clone(), replayed);
        return Ok(());
    }
    let Ok(recording) = serde_json::from_value::<Recording>(recording_val.clone()) else {
        return Ok(());
    };
    let prepared = prepare_recording(Some(recording), None, settings, None, context).await?;
    prepared.attach(context, run.identity.id(), Some(run.state.clone()));
    Ok(())
}

async fn prepare_recording(
    recording: Option<Recording>,
    recording_bytes: Option<String>,
    settings: &crate::settings::Resolved,
    checkpoint: Option<&str>,
    context: &CallContext,
) -> Result<PreparedRecording, CallError> {
    let (replayed, recording_input) = match recording.as_ref() {
        Some(recording)
            if matches!(
                recording.mode,
                RecordingMode::Replay | RecordingMode::StrictReplay
            ) =>
        {
            let strict = recording.mode == RecordingMode::StrictReplay;
            let fingerprint = if strict {
                Some(
                    validate_strict_replay_for_context(
                        settings,
                        recording.allow_remote_transfer,
                        checkpoint,
                        context,
                    )
                    .await?,
                )
            } else {
                None
            };
            let replayed = if let Some(encoded) = recording_bytes {
                let bytes = data_encoding::BASE64
                    .decode(encoded.as_bytes())
                    .map_err(|error| {
                        crate::response_recording::recording_invalid_error(
                            &recording.path,
                            format!("invalid base64 recording bytes: {error}"),
                        )
                    })?;
                context
                    .engine()
                    .open_replay_bytes(&recording.path, bytes::Bytes::from(bytes), settings)
                    .await?
                    .with_strict(strict)
            } else {
                context
                    .engine()
                    .open_replay(&recording.path, settings)
                    .await?
                    .with_strict(strict)
            };
            let input_value = if let Some(restrictions_fingerprint) = fingerprint {
                serde_json::to_value(crate::response_recording::StrictRecordingInput::new(
                    recording,
                    replayed.archive_sha256().to_owned(),
                    restrictions_fingerprint,
                ))
                .expect("invariant: strict recording input encodes as JSON")
            } else {
                serde_json::to_value(recording).expect("invariant: a recording encodes as JSON")
            };
            (Some(replayed), Some(input_value))
        }
        Some(recording) => (
            None,
            Some(serde_json::to_value(recording).expect("invariant: a recording encodes as JSON")),
        ),
        None => (None, None),
    };
    let record_path = recording
        .filter(|recording| recording.mode == RecordingMode::Record)
        .map(|recording| recording.path);
    let software = format!(
        "{} {}",
        context.identity().product.name(),
        context.identity().product_version
    );
    Ok(PreparedRecording {
        replayed,
        record_path,
        recording_input,
        software,
    })
}

impl PreparedRecording {
    fn attach(
        self,
        context: &CallContext,
        run_id: &RunId,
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
                false,
                context.daemon().is_none(),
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
            .recorded_recording(&params.run_id, None)
            .await
            .as_ref()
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
            let staging_layer =
                beneath_connection_for_staging(context.connection_settings(), &params.settings)
                    .map_err(|error| settings_error(&error, &context))?;
            let (staging_settings, _) = context
                .engine()
                .settings()
                .open(Opening {
                    run: Some(Product::Collie),
                    project: params.project.clone(),
                    recipe: None,
                    settings: staging_layer,
                    origin: Some(run_origin(context.surface())),
                    registered: Map::new(),
                    acting_for_model: context.surface().acts_for_model(),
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
    let recorded_recipe = context
        .runs()
        .recorded_recipe(&params.run_id, effective_checkpoint.as_deref())
        .await;
    let recorded_recording = context
        .runs()
        .recorded_recording(&params.run_id, effective_checkpoint.as_deref())
        .await;
    let result = Box::pin(resume_with_recipe(
        params,
        context.clone(),
        effective_checkpoint,
        raw_checkpoint,
        recorded_recipe,
        recorded_recording,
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
    recorded_recipe: Option<RunRecipe>,
    recorded_recording: Option<Value>,
) -> Result<RunStarted, CallError> {
    let engine = context.identity().product;
    let refused = |error: SettingsError| {
        settings_error_for_recipe(&error, recorded_recipe.as_ref(), &context)
    };
    let (run_settings_map, inherited_unapplied) = match &recorded_recipe {
        Some(recipe) if !recipe.product.contains(Product::Foxhound) => {
            check_scope(&params.settings, SettingScope::Run, engine).map_err(refused)?;
            beneath_connection_for_run(
                context.connection_settings(),
                &params.settings,
                engine,
                recipe.product,
            )
            .map_err(refused)?
        }
        _ => (run_layer(&params.settings, &context)?, Vec::new()),
    };
    let (settings, _) = context
        .engine()
        .settings()
        .open_resumed(
            Opening {
                run: recorded_recipe.as_ref().map(|recipe| recipe.product),
                project: params.project,
                recipe: None,
                settings: run_settings_map,
                origin: Some(run_origin(context.surface())),
                registered: context.registered_settings().clone(),
                acting_for_model: context.surface().acts_for_model(),
                exposed: context.exposed(),
            },
            recorded_recipe.clone(),
        )
        .await
        .map_err(refused)?;
    let settings = settings.with_unapplied(inherited_unapplied);
    check_run_plugins_in_product(settings.resolved(), recorded_recipe.as_ref(), &context).await?;
    crate::response_limits::check_analysis_budget(settings.resolved())?;
    refuse_strict_http_run_conflicts(settings.resolved())?;
    let preverified_recording = match recorded_recording.as_ref() {
        Some(recording_val) => {
            verify_strict_replay_resume(
                &params.run_id,
                recording_val,
                settings.resolved(),
                raw_checkpoint.as_deref(),
                &context,
            )
            .await?
        }
        None => None,
    };
    // A roll-back is recorded as the caller's (ADR 0002's note of #2322).
    let rollback = params.rollback.then(|| RollbackBy {
        actor: Actor::Person {
            name: context.person(),
        },
        surface: context.surface(),
    });
    let checkpoint = checkpoint_path.map(|path| FromCheckpoint { path, rollback });
    let timeout = settings.resolved().get(&TIMEOUT_RUN);
    resume_run_with_recording(
        &context,
        params.run_id,
        checkpoint,
        settings,
        timeout,
        ResumeSource::Resume,
        Vec::new(),
        preverified_recording,
    )
    .await
}

/// How [`resume_run`] was reached: directly from `run.resume` (which runs
/// [`Driving::reopen_check`](crate::runs::Driving::reopen_check) and restores
/// any persisted Response recording), or from a `*.start` operation (which
/// owns its own Response recording and skips `reopen_check` only when
/// `redeclared` is `true`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeSource {
    /// `run.resume`: runs `reopen_check` and restores any persisted recording.
    Resume,
    /// `run.start` or `crawl.start`: owns its own recording; skips individual
    /// persisted checks in `reopen_check` according to `redeclared`, and
    /// detaches the resumed Run from its Connection when `detached` is `true`.
    Start {
        /// Which persisted declarations this start redeclared.
        redeclared: ReopenRedeclared,
        /// Whether the resumed Run outlives the Connection that started it.
        detached: bool,
    },
}

/// Resumes the Run `run_id` from its run file, or the Checkpoint at
/// `checkpoint`, under `settings`, bounded by `timeout` on a fresh clock,
/// and starts its kind's driver, as `run.resume` does and a start under
/// the ID of an interrupted Run does (ADR 0102), `source` naming whether
/// a start redeclared what its program holds: a Run this engine runs
/// already raises `run_in_use`, a finished one is answered as it ended,
/// and one its kind's
/// [`Driving::reopen_check`](crate::runs::Driving::reopen_check) refuses
/// when no start redeclared stays as it is.
///
/// # Errors
///
/// As [`run_error`] maps the resume's failure.
pub async fn resume_run(
    context: &CallContext,
    run_id: RunId,
    checkpoint: Option<FromCheckpoint>,
    settings: RunSettings,
    timeout: Option<std::time::Duration>,
    source: ResumeSource,
    accept_plugin_change: Vec<String>,
) -> Result<RunStarted, CallError> {
    resume_run_with_recording(
        context,
        run_id,
        checkpoint,
        settings,
        timeout,
        source,
        accept_plugin_change,
        None,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper extending resume_run with an already-verified strict replay recording"
)]
async fn resume_run_with_recording(
    context: &CallContext,
    run_id: RunId,
    checkpoint: Option<FromCheckpoint>,
    settings: RunSettings,
    timeout: Option<std::time::Duration>,
    source: ResumeSource,
    accept_plugin_change: Vec<String>,
    preverified_recording: Option<crate::response_recording::Replayed>,
) -> Result<RunStarted, CallError> {
    let (redeclared, detached) = match source {
        ResumeSource::Resume => (ReopenRedeclared::NONE, false),
        ResumeSource::Start {
            redeclared,
            detached,
        } => (redeclared, detached),
    };
    let accepted_by = (!accept_plugin_change.is_empty()).then(|| RollbackBy {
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
    });
    let resumed = context
        .runs()
        .resume(Resume {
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
        })
        .await
        .map_err(|error| run_error(error, context))?;
    match resumed {
        Resumed::New {
            run, kind, needs, ..
        } => {
            if let Some(replayed) = preverified_recording {
                context
                    .engine()
                    .recordings()
                    .attach(run.identity.id().clone(), replayed);
            } else if matches!(source, ResumeSource::Resume) {
                restore_recording(&run, settings.resolved(), context).await?;
            }
            let identity = &run.identity;
            let started = RunStarted {
                run_id: identity.id().clone(),
                started_as: StartedAs::Resumed,
                lifecycle: Lifecycle::Running,
                needs,
            };
            if let Some(driver) =
                prepare_resumed_driver(context, identity.id(), kind, settings.resolved()).await?
            {
                identity.spawn(driver(*run.clone(), context.clone(), settings));
            }
            Ok(started)
        }
        Resumed::Live { run_id, folder } => Err(running_here(run_id, &folder)),
        // A resume leaves only a finished Run unchanged.
        Resumed::Unchanged {
            run_id,
            lifecycle,
            needs,
        } => Ok(RunStarted {
            run_id,
            started_as: StartedAs::Ended,
            lifecycle,
            needs,
        }),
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
) -> Result<Option<crate::Driver>, CallError> {
    let driver = context.driver(kind);
    if driver.is_none() {
        return Ok(driver);
    }
    for hook in context.engine().group_membership_hooks().iter() {
        if let Err(refusal) = hook.prepare_resume(run_id, settings).await {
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
