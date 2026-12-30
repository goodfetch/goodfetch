//! A person's edit of the machine's settings files (ADRs 0028, 0031 and
//! 0098), the one way `config.*` and the "Needs you" answers change the
//! Operator policy or user configuration. An edit holds the lock file beside
//! the Operator policy from its first read to its rename, so two writes of
//! either file, from this engine or another one of the major, never
//! interleave and none loses the other's change. Under it the edit reads
//! the files as they are, sets its keys through [`set`], every other byte
//! kept, reads the changed file back and, when the editor resolves, checks
//! the machine's layers so changed under the host's defaults; it then
//! replaces the file through one renamed over it ([`durable::replace`]) and
//! records the change in the Audit log: before replacing, it persists
//! recoverable attribution evidence beside
//! [`settings_journal::SETTINGS_LOCK_FILE`], and if the Audit log cannot
//! confirm the append, `edit` answers `Refused::Unrecorded` while
//! [`SettingsEditor::edit_tracked`] answers typed
//! [`TrackedRefused::AuditUnconfirmed`] (`settings_audit_unconfirmed`) while
//! leaving the change effective for later idempotent recovery.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use goodfetch_protocol::catalog::{ProtocolVersion, SharedTypeValue};
use goodfetch_protocol::connection::{ProductVersion, Surface};
use goodfetch_protocol::formats::{Format, OPERATOR_POLICY, USER_CONFIGURATION};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::settings::edit::SettingDiff;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub(crate) use crate::audit::settings_journal::PolicyPublicationStatus;
use crate::audit::settings_journal::{self, DraftIntent, PendingIntent};
use crate::audit::{AuditError, AuditLog};
use crate::composition::CallContext;
use crate::durable;
use crate::settings::{
    HostDefaults, Layers, MachineLayers, Policy, Settings, SettingsError, Values, arrived_in,
    operator_policy, policy_version, remove, resolve, set,
};
use crate::tasks::TaskOwner;

/// Why an edit failed on [`SettingsEditor::edit_tracked`]: separates
/// cancellation, pre-replacement publication failures, and post-replacement
/// unconfirmed Audit states (#4941).
#[derive(Debug, thiserror::Error)]
pub(crate) enum TrackedRefused {
    /// A setting's refusal, such as an unknown key or an Operator policy's
    /// lock.
    #[error(transparent)]
    Settings(#[from] SettingsError),
    /// The call was cancelled before file replacement; nothing was written.
    #[error("the settings edit was cancelled before replacement")]
    Cancelled,
    /// The recovery intent or settings file could not be read or published
    /// before replacement; nothing took effect.
    #[error("the settings file at `{path}` cannot be read or written: {error}")]
    PublishFailed {
        path: PathBuf,
        #[source]
        error: io::Error,
        /// Why, as a File write failed `reason`, read when it failed: a
        /// directory in the file's place reads as one only then.
        reason: &'static str,
    },
    /// The settings file was replaced and is effective, but its Audit log
    /// entry could not be confirmed before answering.
    #[error("the settings change was applied, but the Audit log cannot confirm it: {error}")]
    AuditUnconfirmed {
        layer: SettingsLayer,
        digest: Option<String>,
        diff: Vec<SettingDiff>,
        error: String,
    },
}

/// What a tracked edit made of the files it read.
pub(crate) enum TrackedChange<T> {
    /// Nothing: the files are left as they are and nothing is recorded.
    Kept(T),
    /// The drafted file replaces its own, and the Audit log records `kind`
    /// with `details`, from `layer`, carrying protected `diff` for typed
    /// unconfirmed reporting.
    Made {
        answer: T,
        layer: SettingsLayer,
        kind: &'static SharedTypeValue,
        details: Value,
        diff: Vec<SettingDiff>,
    },
}

/// Why an edit failed: each but `Unrecorded` wrote nothing.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Refused {
    /// A setting's refusal, such as an unknown key or an Operator policy's
    /// lock.
    #[error(transparent)]
    Settings(#[from] SettingsError),
    /// A file could not be read or written.
    #[error("the settings file cannot be read or written: {0}")]
    File(#[from] io::Error),
    /// The change was written, but the Audit log could not record it.
    #[error("the change was written, but the Audit log cannot record it: {0}")]
    Unrecorded(#[source] AuditError),
}

/// What an edit made of the files it read.
pub(crate) enum Change<T> {
    /// Nothing: the files are left as they are and nothing is recorded.
    Kept(T),
    /// The drafted file replaces its own, and the Audit log records `kind`
    /// with `details`, from `layer`.
    Made {
        answer: T,
        layer: SettingsLayer,
        kind: &'static SharedTypeValue,
        details: Value,
    },
}

/// One call's editor of the machine's settings files: the engine's files,
/// the Product version it writes them as, the owner whose blocking policy
/// its reads and writes run on, and the person, surface and time the Audit
/// log records.
pub(crate) struct SettingsEditor {
    owner: Arc<TaskOwner>,
    settings: Settings,
    version: ProductVersion,
    /// The host's defaults the machine's layers resolve under, when the
    /// editor resolves them before it writes.
    resolving: Option<HostDefaults>,
    audit: AuditLog,
    person: String,
    surface: Surface,
    now: jiff::Timestamp,
    entropy_nonce: u64,
    cancellation: CancellationToken,
}

impl SettingsEditor {
    /// The editor of `context`'s call, which checks a changed file by
    /// reading it back alone: the Operator policy as `config.policy_write`
    /// writes it, which governs user configuration rather than resolving
    /// beside it.
    pub(crate) fn of(context: &CallContext) -> Self {
        let engine = context.engine();
        Self {
            owner: Arc::clone(engine.owner()),
            settings: engine.settings().clone(),
            version: context.identity().product_version.clone(),
            resolving: None,
            audit: engine.audit().clone(),
            person: context.person(),
            surface: context.surface(),
            now: engine.now(),
            entropy_nonce: engine.draw_u64(),
            cancellation: context.child_cancellation(),
        }
    }

    /// The editor of `context`'s call, which also resolves the machine's
    /// layers, the changed file's included, under the host's defaults
    /// before it writes.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the search for the host's defaults to the
    /// next call.
    pub(crate) async fn resolving(context: &CallContext) -> Self {
        let host = context.engine().settings().host_defaults().await;
        Self {
            resolving: Some(host),
            ..Self::of(context)
        }
    }

    /// Edits the machine's settings files under their lock, persisting
    /// recoverable Audit attribution evidence before replacement and
    /// recovering any prior pending intents (#4941).
    ///
    /// # Errors
    ///
    /// `change`'s own, and a [`Refused`] for a file that cannot be read,
    /// does not read back, does not resolve or cannot be written, nothing
    /// written then, or for a change made that the Audit log cannot record.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after replacement leaves a durable pending intent
    /// recovered once on restart or the next edit.
    pub(crate) async fn edit<T, E>(
        self,
        change: impl FnOnce(&mut Draft<'_>) -> Result<Change<T>, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<Refused> + Send + 'static,
    {
        let blocking = self.owner.blocking_threads();
        settings_journal::recover_pending(&self.settings, &self.audit, &blocking).await;
        let owner = Arc::clone(&self.owner);
        let (editor, written) = owner
            .blocking(move || {
                let written = self.written_untracked(change);
                (self, written)
            })
            .await;
        let (answer, intent) = written?;
        if let Some(intent) = intent {
            editor
                .record_intent(intent, false)
                .await
                .map_err(|err| match err {
                    RecordIntentError::Audit(audit_err) => Refused::Unrecorded(audit_err),
                    RecordIntentError::Cancelled => Refused::Unrecorded(AuditError::Writer {
                        path: editor.audit.path().to_path_buf(),
                        message: "cancelled before Audit confirmation".to_owned(),
                    }),
                })?;
        }
        Ok(answer)
    }

    /// Edits the machine's settings files with typed outcome separation for
    /// cancellation, pre-replacement publication failure, applied-but-unconfirmed
    /// Audit recording, and full confirmation (#4941).
    ///
    /// # Errors
    ///
    /// `change`'s own, or [`TrackedRefused`].
    ///
    /// # Cancel safety
    ///
    /// Cancellation before replacement leaves the settings file untouched;
    /// cancellation or drop after replacement leaves a durable pending intent
    /// recovered once on restart or the next edit.
    pub(crate) async fn edit_tracked<T, E>(
        self,
        change: impl FnOnce(&mut Draft<'_>) -> Result<TrackedChange<T>, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<TrackedRefused> + Send + 'static,
    {
        if self.cancellation.is_cancelled() {
            return Err(TrackedRefused::Cancelled.into());
        }
        let blocking = self.owner.blocking_threads();
        settings_journal::recover_pending(&self.settings, &self.audit, &blocking).await;
        if self.cancellation.is_cancelled() {
            return Err(TrackedRefused::Cancelled.into());
        }
        let owner = Arc::clone(&self.owner);
        let (editor, written) = owner
            .blocking(move || {
                let written = self.written_tracked(change);
                (self, written)
            })
            .await;
        let (answer, intent) = written?;
        if let Some(intent) = intent {
            let layer = intent.layer;
            let digest =
                (layer == SettingsLayer::OperatorPolicy).then(|| intent.digest_after.clone());
            let diff = intent.diff.clone();
            if let Err(err) = editor.record_intent(intent, true).await {
                let message = match err {
                    RecordIntentError::Audit(audit_err) => audit_err.to_string(),
                    RecordIntentError::Cancelled => {
                        "cancelled after replacement before Audit confirmation".to_owned()
                    }
                };
                return Err(TrackedRefused::AuditUnconfirmed {
                    layer,
                    digest,
                    diff,
                    error: message,
                }
                .into());
            }
        }
        Ok(answer)
    }

    /// Takes the lock, drafts `change`, persists a pre-publish recovery intent,
    /// replaces the settings file, marks the intent published, and releases the
    /// lock. Blocking.
    fn written_untracked<T, E: From<Refused>>(
        &self,
        change: impl FnOnce(&mut Draft<'_>) -> Result<Change<T>, E>,
    ) -> Result<(T, Option<PendingIntent>), E> {
        let _lock = self.lock().map_err(Refused::File)?;
        let mut draft = Draft {
            editor: self,
            machine: None,
            operator_policy: None,
            user_configuration: None,
        };
        match change(&mut draft)? {
            Change::Kept(answer) => Ok((answer, None)),
            Change::Made {
                answer,
                layer,
                kind,
                details,
            } => {
                let intent = self
                    .publish_draft(&mut draft, layer, kind, details, Vec::new(), false)
                    .map_err(|failed| match failed {
                        PublishError::Settings(err) => Refused::Settings(err),
                        PublishError::Failed { error, .. } => Refused::File(error),
                        PublishError::Cancelled => Refused::File(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "settings edit cancelled before replacement",
                        )),
                    })?;
                Ok((answer, Some(intent)))
            }
        }
    }

    /// Tracked counterpart to [`Self::written_untracked`]. Blocking.
    fn written_tracked<T, E: From<TrackedRefused>>(
        &self,
        change: impl FnOnce(&mut Draft<'_>) -> Result<TrackedChange<T>, E>,
    ) -> Result<(T, Option<PendingIntent>), E> {
        let lock_path = settings_journal::lock_path(&self.settings);
        let _lock = self
            .lock()
            .map_err(|error| TrackedRefused::publish_failed(lock_path, error))?;
        if self.cancellation.is_cancelled() {
            return Err(TrackedRefused::Cancelled.into());
        }
        let mut draft = Draft {
            editor: self,
            machine: None,
            operator_policy: None,
            user_configuration: None,
        };
        match change(&mut draft)? {
            TrackedChange::Kept(answer) => Ok((answer, None)),
            TrackedChange::Made {
                answer,
                layer,
                kind,
                details,
                diff,
            } => {
                let intent = self
                    .publish_draft(&mut draft, layer, kind, details, diff, true)
                    .map_err(TrackedRefused::from)?;
                Ok((answer, Some(intent)))
            }
        }
    }

    /// Validates the drafted changes, checks cancellation, persists a
    /// `Prepared` intent before replacement, replaces the settings file, marks
    /// the intent `Published`, and refreshes the engine's settings snapshot.
    /// Caller must hold [`settings_journal::SETTINGS_LOCK_FILE`]. Blocking.
    fn publish_draft(
        &self,
        draft: &mut Draft<'_>,
        layer: SettingsLayer,
        kind: &'static SharedTypeValue,
        details: Value,
        diff: Vec<SettingDiff>,
        check_cancel: bool,
    ) -> Result<PendingIntent, PublishError> {
        let target_path = settings_journal::target_path(&self.settings, layer).to_path_buf();
        let (existed_before, digest_before, digest_after) = {
            let drafted = draft
                .drafted(layer)
                .map_err(|refused| publish_refused(&target_path, refused))?;
            drafted.changed = true;
            (
                drafted.found.is_some(),
                policy_version(drafted.found.as_deref().unwrap_or_default()),
                policy_version(&drafted.text),
            )
        };
        draft
            .validate()
            .map_err(|refused| publish_refused(&target_path, refused))?;
        if check_cancel && self.cancellation.is_cancelled() {
            return Err(PublishError::Cancelled);
        }
        let journal_path = settings_journal::journal_path(&self.settings);
        // Persist recoverable attribution proof BEFORE replacing the settings
        // file: if proof cannot be stored, refuse before replacement (#4941).
        let mut intent = settings_journal::prepare_intent(
            &self.settings,
            DraftIntent {
                layer,
                existed_before,
                digest_before,
                digest_after,
                person: self.person.clone(),
                surface: self.surface,
                now: self.now,
                entropy_nonce: self.entropy_nonce,
                kind: kind.name.to_owned(),
                details,
                diff,
            },
        )
        .map_err(|error| PublishError::Failed {
            path: journal_path,
            error,
        })?;

        let replaced = draft.replace_files();
        if let Err((failed_path, error)) = replaced {
            settings_journal::discard_prepared(&self.settings, intent.id);
            self.settings.refresh_blocking();
            self.settings.notify_written();
            return Err(PublishError::Failed {
                path: failed_path,
                error,
            });
        }

        // The settings file replacement succeeded. Mark the intent `Published`
        // before releasing the lock so even an immediate later edit or external
        // overwrite cannot lose this original attribution (#4941).
        settings_journal::mark_published(&self.settings, intent.id);

        // The engine's own write is seen at once by what reads its snapshot of
        // the machine's settings, the Resource governor and the Audit log
        // (ADR 0140).
        self.settings.refresh_blocking();
        self.settings.notify_written();

        intent.state = settings_journal::IntentState::Published;
        Ok(intent)
    }

    /// The lock beside the Operator policy, held until it drops. Blocking.
    fn lock(&self) -> io::Result<File> {
        settings_journal::lock_files(&self.settings)
    }

    /// Records `intent` idempotently into the Audit log and clears it from the
    /// recovery journal once confirmed.
    async fn record_intent(
        &self,
        intent: PendingIntent,
        honor_cancel: bool,
    ) -> Result<(), RecordIntentError> {
        if honor_cancel && self.cancellation.is_cancelled() {
            return Err(RecordIntentError::Cancelled);
        }
        let time = intent.time.parse::<jiff::Timestamp>().unwrap_or(self.now);
        let record_fut = self.audit.record_settings_edit(&intent, time);
        let outcome = if honor_cancel {
            tokio::select! {
                biased;
                res = record_fut => res.map_err(RecordIntentError::Audit),
                () = self.cancellation.cancelled() => Err(RecordIntentError::Cancelled),
            }
        } else {
            record_fut.await.map_err(RecordIntentError::Audit)
        };
        outcome?;
        let blocking = self.owner.blocking_threads();
        settings_journal::clear_confirmed(&self.settings, &blocking, intent).await;
        Ok(())
    }
}

/// Pre-replacement failure of [`SettingsEditor::publish_draft`]: never
/// includes post-replacement `AuditUnconfirmed`.
enum PublishError {
    Settings(SettingsError),
    Cancelled,
    Failed { path: PathBuf, error: io::Error },
}

impl TrackedRefused {
    fn publish_failed(path: PathBuf, error: io::Error) -> Self {
        let reason = goodfetch_saved_file::reason_for_path(error.kind(), &path);
        Self::PublishFailed {
            path,
            error,
            reason,
        }
    }
}

impl From<PublishError> for TrackedRefused {
    fn from(failed: PublishError) -> Self {
        match failed {
            PublishError::Settings(err) => Self::Settings(err),
            PublishError::Cancelled => Self::Cancelled,
            PublishError::Failed { path, error } => Self::publish_failed(path, error),
        }
    }
}

fn publish_refused(target_path: &Path, refused: Refused) -> PublishError {
    match refused {
        Refused::Settings(err) => PublishError::Settings(err),
        Refused::File(error) => PublishError::Failed {
            path: target_path.to_path_buf(),
            error,
        },
        Refused::Unrecorded(err) => PublishError::Failed {
            path: target_path.to_path_buf(),
            error: io::Error::other(err.to_string()),
        },
    }
}

enum RecordIntentError {
    Audit(AuditError),
    Cancelled,
}

/// The machine's settings files as one edit reads and changes them, under
/// their lock.
pub(crate) struct Draft<'a> {
    editor: &'a SettingsEditor,
    machine: Option<MachineLayers>,
    operator_policy: Option<Drafted>,
    user_configuration: Option<Drafted>,
}

/// One file's text as read, and as drafted.
struct Drafted {
    found: Option<String>,
    text: String,
    changed: bool,
}

impl Draft<'_> {
    /// The machine's layers as the files hold them before the edit, read
    /// once, as a Run reads them. Blocking.
    ///
    /// # Errors
    ///
    /// As [`Settings::machine_blocking`].
    pub(crate) fn machine(&mut self) -> Result<&MachineLayers, Refused> {
        if self.machine.is_none() {
            self.machine = Some(self.editor.settings.machine_blocking()?);
        }
        Ok(self.machine.as_ref().expect("invariant: read just above"))
    }

    /// `layer`'s file as read, or `None` when there is none. Blocking.
    ///
    /// # Errors
    ///
    /// When the file cannot be read.
    pub(crate) fn found(&mut self, layer: SettingsLayer) -> Result<Option<&str>, Refused> {
        Ok(self.drafted(layer)?.found.as_deref())
    }

    /// `layer`'s file as drafted so far: as read, or new, before any
    /// [`Self::set`]. Blocking.
    ///
    /// # Errors
    ///
    /// When the file cannot be read.
    pub(crate) fn text(&mut self, layer: SettingsLayer) -> Result<&str, Refused> {
        Ok(&self.drafted(layer)?.text)
    }

    /// Inspects the durable recovery journal under the active settings lock to
    /// determine whether this actor and surface published the Operator policy
    /// transition `digest_before -> digest_after` (#4942).
    ///
    /// # Errors
    ///
    /// Returns [`TrackedRefused::PublishFailed`] if the journal file exists
    /// but cannot be read or parsed.
    pub(crate) fn policy_publication_status(
        &self,
        digest_before: &str,
        digest_after: &str,
    ) -> Result<PolicyPublicationStatus, TrackedRefused> {
        let journal_path = settings_journal::journal_path(&self.editor.settings);
        settings_journal::policy_publication_status(
            &self.editor.settings,
            &self.editor.person,
            self.editor.surface,
            digest_before,
            digest_after,
        )
        .map_err(|error| TrackedRefused::publish_failed(journal_path, error))
    }

    /// The Operator policy as drafted so far: as read, or new, before any
    /// [`Self::set`].
    ///
    /// # Errors
    ///
    /// The refusals of [`operator_policy`].
    pub(crate) fn operator_policy(&mut self) -> Result<Policy, Refused> {
        let product = self.editor.settings.product();
        let version = self.editor.version.clone();
        let text = &self.drafted(SettingsLayer::OperatorPolicy)?.text;
        Ok(operator_policy(text, product, &version)?)
    }

    /// User configuration as drafted so far: as read, or new, before any
    /// [`Self::set`].
    ///
    /// # Errors
    ///
    /// The refusals of [`user_configuration`].
    pub(crate) fn user_configuration(&mut self) -> Result<Values, Refused> {
        self.user_configuration_with_members()
            .map(|(values, _)| values)
    }

    fn user_configuration_with_members(
        &mut self,
    ) -> Result<(Values, std::collections::BTreeMap<String, Values>), Refused> {
        let product = self.editor.settings.product();
        let version = self.editor.version.clone();
        let layer = SettingsLayer::UserConfiguration;
        let text = &self.drafted(layer)?.text;
        Ok(crate::settings::user_configuration_with_members(
            layer, text, product, &version,
        )?)
    }

    /// Sets `key` to `value` in `table` of `layer`'s file, as [`set`] sets
    /// it: the file's lowest minor raised to the minor that added `key`, the
    /// first for a key the catalog lacks, which the file's read back refuses
    /// with `setting_unknown`.
    ///
    /// # Errors
    ///
    /// As [`set`].
    pub(crate) fn set(
        &mut self,
        layer: SettingsLayer,
        table: &str,
        key: &str,
        value: &Value,
    ) -> Result<(), Refused> {
        let version = self.editor.version.clone();
        let added_in = arrived_in(key).unwrap_or(ProtocolVersion { major: 0, minor: 1 });
        let drafted = self.drafted(layer)?;
        drafted.text = set(
            &drafted.text,
            table,
            key,
            value,
            format_of(layer),
            &version,
            added_in,
        )?;
        drafted.changed = true;
        Ok(())
    }

    /// Removes `key` from `table` (and top-level `clear` when
    /// `table == "settings"`) of `layer`'s file so this file no longer sets
    /// `key`, even for clearable settings where `value: null` explicitly
    /// clears to `null`.
    ///
    /// # Errors
    ///
    /// As [`remove`].
    pub(crate) fn remove(
        &mut self,
        layer: SettingsLayer,
        table: &str,
        key: &str,
    ) -> Result<(), Refused> {
        let drafted = self.drafted(layer)?;
        drafted.text = remove(&drafted.text, table, key)?;
        drafted.changed = true;
        Ok(())
    }

    /// `layer`'s file, read on first use.
    fn drafted(&mut self, layer: SettingsLayer) -> Result<&mut Drafted, Refused> {
        let files = self.editor.settings.files();
        let (slot, path) = match layer {
            SettingsLayer::OperatorPolicy => (&mut self.operator_policy, files.operator_policy()),
            _ => (&mut self.user_configuration, files.user_configuration()),
        };
        if slot.is_none() {
            let found = read(path)?;
            let text = found.clone().unwrap_or_else(|| new_file(format_of(layer)));
            *slot = Some(Drafted {
                found,
                text,
                changed: false,
            });
        }
        Ok(slot.as_mut().expect("invariant: read just above"))
    }

    /// Reads each changed file back and resolves the machine's layers so
    /// changed when the editor resolves. Blocking.
    fn validate(&mut self) -> Result<(), Refused> {
        let changed =
            |drafted: &Option<Drafted>| drafted.as_ref().is_some_and(|drafted| drafted.changed);
        let policy = changed(&self.operator_policy)
            .then(|| self.operator_policy())
            .transpose()?;
        let user = changed(&self.user_configuration)
            .then(|| self.user_configuration_with_members())
            .transpose()?;
        if let Some(host) = self.editor.resolving.clone() {
            let product = self.editor.settings.product();
            let machine = self.machine()?;
            let operator_policy = policy.unwrap_or_else(|| machine.operator_policy.clone());
            let (user_configuration, user_group_members) = user.unwrap_or_else(|| {
                (
                    machine.user_configuration.clone(),
                    machine.user_group_members.clone(),
                )
            });
            let group_member = if let Some(member) = machine.group_member.as_deref() {
                let mut combined = operator_policy
                    .group_members
                    .get(member)
                    .cloned()
                    .unwrap_or_default();
                if let Some(user_member) = user_group_members.get(member) {
                    combined.merge_from(user_member);
                }
                combined
            } else {
                Values::default()
            };
            let layers = Layers {
                host: machine.defaults_under(host),
                operator_policy,
                user_configuration,
                group_member,
                ..Layers::default()
            };
            resolve(&layers, product, product)?;
        }
        Ok(())
    }

    /// Replaces each changed file atomically via [`durable::replace`].
    /// Blocking.
    fn replace_files(&self) -> Result<(), (PathBuf, io::Error)> {
        let files = self.editor.settings.files();
        for (drafted, path) in [
            (&self.operator_policy, files.operator_policy()),
            (&self.user_configuration, files.user_configuration()),
        ] {
            if let Some(drafted) = drafted.as_ref().filter(|drafted| drafted.changed) {
                durable::create_folder(durable::parent_folder(path))
                    .map_err(|error| (path.to_path_buf(), error))?;
                durable::replace(path, drafted.text.as_bytes())
                    .map_err(|error| (path.to_path_buf(), error))?;
            }
        }
        Ok(())
    }
}

/// The format of `layer`'s file.
fn format_of(layer: SettingsLayer) -> &'static Format {
    match layer {
        SettingsLayer::OperatorPolicy => &OPERATOR_POLICY,
        _ => &USER_CONFIGURATION,
    }
}

/// A new settings file of `format`: its version alone.
fn new_file(format: &Format) -> String {
    format!("version = \"{}\"\n", format.version)
}

/// The settings file at `path`'s text, or `None` when there is none.
/// Blocking.
///
/// # Errors
///
/// When the file exists but cannot be read.
pub(crate) fn read(path: &Path) -> io::Result<Option<String>> {
    settings_journal::read_optional_text(path)
}
