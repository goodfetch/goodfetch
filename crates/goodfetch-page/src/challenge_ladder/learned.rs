//! Per-domain learned Challenge step stored in a Run's SQLite run state
//! (ADRs 0004 and 0035; spec #599, ticket #1071): kept in the run file,
//! carried by Checkpoints on resume, and never shared across Runs.

use goodfetch_engine::run_state::{RunState, RunStateTables};
use goodfetch_engine::sqlite_store;
use goodfetch_protocol::page::challenge::ChallengeStep;
use rusqlite::{OptionalExtension as _, params};

/// Run-state table recording the Challenge ladder step that last cleared a
/// Challenge on each ADR 0004 domain key within one Run.
pub(crate) const TABLES: RunStateTables = RunStateTables {
    name: "challenge-learned-steps",
    statements: &[
        "CREATE TABLE IF NOT EXISTS challenge_learned_steps (domain_key TEXT NOT NULL PRIMARY KEY, step TEXT NOT NULL CHECK (step IN ('filter_retry', 'timed_wait', 'replace_session', 'challenge_solver', 'ask_model', 'human_pause'))) STRICT",
    ],
};

/// Parses a stored `challenge_learned_steps.step` wire name into its
/// [`ChallengeStep`], derived directly from [`ChallengeStep`]'s
/// `serde::Deserialize` implementation so no variant can drift.
pub(super) fn parse_step(stored: &str) -> Option<ChallengeStep> {
    <ChallengeStep as serde::Deserialize>::deserialize(serde::de::value::StrDeserializer::<
        serde::de::value::Error,
    >::new(stored))
    .ok()
}

/// Reads the learned clearing step for `domain_key` from `state`, if any.
///
/// Only called when a navigation actually meets a Challenge, so ordinary
/// navigations do zero SQLite work (ADR 0140).
pub(crate) async fn read(state: &RunState, domain_key: &str) -> Option<ChallengeStep> {
    let key = domain_key.to_owned();
    let result = state
        .read(move |connection| {
            if !sqlite_store::has_table(connection, "challenge_learned_steps")? {
                return Ok(None);
            }
            connection
                .prepare_cached("SELECT step FROM challenge_learned_steps WHERE domain_key = ?1")?
                .query_row([key], |row| row.get::<_, String>(0))
                .optional()
        })
        .await;
    match result {
        Ok(Some(stored)) => {
            let parsed = parse_step(&stored);
            if parsed.is_none() {
                tracing::warn!(
                    domain = domain_key,
                    step = %stored,
                    "ignoring unrecognized learned Challenge step in run state"
                );
            }
            parsed
        }
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(
                %error,
                domain = domain_key,
                "could not read learned Challenge step from run state"
            );
            None
        }
    }
}

/// Persists `step` as the learned clearing step for `domain_key` in `state`.
///
/// Commits to the Run's SQLite file so every Session of this Run and any
/// Checkpoint taken afterward sees it, while other Runs never do.
pub(crate) async fn write(state: &RunState, domain_key: &str, step: ChallengeStep) {
    let key = domain_key.to_owned();
    let stored = step.as_str();
    let written = state
        .write(move |connection| {
            if !sqlite_store::has_table(connection, "challenge_learned_steps")? {
                return Ok(());
            }
            connection
                .prepare_cached(
                    "INSERT INTO challenge_learned_steps (domain_key, step) VALUES (?1, ?2) ON CONFLICT(domain_key) DO UPDATE SET step = excluded.step",
                )?
                .execute(params![key, stored])
                .map(drop)
        })
        .await;
    if let Err(error) = written {
        tracing::warn!(
            %error,
            domain = domain_key,
            step = stored,
            "could not persist learned Challenge step to run state"
        );
    }
}
