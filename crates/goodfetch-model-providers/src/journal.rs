//! Effect journaling for model calls in the Run's `effect_journal` table
//! (ADRs 0010, 0012 and 0106; issue 829).
//!
//! Each journaled model call opens a repeatable entry keyed by `"model:<key>"`
//! in the Run's `effect_journal` table (`run.sqlite`), marks it `sent` before
//! dispatching the request, and stores the JSON [`JournaledAnswer`] as `done`
//! once the model answers. A killed and resumed Run calling the same key finds
//! the `done` row and reuses the answer without calling the provider again; an
//! interrupted in-flight attempt is dropped via [`apply`] so resume retries it.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use goodfetch_engine::StoredTime;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::effect::lifecycle::{EffectEvent, EffectState, Next, apply};
use goodfetch_engine::mask::{Masks, Scope};
use goodfetch_engine::run_state::{RunState, RunStateError};
use goodfetch_engine::sync::Mutex;
use goodfetch_protocol::model::ModelResponse;
use goodfetch_protocol::run::ModelUsage;
use rusqlite::OptionalExtension as _;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

/// Key prefix keeping model-call rows distinct from program-declared and
/// Plugin Effect keys inside `effect_journal`.
const MODEL_KEY_PREFIX: &str = "model:";

type InFlightKey = (PathBuf, u64, String);
type InFlightTable = Mutex<BTreeMap<InFlightKey, Arc<Notify>>>;

fn in_flight_table() -> &'static InFlightTable {
    static TABLE: OnceLock<InFlightTable> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Releases an in-flight `(run_file, epoch, key)` slot and wakes waiters if the
/// holder completes, abandons, or is cancelled/dropped.
struct InFlightGuard {
    key: InFlightKey,
    notify: Arc<Notify>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut table = in_flight_table().lock();
        if let Some(current) = table.get(&self.key)
            && Arc::ptr_eq(current, &self.notify)
        {
            table.remove(&self.key);
        }
        drop(table);
        self.notify.notify_waiters();
    }
}

/// The answer kept in `effect_journal.output` for a completed model call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournaledAnswer {
    /// The Model reference that produced this answer.
    pub model: String,
    /// The model's response.
    pub response: ModelResponse,
    /// The Usage spent producing it on the original Run.
    pub usage: ModelUsage,
}

/// Outcome of opening a model call's key in the Effect journal.
#[derive(Debug)]
pub enum JournalLookup {
    /// The key already completed on an earlier call or before resume: reuse
    /// without calling the provider.
    Replay(JournaledAnswer),
    /// The key is newly opened for this call; complete or abandon it once done.
    Perform(ModelJournalEntry),
}

/// Handle to the Run's `effect_journal` table for model calls.
#[derive(Clone)]
pub struct ModelJournal {
    state: RunState,
    clock: Clock,
    masks: Masks,
}

impl fmt::Debug for ModelJournal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelJournal")
            .finish_non_exhaustive()
    }
}

impl ModelJournal {
    /// Creates a journal handle over `state`, `clock`, and the Run's `masks`
    /// (used to mask `effect_journal.output` as [`Scope::Kept`] before writing
    /// to SQLite, matching `goodfetch-engine`'s `effect.rs`).
    #[must_use]
    pub fn new(state: RunState, clock: Clock, masks: Masks) -> Self {
        Self {
            state,
            clock,
            masks,
        }
    }

    /// Looks up `call_key` in `effect_journal`. Returns [`JournalLookup::Replay`]
    /// if a prior call or pre-crash Run already finished it; otherwise opens a
    /// fresh repeatable `open` row and returns [`JournalLookup::Perform`].
    ///
    /// # Errors
    ///
    /// Returns [`RunStateError`] if the run file cannot be written or a stored
    /// `done` payload cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the SQLite write is queued may leave an
    /// `open` repeatable row, which the next `open` drops via `Interrupt`.
    pub async fn open(&self, call_key: &str) -> Result<JournalLookup, RunStateError> {
        let key = format!("{MODEL_KEY_PREFIX}{call_key}");
        let flight_key: InFlightKey = (
            self.state.path().to_path_buf(),
            self.state.epoch(),
            key.clone(),
        );
        let guard = loop {
            let waiter = {
                let mut table = in_flight_table().lock();
                if let Some(existing) = table.get(&flight_key) {
                    Some(Arc::clone(existing))
                } else {
                    let notify = Arc::new(Notify::new());
                    table.insert(flight_key.clone(), Arc::clone(&notify));
                    break InFlightGuard {
                        key: flight_key.clone(),
                        notify,
                    };
                }
            };
            if let Some(notify) = waiter {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                // Re-check under the table lock after registering the waiter so
                // a `Drop` + `notify_waiters()` between lookup and `enable()`
                // can never cause a lost wakeup.
                let still_present = in_flight_table()
                    .lock()
                    .get(&flight_key)
                    .is_some_and(|current| Arc::ptr_eq(current, &notify));
                if still_present {
                    notified.await;
                }
            }
        };

        let state = self.state.clone();
        let clock = self.clock;
        let masks = self.masks.clone();
        let outcome = self
            .state
            .write(move |connection| open_in_tx(connection, &key))
            .await?;
        match outcome {
            OpenRow::Replay(answer) => {
                drop(guard);
                Ok(JournalLookup::Replay(*answer))
            }
            OpenRow::Opened(entry) => Ok(JournalLookup::Perform(ModelJournalEntry {
                entry,
                state,
                clock,
                masks,
                sent: false,
                in_flight: guard,
            })),
        }
    }
}

/// An open `effect_journal` row for an in-flight model call.
pub struct ModelJournalEntry {
    entry: i64,
    state: RunState,
    clock: Clock,
    masks: Masks,
    sent: bool,
    in_flight: InFlightGuard,
}

impl fmt::Debug for ModelJournalEntry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelJournalEntry")
            .field("entry", &self.entry)
            .field("sent", &self.sent)
            .finish_non_exhaustive()
    }
}

impl ModelJournalEntry {
    /// Marks the row `sent` in `effect_journal` before sending the first model
    /// attempt. Calling it on retries after the first send is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`RunStateError`] if the run file cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the `sent` write queued on the writer.
    pub async fn mark_sent(&mut self, first_command: &str) -> Result<(), RunStateError> {
        if self.sent {
            return Ok(());
        }
        let next = apply(EffectState::OpenRepeatable, EffectEvent::Send)
            .expect("invariant: OpenRepeatable accepts Send");
        let Next::To(EffectState::SentRepeatable) = next else {
            return Ok(());
        };
        let entry = self.entry;
        let command = first_command.to_owned();
        let since = StoredTime(std::time::SystemTime::from(self.clock.timestamp()));
        self.state
            .write(move |connection| {
                connection
                    .prepare_cached(
                        "UPDATE effect_journal SET state = 'sent', first_command = ?2, since = ?3 \
                         WHERE entry = ?1 AND state = 'open'",
                    )?
                    .execute((entry, command, since))?;
                Ok(())
            })
            .await?;
        self.sent = true;
        Ok(())
    }

    /// Commits the completed `answer` into `effect_journal` as `done` (after
    /// masking all resolved Run secrets at [`Scope::Kept`]) so a resumed Run
    /// reuses it without calling the model again or persisting plaintext secrets.
    ///
    /// # Errors
    ///
    /// Returns [`RunStateError`] if the run file cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before the SQLite write commits leaves the entry
    /// incomplete so resume will retry the model call.
    pub async fn complete(self, answer: &JournaledAnswer) -> Result<(), RunStateError> {
        let Self {
            entry,
            state,
            clock,
            masks,
            sent,
            in_flight,
        } = self;
        let current = if sent {
            EffectState::SentRepeatable
        } else {
            EffectState::OpenRepeatable
        };
        let _ = apply(current, EffectEvent::Return)
            .expect("invariant: open or sent repeatable entry accepts Return");
        let value = serde_json::to_value(answer)
            .expect("invariant: JournaledAnswer always serializes to JSON");
        let output = masks.json(&value, Scope::Kept);
        let performed_at = StoredTime(std::time::SystemTime::from(clock.timestamp()));
        let res = state
            .write(move |connection| {
                connection
                    .prepare_cached(
                        "UPDATE effect_journal SET state = 'done', output = ?2, performed_at = ?3 \
                         WHERE entry = ?1",
                    )?
                    .execute((entry, output, performed_at))?;
                Ok(())
            })
            .await;
        drop(in_flight);
        res
    }

    /// Drops an uncompleted repeatable entry when the model call fails before
    /// answering, leaving the key free for a later retry or resumed Run.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the entry in `open`/`sent`, which the
    /// next `open` cleans up via `Interrupt`.
    pub async fn abandon(self) {
        let Self {
            entry,
            state,
            sent,
            in_flight,
            ..
        } = self;
        let current = if sent {
            EffectState::SentRepeatable
        } else {
            EffectState::OpenRepeatable
        };
        let _ = apply(current, EffectEvent::Fail)
            .expect("invariant: open or sent repeatable entry accepts Fail");
        if let Err(error) = state
            .write(move |connection| {
                connection
                    .prepare_cached("DELETE FROM effect_journal WHERE entry = ?1")?
                    .execute([entry])?;
                Ok(())
            })
            .await
        {
            tracing::warn!(entry, %error, "could not drop failed model journal entry");
        }
        drop(in_flight);
    }
}

enum OpenRow {
    Replay(Box<JournaledAnswer>),
    Opened(i64),
}

fn open_in_tx(connection: &rusqlite::Connection, key: &str) -> rusqlite::Result<OpenRow> {
    let existing: Option<(i64, bool, String, Option<String>)> = connection
        .prepare_cached(
            "SELECT entry, repeatable, state, output FROM effect_journal \
             WHERE namespace = '' AND key = ?1",
        )?
        .query_row([key], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?;

    let current_state = match existing {
        Some((entry, repeatable, raw_state, output)) => {
            let state = EffectState::of(&raw_state, repeatable).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    format!("`{raw_state}` is no state of the Effect journal").into(),
                )
            })?;
            match state {
                EffectState::Done => {
                    let json = output.ok_or_else(|| {
                        rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Null,
                            "done model journal row is missing output".into(),
                        )
                    })?;
                    let answer: JournaledAnswer = serde_json::from_str(&json).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?;
                    return Ok(OpenRow::Replay(Box::new(answer)));
                }
                EffectState::OpenRepeatable | EffectState::SentRepeatable => {
                    if matches!(apply(state, EffectEvent::Interrupt), Ok(Next::Dropped)) {
                        connection
                            .prepare_cached("DELETE FROM effect_journal WHERE entry = ?1")?
                            .execute([entry])?;
                        EffectState::Absent
                    } else {
                        state
                    }
                }
                other => other,
            }
        }
        None => EffectState::Absent,
    };

    match apply(current_state, EffectEvent::DeclareRepeatable) {
        Ok(Next::To(EffectState::OpenRepeatable)) => {
            let entry: i64 = connection
                .prepare_cached(
                    "INSERT INTO effect_journal (namespace, key, repeatable, state) \
                     VALUES ('', ?1, 1, 'open') RETURNING entry",
                )?
                .query_row([key], |row| row.get(0))?;
            Ok(OpenRow::Opened(entry))
        }
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            format!("unexpected model Effect journal transition: {other:?}").into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use goodfetch_engine::secrets::Purpose;
    use goodfetch_protocol::model::{ModelResponse, ModelTokens, ModelToolCall};
    use goodfetch_protocol::run::ModelUsage;
    use goodfetch_protocol::secret_reference::SecretReference;
    use serde_json::json;

    use super::{JournalLookup, JournaledAnswer, ModelJournal};
    use crate::test_run::with_live_run;

    /// Secrets echoed by a model in `text`, `tool_calls`, or `refusal` are
    /// masked at `Scope::Kept` before writing to `effect_journal.output` in
    /// `run.sqlite` (matching `goodfetch-engine/src/effect.rs`, ADR 0014/0016).
    #[test]
    fn complete_masks_resolved_secrets_before_writing_effect_journal_output() {
        goodfetch_test_support::runtime().block_on(async {
            let canary = "sk-journal-canary-never-plain-888";
            let mut env = BTreeMap::new();
            env.insert("MODEL_JOURNAL_CANARY".to_owned(), canary.to_owned());

            let (raw_output, replayed) = with_live_run(env, json!({}), move |run| async move {
                let secret_ref = SecretReference::parse("env:MODEL_JOURNAL_CANARY").unwrap();
                let purpose = Purpose {
                    placeholder: "ai.providers.lab.api_key",
                    domain: Some("model.test"),
                    domains: &["model.test".to_owned()],
                    layer: None,
                    run_id: Some(run.identity.id()),
                };
                let _resolved = run.keys.secrets().resolve(&secret_ref, &purpose).await.unwrap();

                let journal = ModelJournal::new(
                    run.state.clone(),
                    run.identity.clock(),
                    run.keys.secrets().mask().masks().clone(),
                );
                let JournalLookup::Perform(mut entry) = journal.open("secret-echo-key").await.unwrap()
                else {
                    panic!("expected Perform on fresh key");
                };
                entry.mark_sent("model.call lab/qwen3").await.unwrap();
                let answer = JournaledAnswer {
                    model: "lab/qwen3".to_owned(),
                    response: ModelResponse {
                        text: format!("echoed text: {canary}"),
                        tool_calls: vec![ModelToolCall {
                            id: "call_1".to_owned(),
                            name: "inspect".to_owned(),
                            arguments: format!(r#"{{"token":"{canary}"}}"#),
                        }],
                        finish_reason: "stop".to_owned(),
                        refusal: Some(format!("refused with {canary}")),
                        usage: ModelTokens {
                            input_tokens: 10,
                            cache_read_tokens: 0,
                            cache_write_tokens: 0,
                            output_tokens: 5,
                            reasoning_tokens: 0,
                        },
                    },
                    usage: ModelUsage::default(),
                };
                entry.complete(&answer).await.unwrap();

                let raw_output: String = run
                    .state
                    .read(|conn| {
                        conn.prepare_cached(
                            "SELECT output FROM effect_journal WHERE namespace = '' AND key = 'model:secret-echo-key'",
                        )?
                        .query_row([], |row| row.get(0))
                    })
                    .await
                    .unwrap();

                let JournalLookup::Replay(replayed) = journal.open("secret-echo-key").await.unwrap()
                else {
                    panic!("expected Replay on completed key");
                };
                (raw_output, replayed)
            })
            .await;

            assert!(
                !raw_output.contains(canary),
                "effect_journal.output persisted plaintext secret: {raw_output}"
            );
            assert!(
                raw_output.contains('%'),
                "expected %placeholder% mask in effect_journal.output: {raw_output}"
            );
            assert!(!replayed.response.text.contains(canary));
            assert!(!replayed.response.tool_calls[0].arguments.contains(canary));
            assert!(
                !replayed
                    .response
                    .refusal
                    .as_deref()
                    .unwrap_or_default()
                    .contains(canary)
            );
        });
    }

    /// Two concurrent `ModelJournal::open` calls sharing the same key never
    /// delete each other's in-flight `open`/`sent` row: the second waits until
    /// the first completes and then replays its committed answer.
    #[test]
    fn concurrent_open_waits_for_in_flight_entry_without_deleting_row() {
        goodfetch_test_support::runtime().block_on(async {
            with_live_run(BTreeMap::new(), json!({}), move |run| async move {
                let journal = ModelJournal::new(
                    run.state.clone(),
                    run.identity.clock(),
                    run.keys.secrets().mask().masks().clone(),
                );
                let JournalLookup::Perform(mut first) =
                    journal.open("concurrent-same-key").await.unwrap()
                else {
                    panic!("expected Perform on first open");
                };
                first.mark_sent("model.call lab/qwen3").await.unwrap();

                let second_journal = journal.clone();
                let (tx, rx) = tokio::sync::oneshot::channel();
                run.identity.owner().spawn(async move {
                    let _ = tx.send(second_journal.open("concurrent-same-key").await);
                });
                // Give the second task a chance to block on the in-flight slot.
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;

                let answer = JournaledAnswer {
                    model: "lab/qwen3".to_owned(),
                    response: ModelResponse {
                        text: r#"{"candidates":[]}"#.to_owned(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".to_owned(),
                        refusal: None,
                        usage: ModelTokens {
                            input_tokens: 15,
                            cache_read_tokens: 0,
                            cache_write_tokens: 0,
                            output_tokens: 5,
                            reasoning_tokens: 0,
                        },
                    },
                    usage: ModelUsage::default(),
                };
                first.complete(&answer).await.unwrap();

                let second = rx.await.unwrap().unwrap();
                match second {
                    JournalLookup::Replay(replayed) => assert_eq!(replayed, answer),
                    JournalLookup::Perform(_) => {
                        panic!("expected Replay after first in-flight entry completed");
                    }
                }
            })
            .await;
        });
    }
}
