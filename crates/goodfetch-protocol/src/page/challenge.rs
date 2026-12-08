//! Challenge ladder error details and step records (ADRs 0035, 0079 and 0092;
//! spec #599, ticket #1058).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::block::BlockCause;

/// One step of the Challenge ladder (ADR 0035; spec #599).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChallengeStep {
    /// ADR 0047's one retry with Filter-list blocking off when lists touched
    /// the challenged navigation.
    FilterRetry,
    /// Timed wait for an invisible challenge to clear in the genuine browser
    /// (`timeout.challenge_wait`).
    TimedWait,
    /// Replacement with a new `stealth` Session (Foxhound Session pools only).
    ReplaceSession,
    /// Challenge solver adapter, Plugin or SDK handler (`challenge.solve`).
    ChallengeSolver,
    /// Vision-model solving step (`challenge.ai`).
    AskModel,
    /// Human pause waiting for a person to clear the challenge
    /// (`session.recovery.human_pause`).
    HumanPause,
}

impl ChallengeStep {
    /// Its `snake_case` wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FilterRetry => "filter_retry",
            Self::TimedWait => "timed_wait",
            Self::ReplaceSession => "replace_session",
            Self::ChallengeSolver => "challenge_solver",
            Self::AskModel => "ask_model",
            Self::HumanPause => "human_pause",
        }
    }
}

/// How one step of the Challenge ladder ended (spec #599).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChallengeStepOutcome {
    /// The Page check declared the challenge passed.
    Passed,
    /// The step did not run (disabled, absent, or not configured).
    Skipped,
    /// The step's deadline (`timeout.challenge_wait`, `timeout.challenge`, or
    /// `timeout.human_pause`) ran out before the challenge cleared.
    TimedOut,
    /// The step ran and ended without clearing the challenge.
    NotCleared,
    /// A Challenge solver service failed; `reason` carries its failure variant.
    ServiceFailed,
    /// A solver asked for a Human pause, but the engine's re-check found the
    /// challenged page had changed or was no longer challenged.
    NeedsHumanRefused,
    /// The call or its page closed under the ladder.
    Cancelled,
}

impl ChallengeStepOutcome {
    /// Its `snake_case` wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Skipped => "skipped",
            Self::TimedOut => "timed_out",
            Self::NotCleared => "not_cleared",
            Self::ServiceFailed => "service_failed",
            Self::NeedsHumanRefused => "needs_human_refused",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One step recorded in `challenge_unsolved`'s `steps` detail (ADRs 0035 and
/// 0092; spec #599).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChallengeStepRecord {
    /// Which step of the Challenge ladder.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub step: ChallengeStep,
    /// How it ended.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub outcome: ChallengeStepOutcome,
    /// Why it ended, was skipped, or failed.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: String,
}

/// What `challenge_unsolved` details (ADRs 0035, 0038, 0079 and 0092;
/// spec #599).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChallengeUnsolvedDetails {
    /// The Block cause (`challenge` or `captcha`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub block_cause: BlockCause,
    /// The URL of the challenged document.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// Its HTTP status.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: u16,
    /// Each step tried by the Challenge ladder, with its outcome and why it
    /// ended.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub steps: Vec<ChallengeStepRecord>,
}
