//! Effect journaling for model calls in the Run's `effect_journal` table
//! (ADRs 0010, 0012 and 0106; issue 829).
//!
//! Each journaled model call opens a repeatable entry keyed by `"model:<key>"`
//! in the Run's `effect_journal` table (`run.sqlite`), marks it `sent` before
//! dispatching the request, and stores the JSON [`JournaledAnswer`] as `done`
//! once the model answers. A killed and resumed Run calling the same key finds
//! the `done` row and reuses the answer without calling the provider again; an
//! interrupted in-flight attempt is dropped via [`apply`] so resume retries it.

use std::fmt;

use goodfetch_engine::StoredTime;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::effect::lifecycle::{EffectEvent, EffectState, Next, apply};
use goodfetch_engine::run_state::{RunState, RunStateError};
use goodfetch_protocol::model::ModelResponse;
use goodfetch_protocol::run::ModelUsage;
use rusqlite::OptionalExtension as _;
use serde::{Deserialize, Serialize};

/// Key prefix keeping model-call rows distinct from program-declared and
/// Plugin Effect keys inside `effect_journal`.
const MODEL_KEY_PREFIX: &str = "model:";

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
}

impl fmt::Debug for ModelJournal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelJournal")
            .finish_non_exhaustive()
    }
}

impl ModelJournal {
    /// Creates a journal handle over `state` and `clock`.
    #[must_use]
    pub fn new(state: RunState, clock: Clock) -> Self {
        Self { state, clock }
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
        let state = self.state.clone();
        let clock = self.clock;
        let outcome = self
            .state
            .write(move |connection| open_in_tx(connection, &key))
            .await?;
        match outcome {
            OpenRow::Replay(answer) => Ok(JournalLookup::Replay(*answer)),
            OpenRow::Opened(entry) => Ok(JournalLookup::Perform(ModelJournalEntry {
                entry,
                state,
                clock,
                sent: false,
            })),
        }
    }
}

/// An open `effect_journal` row for an in-flight model call.
pub struct ModelJournalEntry {
    entry: i64,
    state: RunState,
    clock: Clock,
    sent: bool,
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

    /// Commits the completed `answer` into `effect_journal` as `done` so a
    /// resumed Run reuses it without calling the model again.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before the SQLite write commits leaves the entry
    /// incomplete so resume will retry the model call.
    pub async fn complete(self, answer: &JournaledAnswer) -> Result<(), RunStateError> {
        let current = if self.sent {
            EffectState::SentRepeatable
        } else {
            EffectState::OpenRepeatable
        };
        let _ = apply(current, EffectEvent::Return)
            .expect("invariant: open or sent repeatable entry accepts Return");
        let output = serde_json::to_string(answer)
            .expect("invariant: JournaledAnswer always serializes to JSON");
        let entry = self.entry;
        let performed_at = StoredTime(std::time::SystemTime::from(self.clock.timestamp()));
        self.state
            .write(move |connection| {
                connection
                    .prepare_cached(
                        "UPDATE effect_journal SET state = 'done', output = ?2, performed_at = ?3 \
                         WHERE entry = ?1",
                    )?
                    .execute((entry, output, performed_at))?;
                Ok(())
            })
            .await
    }

    /// Drops an uncompleted repeatable entry when the model call fails before
    /// answering, leaving the key free for a later retry or resumed Run.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the entry in `open`/`sent`, which the
    /// next `open` cleans up via `Interrupt`.
    pub async fn abandon(self) {
        let current = if self.sent {
            EffectState::SentRepeatable
        } else {
            EffectState::OpenRepeatable
        };
        let _ = apply(current, EffectEvent::Fail)
            .expect("invariant: open or sent repeatable entry accepts Fail");
        let entry = self.entry;
        if let Err(error) = self
            .state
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
