//! Durable pre-publish recovery journal and lock beside the Operator policy
//! (spec #4878, issues #4941 and #4942).
//!
//! Settings edits hold [`SETTINGS_LOCK_FILE`] across read, validation,
//! pre-replacement intent persistence, atomic file replacement, and `Published`
//! marking, releasing the lock before awaiting the Audit log writer. If a
//! crash, cancellation after replacement, or Audit storage outage prevents
//! confirmation, the pending intent preserves the original actor, surface,
//! timestamp, and redacted diff so restart or the next settings edit recovers
//! exactly one idempotent Audit entry without overwriting later file changes.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::settings::edit::{OPERATOR_POLICY_WRITTEN, SettingDiff};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::{AuditLog, Origin};
use crate::durable;
use crate::settings::{Settings, policy_version};
use crate::sync::{Ordering, StaticAtomicU64};
use crate::tasks::BlockingThreads;

/// The lock file beside the Operator policy, held during settings edits and
/// journal updates.
pub(crate) const SETTINGS_LOCK_FILE: &str = "operator-policy.lock";

/// The durable settings-edit Audit recovery journal beside
/// [`SETTINGS_LOCK_FILE`] (spec #4878, issues #4941 and #4942).
pub(crate) const SETTINGS_JOURNAL_FILE: &str = "settings-audit-journal.json";

/// Process-wide monotonic nonce mixed into freshly created journal IDs so
/// recreating a deleted journal under a fixed/coarse clock can never collide
/// with prior rows in SQLite's `idempotent_entries` table (#4941).
static JOURNAL_NONCE: StaticAtomicU64 = StaticAtomicU64::new(1);

/// Outcome of inspecting the durable settings recovery journal for a prior
/// Operator policy transition `digest_before -> digest_after` (#4942).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PolicyPublicationStatus {
    /// This actor and surface published `digest_before -> digest_after` as the
    /// latest `config.policy_write` transition and its Audit log entry is
    /// confirmed.
    Confirmed,
    /// This actor and surface published `digest_before -> digest_after` as the
    /// latest `config.policy_write` transition, but its Audit log entry is
    /// still pending confirmation.
    PendingUnconfirmed { diff: Vec<SettingDiff> },
    /// No latest confirmed or pending `config.policy_write` publication by
    /// this actor and surface proves `digest_before -> digest_after` (e.g. an
    /// external hand edit, another actor's write, or a superseded transition).
    Unverified,
}

/// Inputs to persist a `Prepared` settings-edit recovery intent before file
/// replacement.
pub(crate) struct DraftIntent {
    pub(crate) layer: SettingsLayer,
    pub(crate) existed_before: bool,
    pub(crate) digest_before: String,
    pub(crate) digest_after: String,
    pub(crate) person: String,
    pub(crate) surface: Surface,
    pub(crate) now: Timestamp,
    pub(crate) entropy_nonce: u64,
    pub(crate) kind: String,
    pub(crate) details: Value,
    pub(crate) diff: Vec<SettingDiff>,
}

/// Durable pre-publish recovery journal stored beside [`SETTINGS_LOCK_FILE`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AuditJournal {
    /// Unique identifier for this journal instance so idempotency keys never
    /// collide across majors or recreated folders.
    #[serde(default)]
    journal_id: String,
    /// Monotonic intent counter.
    #[serde(default)]
    next_id: u64,
    /// Settings edits awaiting Audit log confirmation.
    #[serde(default)]
    pending: Vec<PendingIntent>,
    /// Highest `OperatorPolicy` intent ID whose confirmation has been recorded,
    /// preventing out-of-order confirmations from reviving an older transition.
    #[serde(default)]
    last_confirmed_policy_id: u64,
    /// Latest confirmed `config.policy_write` publication, or `None` if no
    /// `config.policy_write` has confirmed or a non-`policy_write` Operator
    /// policy edit superseded it (#4942).
    #[serde(default)]
    confirmed_policy: Option<ConfirmedPolicyPublication>,
}

/// Lifecycle state of a pending recovery intent in [`AuditJournal`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IntentState {
    /// Persisted before `durable::replace`; reconciled against the target file
    /// on recovery to tell whether replacement actually happened before a crash.
    Prepared,
    /// Confirmed replaced on disk; must be recorded into the Audit log once
    /// without rewriting the settings file.
    Published,
}

/// One pending settings-edit Audit record preserved across crashes, restarts,
/// and Audit storage outages (#4941).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingIntent {
    pub(crate) id: u64,
    pub(crate) idempotency_key: String,
    pub(crate) layer: SettingsLayer,
    pub(crate) existed_before: bool,
    pub(crate) digest_before: String,
    pub(crate) digest_after: String,
    pub(crate) state: IntentState,
    pub(crate) person: String,
    pub(crate) surface: Surface,
    pub(crate) time: String,
    pub(crate) kind: String,
    pub(crate) details: Value,
    #[serde(default)]
    pub(crate) diff: Vec<SettingDiff>,
}

/// Latest confirmed `config.policy_write` publication recorded once its Audit
/// log entry is confirmed (#4942).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ConfirmedPolicyPublication {
    digest_before: String,
    digest_after: String,
    person: String,
    surface: Surface,
}

/// Path of [`SETTINGS_LOCK_FILE`] beside the Operator policy.
pub(crate) fn lock_path(settings: &Settings) -> PathBuf {
    durable::parent_folder(settings.files().operator_policy()).join(SETTINGS_LOCK_FILE)
}

/// Path of [`SETTINGS_JOURNAL_FILE`] beside the Operator policy.
pub(crate) fn journal_path(settings: &Settings) -> PathBuf {
    durable::parent_folder(settings.files().operator_policy()).join(SETTINGS_JOURNAL_FILE)
}

/// Path of `layer`'s machine settings file.
pub(crate) fn target_path(settings: &Settings, layer: SettingsLayer) -> &Path {
    match layer {
        SettingsLayer::OperatorPolicy => settings.files().operator_policy(),
        _ => settings.files().user_configuration(),
    }
}

/// The lock beside the Operator policy, held until it drops. Blocking.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0140: a file opened on no counted row yet; the Shared paths audit moves it onto its counted function"
)]
pub(crate) fn lock_files(settings: &Settings) -> io::Result<File> {
    let folder = durable::parent_folder(settings.files().operator_policy());
    durable::create_folder(folder)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(folder.join(SETTINGS_LOCK_FILE))?;
    file.lock()?;
    Ok(file)
}

/// Reads `path` as UTF-8 text, or `None` when the file does not exist.
/// Blocking.
pub(crate) fn read_optional_text(path: &Path) -> io::Result<Option<String>> {
    #[expect(
        clippy::disallowed_methods,
        reason = "settings file and recovery journal reads run under the engine's blocking policy"
    )]
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Persists a `Prepared` intent before atomic settings file replacement.
/// Caller must hold [`SETTINGS_LOCK_FILE`]. Blocking.
pub(crate) fn prepare_intent(settings: &Settings, draft: DraftIntent) -> io::Result<PendingIntent> {
    let path = journal_path(settings);
    let mut journal = read_journal(&path)?;
    reconcile_prepared_intents(&mut journal, settings);
    ensure_journal_id(
        &mut journal,
        &path,
        draft.now,
        draft.entropy_nonce,
        &draft.digest_before,
        &draft.digest_after,
    );
    journal.next_id += 1;
    let id = journal.next_id;
    let intent = PendingIntent {
        id,
        idempotency_key: format!("settings-edit:{}:{id}", journal.journal_id),
        layer: draft.layer,
        existed_before: draft.existed_before,
        digest_before: draft.digest_before,
        digest_after: draft.digest_after,
        state: IntentState::Prepared,
        person: draft.person,
        surface: draft.surface,
        time: draft.now.to_string(),
        kind: draft.kind,
        details: draft.details,
        diff: draft.diff,
    };
    journal.pending.push(intent.clone());
    write_journal(&path, &journal)?;
    Ok(intent)
}

/// Removes an unreplaced `Prepared` intent after `replace_files` failed.
/// Caller must hold [`SETTINGS_LOCK_FILE`]. Blocking.
pub(crate) fn discard_prepared(settings: &Settings, intent_id: u64) {
    let path = journal_path(settings);
    let Ok(mut journal) = read_journal(&path) else {
        return;
    };
    let before_len = journal.pending.len();
    journal.pending.retain(|entry| entry.id != intent_id);
    if journal.pending.len() != before_len
        && let Err(error) = write_journal(&path, &journal)
    {
        tracing::warn!(
            %error,
            path = %path.display(),
            intent_id,
            "could not discard unreplaced settings-edit recovery intent"
        );
    }
}

/// Marks `intent_id` as `Published` right after `replace_files` succeeded so
/// even an immediate later edit or external overwrite cannot lose this
/// original attribution (#4941). Caller must hold [`SETTINGS_LOCK_FILE`].
/// Blocking.
pub(crate) fn mark_published(settings: &Settings, intent_id: u64) {
    let path = journal_path(settings);
    let Ok(mut journal) = read_journal(&path) else {
        return;
    };
    if let Some(entry) = journal
        .pending
        .iter_mut()
        .find(|entry| entry.id == intent_id)
    {
        entry.state = IntentState::Published;
        if let Err(error) = write_journal(&path, &journal) {
            tracing::warn!(
                %error,
                path = %path.display(),
                intent_id,
                "could not mark settings-edit recovery intent published"
            );
        }
    }
}

/// Inspects the durable recovery journal under [`SETTINGS_LOCK_FILE`] to
/// determine whether `(person, surface)` published the latest Operator policy
/// transition `digest_before -> digest_after` via `config.policy_write` (#4942).
/// Blocking.
pub(crate) fn policy_publication_status(
    settings: &Settings,
    person: &str,
    surface: Surface,
    digest_before: &str,
    digest_after: &str,
) -> io::Result<PolicyPublicationStatus> {
    let path = journal_path(settings);
    let mut journal = read_journal(&path)?;
    if reconcile_prepared_intents(&mut journal, settings)
        && let Err(error) = write_journal(&path, &journal)
    {
        tracing::warn!(
            %error,
            path = %path.display(),
            "could not persist reconciled settings-edit recovery journal"
        );
    }
    let same_actor = |entry_person: &str, entry_surface: Surface| {
        entry_person == person && entry_surface == surface
    };
    // If any Operator policy publication is still pending Audit confirmation,
    // only the latest pending intent can represent the current disk state.
    if let Some(latest_pending) = journal
        .pending
        .iter()
        .filter(|entry| {
            entry.layer == SettingsLayer::OperatorPolicy && entry.state == IntentState::Published
        })
        .max_by_key(|entry| entry.id)
    {
        if latest_pending.kind == OPERATOR_POLICY_WRITTEN.name
            && latest_pending.digest_before == digest_before
            && latest_pending.digest_after == digest_after
            && same_actor(&latest_pending.person, latest_pending.surface)
        {
            return Ok(PolicyPublicationStatus::PendingUnconfirmed {
                diff: latest_pending.diff.clone(),
            });
        }
        return Ok(PolicyPublicationStatus::Unverified);
    }
    if let Some(confirmed) = &journal.confirmed_policy
        && confirmed.digest_before == digest_before
        && confirmed.digest_after == digest_after
        && same_actor(&confirmed.person, confirmed.surface)
    {
        return Ok(PolicyPublicationStatus::Confirmed);
    }
    Ok(PolicyPublicationStatus::Unverified)
}

/// Recovers any pending settings-edit Audit intents left behind by an earlier
/// crash, cancellation after replacement, or Audit storage outage (#4941).
/// Fast-paths with zero locks and zero SQLite calls when no pending intents
/// exist on disk.
pub(crate) async fn recover_pending(
    settings: &Settings,
    audit: &AuditLog,
    blocking: &BlockingThreads,
) {
    let path = journal_path(settings);
    let settings_for_load = settings.clone();
    let pending: Vec<PendingIntent> = blocking
        .run(move || {
            if !has_pending_intents_fast(&path) {
                return Vec::new();
            }
            let Ok(_lock) = lock_files(&settings_for_load) else {
                return Vec::new();
            };
            let Ok(mut journal) = read_journal(&path) else {
                return Vec::new();
            };
            if reconcile_prepared_intents(&mut journal, &settings_for_load)
                && let Err(error) = write_journal(&path, &journal)
            {
                tracing::warn!(
                    %error,
                    path = %path.display(),
                    "could not persist reconciled settings-edit recovery journal"
                );
            }
            journal
                .pending
                .into_iter()
                .filter(|entry| entry.state == IntentState::Published)
                .collect()
        })
        .await;

    for intent in pending {
        let origin = Origin {
            actor: Actor::Person {
                name: intent.person.clone(),
            },
            surface: Some(intent.surface),
            layer: Some(intent.layer),
            run_id: None,
        };
        let Ok(time) = intent.time.parse::<Timestamp>() else {
            continue;
        };
        match audit
            .record_idempotent(
                intent.idempotency_key.clone(),
                origin,
                intent.kind.clone(),
                intent.details.clone(),
                time,
            )
            .await
        {
            Ok(_) => {
                clear_confirmed(settings, blocking, intent).await;
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    intent_id = intent.id,
                    "pending settings-edit Audit recovery failed; it will retry on next restart or edit"
                );
                break;
            }
        }
    }
}

/// Removes a confirmed `intent` from the durable journal under lock and
/// updates the latest confirmed Operator policy evidence for `#4942`.
pub(crate) async fn clear_confirmed(
    settings: &Settings,
    blocking: &BlockingThreads,
    intent: PendingIntent,
) {
    let settings_clone = settings.clone();
    blocking
        .run(move || {
            let Ok(_lock) = lock_files(&settings_clone) else {
                return;
            };
            let path = journal_path(&settings_clone);
            let Ok(mut journal) = read_journal(&path) else {
                return;
            };
            let before_len = journal.pending.len();
            journal.pending.retain(|entry| entry.id != intent.id);
            let mut updated_policy = false;
            if intent.layer == SettingsLayer::OperatorPolicy
                && intent.id > journal.last_confirmed_policy_id
            {
                journal.last_confirmed_policy_id = intent.id;
                journal.confirmed_policy = (intent.kind == OPERATOR_POLICY_WRITTEN.name).then_some(
                    ConfirmedPolicyPublication {
                        digest_before: intent.digest_before,
                        digest_after: intent.digest_after,
                        person: intent.person,
                        surface: intent.surface,
                    },
                );
                updated_policy = true;
            }
            if (journal.pending.len() != before_len || updated_policy)
                && let Err(error) = write_journal(&path, &journal)
            {
                tracing::warn!(
                    %error,
                    path = %path.display(),
                    intent_id = intent.id,
                    "could not persist confirmed settings-edit journal cleanup"
                );
            }
        })
        .await;
}

/// Lock-free fast-path check for whether `journal_path` exists and holds any
/// pending intents.
fn has_pending_intents_fast(path: &Path) -> bool {
    match read_optional_text(path) {
        Ok(Some(text)) => serde_json::from_str::<AuditJournal>(&text)
            .is_ok_and(|journal| !journal.pending.is_empty()),
        Ok(None) | Err(_) => false,
    }
}

/// Reconciles any `Prepared` intents left by a crash between intent write and
/// `Published` mark against the target settings file on disk.
fn reconcile_prepared_intents(journal: &mut AuditJournal, settings: &Settings) -> bool {
    let mut changed = false;
    let mut keep = Vec::with_capacity(journal.pending.len());
    for mut intent in journal.pending.drain(..) {
        if intent.state == IntentState::Prepared {
            let path = target_path(settings, intent.layer);
            match read_optional_text(path) {
                Ok(on_disk) => {
                    let on_disk_digest = policy_version(on_disk.as_deref().unwrap_or_default());
                    let replaced = on_disk_digest == intent.digest_after
                        && (intent.digest_before != intent.digest_after
                            || (!intent.existed_before && on_disk.is_some()));
                    changed = true;
                    if replaced {
                        intent.state = IntentState::Published;
                        keep.push(intent);
                    }
                }
                Err(_) => {
                    keep.push(intent);
                }
            }
        } else {
            keep.push(intent);
        }
    }
    journal.pending = keep;
    changed
}

fn ensure_journal_id(
    journal: &mut AuditJournal,
    path: &Path,
    now: Timestamp,
    entropy_nonce: u64,
    digest_before: &str,
    digest_after: &str,
) {
    if journal.journal_id.is_empty() {
        let mut hasher = Sha256::new();
        hasher.update(path.to_string_lossy().as_bytes());
        hasher.update(now.as_nanosecond().to_le_bytes());
        hasher.update(std::process::id().to_le_bytes());
        hasher.update(JOURNAL_NONCE.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        hasher.update(entropy_nonce.to_le_bytes());
        hasher.update(digest_before.as_bytes());
        hasher.update(digest_after.as_bytes());
        let digest = hasher.finalize();
        journal.journal_id = data_encoding::HEXLOWER.encode(&digest[..16]);
    }
}

fn read_journal(path: &Path) -> io::Result<AuditJournal> {
    match read_optional_text(path)? {
        None => Ok(AuditJournal::default()),
        Some(text) => serde_json::from_str(&text).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("settings Audit recovery journal is invalid: {error}"),
            )
        }),
    }
}

fn write_journal(path: &Path, journal: &AuditJournal) -> io::Result<()> {
    let bytes = serde_json::to_vec(journal)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    durable::create_folder(durable::parent_folder(path))?;
    durable::replace(path, &bytes)
}
