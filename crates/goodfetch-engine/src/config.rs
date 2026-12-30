//! The `config.*` operations every Product carries (ADRs 0028, 0031 and
//! 0083): `config.explain` answers each setting's effective value, the
//! layer that set it and the layer that locked it, from the engine's own
//! layers and the project configuration and run values a Client gives,
//! with the settings schema of each installed Plugin that declares one.
//! The person's entries change the machine's own layers, never project
//! configuration or a Recipe's manifest: `config.policy_read` reads the
//! Operator policy with its digest, `config.policy_write` writes it only if
//! that digest still holds, under the policy's lock file, so a hand edit or
//! another write since the read is never lost, and `config.user_write`
//! writes user-level values once the resolver accepts them. Each write is
//! an edit of the settings editor (`settings_editor`): it holds the
//! policy's lock file, replaces its file through a file renamed over it,
//! keeps every other byte, and records each key's values before and after
//! in the Audit log.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::checkpoint::{FILE_WRITE_FAILED, FileWriteFailedDetails, WriteSide};
use goodfetch_protocol::connection::{CALL_CANCELLED, CLOSED, CallCancelledDetails, CancelledBy};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::session::SESSION_SOURCE_DOMAINS_WIDENED;
use goodfetch_protocol::plugin::settings::{PLUGINS, PluginEntry};
use goodfetch_protocol::settings::edit::{
    CONFIG_POLICY_READ, CONFIG_POLICY_WRITE, CONFIG_USER_WRITE, OPERATOR_POLICY_WRITTEN,
    OperatorPolicyRead, POLICY_CONFLICT, PolicyConflictDetails, PolicyEntry, PolicyReadParams,
    PolicyTable, PolicyWriteParams, PolicyWritten, SETTINGS_AUDIT_UNCONFIRMED, SettingDiff,
    SettingsAuditUnconfirmedDetails, SettingsEditConfirmation, USER_CONFIGURATION_WRITTEN,
    UserConfigurationWritten, UserWriteParams,
};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{
    CONFIG_EXPLAIN, ConfigExplainParams, PluginSettingsSchema, SESSION_SOURCE, SettingsExplanation,
    SettingsLayer,
};
use goodfetch_saved_file::os_code;
use serde_json::{Value, json};

use crate::audit::{AuditError, Origin};
use crate::call_error::CallError;
use crate::composition::{CallContext, Handler};
use crate::plugin_host::settings::{InvalidSettings, PluginSettings};
use crate::plugin_store::PluginStore;
use crate::run::{run_error, run_id};
use crate::settings::{
    Opening, Policy, SettingsError, Values, WidenedSourceDomains, operator_policy, policy_version,
    widened_source_domains,
};
use crate::settings_editor::{
    self, PolicyPublicationStatus, SettingsEditor, TrackedChange, TrackedRefused,
};
use crate::settings_error::{run_origin, settings_error};

/// The `config.*` handlers.
pub(crate) fn handlers() -> [Handler; 4] {
    [
        Handler::new(&CONFIG_EXPLAIN, explain),
        Handler::new(&CONFIG_POLICY_READ, policy_read),
        Handler::new(&CONFIG_POLICY_WRITE, policy_write).settling_cancellation(),
        Handler::new(&CONFIG_USER_WRITE, user_write).settling_cancellation(),
    ]
}

fn check_explain_params(params: &ConfigExplainParams) -> Result<(), CallError> {
    if params.run_id.is_some() && params.session_id.is_some() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "give either `run_id` or `session_id`, not both",
        ));
    }
    // A live Run's or Session's settings are the ones it opened with: values
    // to resolve beside it would be read by nothing (ADR 0083 ignores nothing
    // given).
    if (params.run_id.is_some() || params.session_id.is_some())
        && (params.project.is_some()
            || params.missing_project.is_some()
            || !params.settings.is_empty()
            || params.origin.is_some())
    {
        let named = if params.session_id.is_some() {
            "`session_id` explains the settings that Session opened with"
        } else {
            "`run_id` explains the settings that Run opened with"
        };
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "{named}: give it without `settings`, `origin`, `project` or `missing_project`"
            ),
        ));
    }
    Ok(())
}

async fn explain(
    params: ConfigExplainParams,
    context: CallContext,
) -> Result<SettingsExplanation, CallError> {
    check_explain_params(&params)?;
    let settings = context.engine().settings();
    // The run values given, over the Connection's own (ADR 0083), keeping
    // trusted Connection settings beneath per-call model restrictions (ADR 0092).
    // Under every default the host gives, `run_state.key_reference`'s
    // included, which asks the OS keychain (issue 2204).
    let (run, machine) = settings
        .open_asked(Opening {
            run: None,
            project: params.project.clone(),
            recipe: None,
            connection_settings: context.connection_settings().clone(),
            connection_acting_for_model: context.connection_acts_for_model(),
            settings: params.settings.clone(),
            origin: Some(
                params
                    .origin
                    .unwrap_or_else(|| run_origin(context.surface())),
            ),
            registered: context.registered_settings().clone(),
            acting_for_model: context.acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(|error| settings_error(&error, &context))?;
    let (live, session_info) = if let Some(session_id) = params.session_id.as_deref() {
        let info = context.session_settings(session_id).await?.ok_or_else(|| {
            CallError::new(
                &CLOSED,
                format!("Session `{session_id}` is closed"),
                &json!({ "session_id": session_id }),
            )
        })?;
        let live = context
            .runs()
            .live(info.run_id.clone())
            .await
            .map_err(|error| run_error(error, &context))?;
        (Some(live), Some(info))
    } else {
        let live = match run_id(params.run_id.as_deref())? {
            Some(run_id) => Some(
                context
                    .runs()
                    .live(run_id)
                    .await
                    .map_err(|error| run_error(error, &context))?,
            ),
            None => None,
        };
        (live, None)
    };
    let base_resolved = live
        .as_ref()
        .and_then(|live| live.identity.settings())
        .unwrap_or(&run)
        .resolved();
    let session_resolved = session_info
        .as_ref()
        .map(|info| base_resolved.for_session(&info.settings, info.source.as_ref()));
    let resolved = session_resolved.as_ref().unwrap_or(base_resolved);
    let mut files = machine.files;
    let project = params
        .project
        .map(|project| (project.path, true))
        .or(params.missing_project.map(|path| (path, false)));
    if let Some((path, found)) = project {
        files.push(goodfetch_protocol::settings::SettingsFile {
            layer: goodfetch_protocol::settings::SettingsLayer::ProjectConfiguration,
            path,
            found,
        });
    }
    let mut explanation = resolved.explain(&params.keys, files);
    if let Some(live) = live {
        explanation = context
            .runs()
            .fill_explanation(&live.state, explanation)
            .await;
    }
    if explanation
        .settings
        .iter()
        .any(|setting| setting.key == PLUGINS.name)
    {
        explanation.plugins = settings_schemas(&context).await?;
    }
    Ok(explanation)
}

/// The settings schema of each installed Plugin that declares one, read
/// from the Plugin store on the engine's blocking policy.
async fn settings_schemas(context: &CallContext) -> Result<Vec<PluginSettingsSchema>, CallError> {
    let engine = context.engine();
    let store = PluginStore::new(engine.home().plugins());
    Arc::clone(engine.owner())
        .blocking(move || store.settings_schemas())
        .await
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("the Plugin store cannot be listed: {error}"),
            )
        })
}

/// Why a person's entry failed: each but `Unrecorded` and `AuditUnconfirmed`
/// wrote nothing.
enum Refused {
    /// A setting's refusal, such as an unknown key or an Operator policy's
    /// lock.
    Settings(SettingsError),
    /// Invalid request parameters (such as `remove: true` paired with a
    /// non-null `value`).
    InvalidParams(String),
    /// A Plugin's settings under `plugins.<name>.settings` failed its
    /// installed manifest's `settings_schema`.
    InvalidPluginSettings(InvalidSettings),
    /// The Operator policy's digest is no longer the one read: it is this.
    Conflict { read: String, current: String },
    /// The call was cancelled before replacement; nothing was written.
    Cancelled,
    /// Publication failed before replacement; nothing took effect.
    PublishFailed {
        path: PathBuf,
        error: io::Error,
        /// The File write failed `reason`, read when publication failed.
        reason: &'static str,
    },
    /// The change was applied to the file, but its Audit log entry could not
    /// be confirmed yet (#4941).
    AuditUnconfirmed {
        layer: SettingsLayer,
        digest: Option<String>,
        diff: Vec<SettingDiff>,
        error: String,
    },
    /// A file could not be read or written (used by non-config editors).
    File(io::Error),
    /// The entry was written, but the Audit log could not record it (used by
    /// non-config editors).
    Unrecorded(AuditError),
}

impl From<SettingsError> for Refused {
    fn from(error: SettingsError) -> Self {
        Self::Settings(error)
    }
}

impl From<io::Error> for Refused {
    fn from(error: io::Error) -> Self {
        Self::File(error)
    }
}

impl From<settings_editor::Refused> for Refused {
    fn from(refused: settings_editor::Refused) -> Self {
        match refused {
            settings_editor::Refused::Settings(error) => Self::Settings(error),
            settings_editor::Refused::File(error) => Self::File(error),
            settings_editor::Refused::Unrecorded(error) => Self::Unrecorded(error),
        }
    }
}

impl From<TrackedRefused> for Refused {
    fn from(refused: TrackedRefused) -> Self {
        match refused {
            TrackedRefused::Settings(error) => Self::Settings(error),
            TrackedRefused::Cancelled => Self::Cancelled,
            TrackedRefused::PublishFailed {
                path,
                error,
                reason,
            } => Self::PublishFailed {
                path,
                error,
                reason,
            },
            TrackedRefused::AuditUnconfirmed {
                layer,
                digest,
                diff,
                error,
            } => Self::AuditUnconfirmed {
                layer,
                digest,
                diff,
                error,
            },
        }
    }
}

/// Runs `work` on the engine's blocking policy, its refusal as the call's
/// error.
async fn blocking<T: Send + 'static>(
    context: &CallContext,
    work: impl FnOnce() -> Result<T, Refused> + Send + 'static,
) -> Result<T, CallError> {
    let owner = Arc::clone(context.engine().owner());
    owner
        .blocking(work)
        .await
        .map_err(|refused| call_error(refused, context))
}

/// The call's error for the settings editor's `refused`, as another
/// operation that edits the machine's settings files answers it.
pub(crate) fn edit_error(refused: settings_editor::Refused, context: &CallContext) -> CallError {
    call_error(refused.into(), context)
}

/// The call's error for `refused`.
fn call_error(refused: Refused, context: &CallContext) -> CallError {
    let engine = context.engine();
    match refused {
        Refused::Settings(error) => {
            settings_error(&engine.settings().files().named_in(error), context)
        }
        Refused::InvalidParams(message) => {
            CallError::protocol(ProtocolFailure::InvalidParams, message)
        }
        Refused::InvalidPluginSettings(invalid) => invalid.into(),
        Refused::Conflict { read, current } => CallError::new(
            &POLICY_CONFLICT,
            format!(
                "the Operator policy changed since it was read: its digest is `{current}`, not `{read}`, so nothing was written"
            ),
            &PolicyConflictDetails {
                digest: read,
                current,
                fix: "read the Operator policy again with `config.policy_read`, then make the changes against what it holds now".to_owned(),
            },
        ),
        Refused::Cancelled => CallError::new(
            &CALL_CANCELLED,
            "the settings edit was cancelled before replacement, so nothing was written",
            &CallCancelledDetails {
                by: CancelledBy::Client,
                closed: None,
                person: None,
            },
        ),
        Refused::PublishFailed {
            path,
            error,
            reason,
        } => CallError::new(
            &FILE_WRITE_FAILED,
            format!(
                "the settings edit could not be published before replacement, so nothing was written: {error}"
            ),
            &FileWriteFailedDetails::before_replacement(
                reason,
                error.raw_os_error().and_then(os_code).map(str::to_owned),
                Some(path.display().to_string()),
                WriteSide::Engine,
            ),
        ),
        Refused::AuditUnconfirmed {
            layer,
            digest,
            diff,
            error,
        } => CallError::new(
            &SETTINGS_AUDIT_UNCONFIRMED,
            format!(
                "the settings change was applied to {}, but its Audit log entry could not be confirmed: {error}",
                layer.as_str()
            ),
            &SettingsAuditUnconfirmedDetails {
                applied: true,
                layer,
                digest,
                diff,
                fix: "the settings change is effective for new Runs; once Audit storage recovers, restart or perform another settings edit so one original Audit entry is recovered, then inspect `audit.export` or `config.explain`".to_owned(),
            },
        ),
        Refused::File(error) => CallError::protocol(
            ProtocolFailure::InternalError,
            format!("the settings file cannot be read or written: {error}"),
        ),
        Refused::Unrecorded(error) => CallError::protocol(
            ProtocolFailure::InternalError,
            format!("the settings file was written, but the Audit log cannot record it: {error}"),
        ),
    }
}

async fn policy_read(
    _: PolicyReadParams,
    context: CallContext,
) -> Result<OperatorPolicyRead, CallError> {
    let settings = context.engine().settings();
    let path = settings.files().operator_policy().to_owned();
    let product = settings.product();
    let version = context.identity().product_version.clone();
    blocking(&context, move || {
        let text = settings_editor::read(&path)?;
        let policy = match &text {
            Some(text) => operator_policy(text, product, &version)?,
            None => Policy::default(),
        };
        Ok(OperatorPolicyRead {
            path: path.display().to_string(),
            found: text.is_some(),
            digest: policy_version(text.as_deref().unwrap_or_default()),
            entries: entries(&policy),
        })
    })
    .await
}

fn apply_policy_changes(
    draft: &mut settings_editor::Draft<'_>,
    params: &PolicyWriteParams,
    plugins_folder: &Path,
) -> Result<(Policy, Policy), Refused> {
    let layer = SettingsLayer::OperatorPolicy;
    let before = draft.operator_policy()?;
    for change in &params.changes {
        if change.remove {
            if !change.value.is_null() {
                return Err(Refused::InvalidParams(format!(
                    "policy change for `{}` sets `remove: true` with a non-null `value`",
                    change.key
                )));
            }
            draft.remove(layer, change.table.as_str(), &change.key)?;
        } else {
            draft.set(layer, change.table.as_str(), &change.key, &change.value)?;
        }
    }
    let after = draft.operator_policy()?;
    let touched_keys = params
        .changes
        .iter()
        .filter(|change| change.table == PolicyTable::Settings)
        .map(|change| change.key.as_str());
    validate_plugin_settings(plugins_folder, &after.settings, layer, touched_keys)
        .map_err(Refused::InvalidPluginSettings)?;
    Ok((before, after))
}

async fn policy_write(
    params: PolicyWriteParams,
    context: CallContext,
) -> Result<PolicyWritten, CallError> {
    let editor = SettingsEditor::of(&context);
    let plugins_folder = context.engine().home().plugins();
    let (written, widened) = editor
        .edit_tracked(move |draft| {
            let layer = SettingsLayer::OperatorPolicy;
            let current = policy_version(draft.found(layer)?.unwrap_or_default());
            let stale = current != params.digest;
            let (before, after) = match apply_policy_changes(draft, &params, &plugins_folder) {
                Ok(applied) => applied,
                Err(_) if stale => {
                    return Err(Refused::Conflict {
                        read: params.digest,
                        current,
                    });
                }
                Err(refused) => return Err(refused),
            };
            let diff = diff(
                params
                    .changes
                    .iter()
                    .map(|change| (Some(change.table), &change.key)),
                |table, key| table.and_then(|table| entry(&before, table, key)),
                |table, key| table.and_then(|table| entry(&after, table, key)),
            );
            if stale {
                // A stale write whose entries already hold is an idempotent
                // retry only when the durable journal proves this actor and
                // surface published `params.digest -> current` (#4942). Equal
                // contents alone cannot establish authorship or confirmation.
                if entries(&after) == entries(&before) {
                    match draft.policy_publication_status(&params.digest, &current)? {
                        PolicyPublicationStatus::Confirmed => {
                            return Ok(TrackedChange::Kept((
                                PolicyWritten {
                                    digest: current,
                                    diff,
                                    confirmation: SettingsEditConfirmation::Confirmed,
                                },
                                None,
                            )));
                        }
                        PolicyPublicationStatus::PendingUnconfirmed { diff: pending_diff } => {
                            return Err(Refused::AuditUnconfirmed {
                                layer,
                                digest: Some(current),
                                diff: pending_diff,
                                error: "a prior Operator policy publication for these changes is still awaiting Audit log confirmation".to_owned(),
                            });
                        }
                        PolicyPublicationStatus::Unverified => {}
                    }
                }
                return Err(Refused::Conflict {
                    read: params.digest,
                    current,
                });
            }
            let widened = detect_policy_source_widening(&before, &after);
            let digest = policy_version(draft.text(layer)?);
            Ok(TrackedChange::Made {
                details: json!({ "digest_before": current, "digest_after": digest, "diff": diff }),
                answer: (
                    PolicyWritten {
                        digest,
                        diff: diff.clone(),
                        confirmation: SettingsEditConfirmation::Confirmed,
                    },
                    widened,
                ),
                layer,
                kind: &OPERATOR_POLICY_WRITTEN,
                diff,
            })
        })
        .await
        .map_err(|refused| call_error(refused, &context))?;
    if let Some(widened) = widened {
        record_config_domains_widened(&context, SettingsLayer::OperatorPolicy, &widened).await?;
    }
    Ok(written)
}

async fn user_write(
    params: UserWriteParams,
    context: CallContext,
) -> Result<UserConfigurationWritten, CallError> {
    let editor = SettingsEditor::resolving(&context).await;
    let plugins_folder = context.engine().home().plugins();
    let (written, widened) = editor
        .edit_tracked(move |draft| {
            let layer = SettingsLayer::UserConfiguration;
            draft.machine()?;
            let before = draft.user_configuration()?;
            for change in &params.changes {
                if change.remove {
                    if !change.value.is_null() {
                        return Err(Refused::InvalidParams(format!(
                            "user configuration change for `{}` sets `remove: true` with a non-null `value`",
                            change.key
                        )));
                    }
                    draft.remove(layer, "settings", &change.key)?;
                } else {
                    draft.set(layer, "settings", &change.key, &change.value)?;
                }
            }
            let after = draft.user_configuration()?;
            let touched_keys = params.changes.iter().map(|change| change.key.as_str());
            validate_plugin_settings(&plugins_folder, &after, layer, touched_keys)
                .map_err(Refused::InvalidPluginSettings)?;
            let widened = detect_values_source_widening(&before, &after);
            let diff = diff(
                params.changes.iter().map(|change| (None, &change.key)),
                |_, key| value_of(&before, key),
                |_, key| value_of(&after, key),
            );
            Ok::<_, Refused>(TrackedChange::Made {
                details: json!({ "diff": diff }),
                answer: (
                    UserConfigurationWritten {
                        diff: diff.clone(),
                        confirmation: SettingsEditConfirmation::Confirmed,
                    },
                    widened,
                ),
                layer,
                kind: &USER_CONFIGURATION_WRITTEN,
                diff,
            })
        })
        .await
        .map_err(|refused| call_error(refused, &context))?;
    if let Some(widened) = widened {
        record_config_domains_widened(&context, SettingsLayer::UserConfiguration, &widened).await?;
    }
    Ok(written)
}

fn parse_session_source(values: &Values) -> Option<SessionSource> {
    values
        .value(SESSION_SOURCE.name)
        .filter(|value| !value.is_null())
        .and_then(|value| serde_json::from_value::<SessionSource>(value.clone()).ok())
}

fn detect_values_source_widening(before: &Values, after: &Values) -> Option<WidenedSourceDomains> {
    widened_source_domains(
        parse_session_source(before).as_ref(),
        parse_session_source(after).as_ref(),
    )
}

fn detect_policy_source_widening(before: &Policy, after: &Policy) -> Option<WidenedSourceDomains> {
    let before_source =
        parse_session_source(&before.lock).or_else(|| parse_session_source(&before.settings));
    let after_source =
        parse_session_source(&after.lock).or_else(|| parse_session_source(&after.settings));
    widened_source_domains(before_source.as_ref(), after_source.as_ref())
}

async fn record_config_domains_widened(
    context: &CallContext,
    layer: SettingsLayer,
    widened: &WidenedSourceDomains,
) -> Result<(), CallError> {
    let origin = Origin {
        actor: Actor::Person {
            name: context.person(),
        },
        surface: Some(context.surface()),
        layer: Some(layer),
        run_id: None,
    };
    let now = context.engine().now();
    context
        .engine()
        .audit()
        .record(
            &origin,
            &SESSION_SOURCE_DOMAINS_WIDENED,
            json!({
                "scope": "configuration",
                "layer": layer.as_str(),
                "source": widened.source_kind,
                "before": widened.before,
                "after": widened.after,
                "added": widened.added,
            }),
            now,
        )
        .await
        .map(drop)
        .map_err(|error| call_error(Refused::Unrecorded(error), context))
}

/// Validates any changed `plugins.<name>.settings` values against the
/// installed Plugin's `settings_schema` (ADR 0033, issue 861).
fn validate_plugin_settings<'a>(
    plugins_folder: &Path,
    values: &Values,
    layer: SettingsLayer,
    changed_keys: impl Iterator<Item = &'a str>,
) -> Result<(), InvalidSettings> {
    let mut all_plugins = false;
    let mut touched = std::collections::BTreeSet::new();
    for key in changed_keys {
        if key == PLUGINS.name {
            all_plugins = true;
            break;
        }
        if let Some(rest) = key.strip_prefix("plugins.")
            && let Some(plugin) = rest.split('.').next()
            && !plugin.is_empty()
        {
            touched.insert(plugin);
        }
    }
    if !all_plugins && touched.is_empty() {
        return Ok(());
    }
    let Some(Value::Object(plugins)) = values.value(PLUGINS.name) else {
        return Ok(());
    };
    let store = PluginStore::new(plugins_folder.to_path_buf());
    for (plugin_name, entry_value) in plugins {
        if !all_plugins && !touched.contains(plugin_name.as_str()) {
            continue;
        }
        let has_settings = entry_value
            .as_object()
            .is_some_and(|obj| obj.contains_key("settings"));
        if !has_settings {
            continue;
        }
        let Ok(entry) = PluginEntry::read(entry_value) else {
            continue;
        };
        let Ok(installed) = store.installed(plugin_name) else {
            continue;
        };
        PluginSettings::checked(
            plugin_name,
            &installed.manifest,
            entry.settings,
            Some(layer),
        )?;
    }
    Ok(())
}

/// Each changed key once, in the order first changed, with its values
/// before and after, those that end as they began left out.
fn diff<'a>(
    changed: impl Iterator<Item = (Option<PolicyTable>, &'a String)>,
    before: impl Fn(Option<PolicyTable>, &str) -> Option<Value>,
    after: impl Fn(Option<PolicyTable>, &str) -> Option<Value>,
) -> Vec<SettingDiff> {
    let mut diff: Vec<SettingDiff> = Vec::new();
    for (table, key) in changed {
        if diff
            .iter()
            .any(|seen| seen.table == table && &seen.key == key)
        {
            continue;
        }
        let (before, after) = (before(table, key), after(table, key));
        if before != after {
            let before_cleared = matches!(before, Some(Value::Null));
            let after_cleared = matches!(after, Some(Value::Null));
            diff.push(SettingDiff {
                table,
                key: key.clone(),
                before: before.map_or(Value::Null, |value| protect_setting_value(key, value)),
                after: after.map_or(Value::Null, |value| protect_setting_value(key, value)),
                before_cleared,
                after_cleared,
            });
        }
    }
    diff
}

/// Redacts raw secret material from a setting value before placing it in a
/// `SettingDiff`, durable recovery journal, Audit log entry, or OTLP event
/// (ADRs 0056 and 0092; #4941, #4945).
fn protect_setting_value(key: &str, value: Value) -> Value {
    if key == SESSION_SOURCE.name {
        SessionSource::redact_json_value(&value)
    } else if key == "session.pool.sources" {
        match value {
            Value::Array(items) => {
                Value::Array(items.iter().map(SessionSource::redact_json_value).collect())
            }
            other => other,
        }
    } else {
        value
    }
}

/// The value `values` gives `key`, applied or the other Product's.
fn value_of(values: &Values, key: &str) -> Option<Value> {
    values.value(key).cloned()
}

/// The value `policy`'s `table` gives `key`.
fn entry(policy: &Policy, table: PolicyTable, key: &str) -> Option<Value> {
    value_of(table_of(policy, table), key)
}

fn table_of(policy: &Policy, table: PolicyTable) -> &Values {
    match table {
        PolicyTable::Settings => &policy.settings,
        PolicyTable::Lock => &policy.lock,
        PolicyTable::Cap => &policy.cap,
    }
}

/// Every entry of `policy`'s tables, by table, then key.
fn entries(policy: &Policy) -> Vec<PolicyEntry> {
    [PolicyTable::Settings, PolicyTable::Lock, PolicyTable::Cap]
        .into_iter()
        .flat_map(|table| {
            let values = table_of(policy, table);
            values.every_key().into_iter().filter_map(move |key| {
                value_of(values, key).map(|value| PolicyEntry {
                    table,
                    key: key.to_owned(),
                    value,
                })
            })
        })
        .collect()
}
