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
//! records the change in the Audit log: a change it cannot record stays
//! made, and the edit answers that it is unrecorded.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::catalog::{ProtocolVersion, SharedTypeValue};
use goodfetch_protocol::connection::{ProductVersion, Surface};
use goodfetch_protocol::formats::{Format, OPERATOR_POLICY, USER_CONFIGURATION};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::settings::edit::SettingDiff;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::audit::{
    AuditError, AuditLog, IntentState, Origin, PendingIntent, SETTINGS_LOCK_FILE,
    clear_confirmed_settings_intent, ensure_settings_journal_id, lock_settings_files,
    read_settings_journal, reconcile_prepared_intents, recover_pending_settings_journal,
    settings_journal_path, settings_target_path, write_settings_journal,
};
use crate::composition::CallContext;
use crate::durable;
use crate::settings::{
    HostDefaults, Layers, MachineLayers, Policy, Settings, SettingsError, Values, arrived_in,
    operator_policy, policy_version, resolve, set,
};
use crate::tasks::TaskOwner;

/// Outcome of inspecting the durable settings recovery journal for a prior
/// Operator policy transition `digest_before -> digest_after` (#4942).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PolicyPublicationStatus {
    /// This actor and surface published `digest_before -> digest_after` and
    /// its Audit log entry is confirmed.
    Confirmed,
    /// This actor and surface published `digest_before -> digest_after`, but
    /// its Audit log entry is still pending confirmation.
    PendingUnconfirmed { diff: Vec<SettingDiff> },
    /// No confirmed or pending publication by this actor and surface proves
    /// `digest_before -> digest_after` (e.g. an external hand edit or another
    /// actor's write).
    Unverified,
}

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
        recover_pending_settings_journal(&self.settings, &self.audit, &self.owner).await;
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
        recover_pending_settings_journal(&self.settings, &self.audit, &self.owner).await;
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
                    .map_err(|tracked| match tracked {
                        TrackedRefused::Settings(err) => Refused::Settings(err),
                        TrackedRefused::PublishFailed { error, .. } => Refused::File(error),
                        TrackedRefused::Cancelled => Refused::File(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "settings edit cancelled before replacement",
                        )),
                        TrackedRefused::AuditUnconfirmed { error, .. } => {
                            Refused::File(io::Error::other(error))
                        }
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
        let lock_path = folder_of(self.settings.files().operator_policy()).join(SETTINGS_LOCK_FILE);
        let _lock = self.lock().map_err(|error| TrackedRefused::PublishFailed {
            path: lock_path,
            error,
        })?;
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
                let intent = self.publish_draft(&mut draft, layer, kind, details, diff, true)?;
                Ok((answer, Some(intent)))
            }
        }
    }

    /// Validates the drafted changes, checks cancellation, persists a
    /// `Prepared` intent before replacement, replaces the settings file, marks
    /// the intent `Published`, and refreshes the engine's settings snapshot.
    /// Caller must hold [`LOCK_FILE`]. Blocking.
    fn publish_draft(
        &self,
        draft: &mut Draft<'_>,
        layer: SettingsLayer,
        kind: &'static SharedTypeValue,
        details: Value,
        diff: Vec<SettingDiff>,
        check_cancel: bool,
    ) -> Result<PendingIntent, TrackedRefused> {
        let target_path = settings_target_path(&self.settings, layer).to_path_buf();
        let (existed_before, digest_before, digest_after) = {
            let drafted = draft.drafted(layer).map_err(|refused| match refused {
                Refused::Settings(err) => TrackedRefused::Settings(err),
                Refused::File(error) => TrackedRefused::PublishFailed {
                    path: target_path.clone(),
                    error,
                },
                Refused::Unrecorded(err) => TrackedRefused::PublishFailed {
                    path: target_path.clone(),
                    error: io::Error::other(err.to_string()),
                },
            })?;
            drafted.changed = true;
            (
                drafted.found.is_some(),
                policy_version(drafted.found.as_deref().unwrap_or_default()),
                policy_version(&drafted.text),
            )
        };
        draft.validate().map_err(|refused| match refused {
            Refused::Settings(err) => TrackedRefused::Settings(err),
            Refused::File(error) => TrackedRefused::PublishFailed {
                path: target_path.clone(),
                error,
            },
            Refused::Unrecorded(err) => TrackedRefused::PublishFailed {
                path: target_path.clone(),
                error: io::Error::other(err.to_string()),
            },
        })?;
        if check_cancel && self.cancellation.is_cancelled() {
            return Err(TrackedRefused::Cancelled);
        }
        let journal_path = settings_journal_path(&self.settings);
        let mut journal = read_settings_journal(&journal_path).map_err(|error| {
            TrackedRefused::PublishFailed {
                path: journal_path.clone(),
                error,
            }
        })?;
        reconcile_prepared_intents(&mut journal, &self.settings);
        ensure_settings_journal_id(&mut journal, &journal_path, self.now);
        journal.next_id += 1;
        let id = journal.next_id;
        let intent = PendingIntent {
            id,
            idempotency_key: format!("settings-edit:{}:{id}", journal.journal_id),
            layer,
            existed_before,
            digest_before,
            digest_after,
            state: IntentState::Prepared,
            person: self.person.clone(),
            surface: self.surface,
            time: self.now.to_string(),
            kind: kind.name.to_owned(),
            details,
            diff,
        };
        journal.pending.push(intent.clone());
        // Persist recoverable attribution proof BEFORE replacing the settings
        // file: if proof cannot be stored, refuse before replacement (#4941).
        write_settings_journal(&journal_path, &journal).map_err(|error| {
            TrackedRefused::PublishFailed {
                path: journal_path.clone(),
                error,
            }
        })?;

        let replaced = draft.replace_files();
        if let Err((failed_path, error)) = replaced {
            journal.pending.retain(|entry| entry.id != id);
            let _ = write_settings_journal(&journal_path, &journal);
            self.settings.refresh_blocking();
            self.settings.notify_written();
            return Err(TrackedRefused::PublishFailed {
                path: failed_path,
                error,
            });
        }

        // The settings file replacement succeeded. Mark the intent `Published`
        // before releasing the lock so even an immediate later edit or external
        // overwrite cannot lose this original attribution (#4941).
        if let Some(entry) = journal.pending.iter_mut().find(|entry| entry.id == id) {
            entry.state = IntentState::Published;
        }
        let _ = write_settings_journal(&journal_path, &journal);

        // The engine's own write is seen at once by what reads its snapshot of
        // the machine's settings, the Resource governor and the Audit log
        // (ADR 0140).
        self.settings.refresh_blocking();
        self.settings.notify_written();

        let mut published = intent;
        published.state = IntentState::Published;
        Ok(published)
    }

    /// The lock beside the Operator policy, held until it drops. Blocking.
    fn lock(&self) -> io::Result<File> {
        lock_settings_files(&self.settings)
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
        let origin = Origin {
            actor: Actor::Person {
                name: intent.person.clone(),
            },
            surface: Some(intent.surface),
            layer: Some(intent.layer),
            run_id: None,
        };
        let time = intent.time.parse::<jiff::Timestamp>().unwrap_or(self.now);
        let record_fut = self.audit.record_idempotent(
            intent.idempotency_key.clone(),
            origin,
            intent.kind.clone(),
            intent.details.clone(),
            time,
        );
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
        clear_confirmed_settings_intent(&self.settings, &self.owner, intent).await;
        Ok(())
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
        let journal_path = settings_journal_path(&self.editor.settings);
        let mut journal = read_settings_journal(&journal_path).map_err(|error| {
            TrackedRefused::PublishFailed {
                path: journal_path.clone(),
                error,
            }
        })?;
        if reconcile_prepared_intents(&mut journal, &self.editor.settings) {
            let _ = write_settings_journal(&journal_path, &journal);
        }
        let same_actor = |person: &str, surface: Surface| {
            person == self.editor.person && surface == self.editor.surface
        };
        if let Some(pending) = journal.pending.iter().find(|entry| {
            entry.layer == SettingsLayer::OperatorPolicy
                && entry.state == IntentState::Published
                && entry.digest_before == digest_before
                && entry.digest_after == digest_after
                && same_actor(&entry.person, entry.surface)
        }) {
            return Ok(PolicyPublicationStatus::PendingUnconfirmed {
                diff: pending.diff.clone(),
            });
        }
        let has_other_pending = journal.pending.iter().any(|entry| {
            entry.layer == SettingsLayer::OperatorPolicy
                && entry.state == IntentState::Published
                && entry.digest_before == digest_before
                && entry.digest_after == digest_after
        });
        if !has_other_pending
            && journal.confirmed_policies.iter().any(|entry| {
                entry.digest_before == digest_before
                    && entry.digest_after == digest_after
                    && same_actor(&entry.person, entry.surface)
            })
        {
            return Ok(PolicyPublicationStatus::Confirmed);
        }
        Ok(PolicyPublicationStatus::Unverified)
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
                durable::create_folder(folder_of(path))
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

/// The folder of the file at `path`.
fn folder_of(path: &Path) -> &Path {
    path.parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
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
    #[expect(
        clippy::disallowed_methods,
        reason = "an edit's file work runs under the engine's blocking policy"
    )]
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
