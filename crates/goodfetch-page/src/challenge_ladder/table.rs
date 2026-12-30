//! The Challenge ladder's transition table (ADR 0128; spec #599, ticket #1058).
//!
//! One state machine per Challenge: nine states by eleven events (99 pairs).
//! Of the 99 pairs:
//! - 25 change state;
//! - 55 late rows leave the state unchanged and are not errors;
//! - 19 impossible pairs are refused with [`InvalidTransition`] (`Refusal::Internal`),
//!   logged at `error` and turned into `internal` naming `challenge_ladder`, the
//!   state and the event.
//!
//! No wildcard arm is allowed in either `match` (`#![deny(clippy::wildcard_enum_match_arm)]`).

#![deny(clippy::wildcard_enum_match_arm)]

use goodfetch_engine::transition::{InvalidTransition, Refusal};
use goodfetch_protocol::page::challenge::ChallengeStep;

/// Where one Challenge's ladder stands (ADR 0035; spec #599).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LadderState {
    /// Initial state: ADR 0047's one retry with Filter-list blocking off runs at once.
    Detected,
    /// Step 2: timed wait for an invisible challenge to clear (`timeout.challenge_wait`).
    Waiting,
    /// Step 3: replacing the Session (present only when Foxhound fills the interface).
    Replacing,
    /// Step 4: Challenge solver (present when `challenge.solve` is on).
    Solving,
    /// Step 5: vision-model solving (present when `challenge.ai` is on and allowance remains).
    AskingModel,
    /// Human pause (present when a human channel is configured and `session.recovery.human_pause` is on).
    HumanPaused,
    /// Final: the Page check declared the challenge passed.
    Passed,
    /// Final: the ladder ended without passing (`challenge_unsolved`).
    Unsolved,
    /// Final: the call or its page closed under the ladder (`call_cancelled`).
    Cancelled,
}

impl LadderState {
    /// Its `snake_case` name in errors, logs and the Run trace.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Detected => "detected",
            Self::Waiting => "waiting",
            Self::Replacing => "replacing",
            Self::Solving => "solving",
            Self::AskingModel => "asking_model",
            Self::HumanPaused => "human_paused",
            Self::Passed => "passed",
            Self::Unsolved => "unsolved",
            Self::Cancelled => "cancelled",
        }
    }

    /// Whether no further step runs from this state.
    pub(crate) const fn is_final(self) -> bool {
        match self {
            Self::Passed | Self::Unsolved | Self::Cancelled => true,
            Self::Detected
            | Self::Waiting
            | Self::Replacing
            | Self::Solving
            | Self::AskingModel
            | Self::HumanPaused => false,
        }
    }

    /// The [`ChallengeStep`] this state runs, or `None` for final states.
    pub(crate) const fn step(self) -> Option<ChallengeStep> {
        match self {
            Self::Detected => Some(ChallengeStep::FilterRetry),
            Self::Waiting => Some(ChallengeStep::TimedWait),
            Self::Replacing => Some(ChallengeStep::ReplaceSession),
            Self::Solving => Some(ChallengeStep::ChallengeSolver),
            Self::AskingModel => Some(ChallengeStep::AskModel),
            Self::HumanPaused => Some(ChallengeStep::HumanPause),
            Self::Passed | Self::Unsolved | Self::Cancelled => None,
        }
    }
}

/// What happens to one Challenge's ladder (ADR 0035; spec #599).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the whole 9x11 table is built in #1058; later step events join in #1067, #1080, #1095 and Foxhound's pool (spec #599)"
    )
)]
pub(crate) enum LadderEvent {
    /// ADR 0047's Filter-list retry cleared the challenge and passed the Page check.
    FilterRetryCleared,
    /// Nothing was blocked by Filter lists, or the retry did not clear the challenge.
    FilterRetryEnded,
    /// `timeout.challenge_wait` ran out before the challenge cleared.
    WaitEnded,
    /// Session replacement ended without passing (or could not open).
    ReplacementEnded,
    /// Every solver ended without passing, or `needs_human` failed re-check.
    SolversEnded,
    /// The vision-model step ended without passing or was skipped.
    ModelEnded,
    /// A solver or model step asked for a person and the re-check confirmed the challenge.
    NeedsHumanConfirmed,
    /// The Page check declared the challenge passed.
    PageCheckPassed,
    /// `timeout.human_pause` ran out or the person gave up without passing the Page check.
    HumanPauseEnded,
    /// `timeout.challenge` ran out across the non-human-pause steps.
    LadderDeadline,
    /// The call or its page closed under the ladder.
    CallCancelled,
}

impl LadderEvent {
    /// Its `snake_case` name in errors, logs and the Run trace.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::FilterRetryCleared => "filter_retry_cleared",
            Self::FilterRetryEnded => "filter_retry_ended",
            Self::WaitEnded => "wait_ended",
            Self::ReplacementEnded => "replacement_ended",
            Self::SolversEnded => "solvers_ended",
            Self::ModelEnded => "model_ended",
            Self::NeedsHumanConfirmed => "needs_human_confirmed",
            Self::PageCheckPassed => "page_check_passed",
            Self::HumanPauseEnded => "human_pause_ended",
            Self::LadderDeadline => "ladder_deadline",
            Self::CallCancelled => "call_cancelled",
        }
    }
}

/// Which optional steps after `Waiting` are present for this Challenge's run
/// and Session (spec #599). An absent step is skipped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent presence flags for the four optional ladder steps of spec #599"
)]
pub(crate) struct PresentSteps {
    /// Step 3: Session replacement (Foxhound Session pool only).
    pub(crate) replacing: bool,
    /// Step 4: Challenge solver (`challenge.solve` is on).
    pub(crate) solving: bool,
    /// Step 5: Vision-model solving (`challenge.ai` is on and Model allowance remains).
    pub(crate) asking_model: bool,
    /// Human pause (a human channel is configured and `session.recovery.human_pause` is on).
    pub(crate) human_paused: bool,
}

impl PresentSteps {
    /// Resolves the initial [`LadderState`] for a new Challenge given an
    /// optional previously-learned clearing step for the domain (ADR 0035;
    /// spec #599, ticket #1071).
    ///
    /// A learned step that is absent for this Session skips forward to the
    /// first present step after it (else `Unsolved`), matching the transition
    /// table's skip rule.
    pub(crate) const fn initial_state(self, learned: Option<ChallengeStep>) -> LadderState {
        match learned {
            None => LadderState::Detected,
            Some(step) => match step {
                ChallengeStep::FilterRetry => LadderState::Detected,
                ChallengeStep::TimedWait => LadderState::Waiting,
                ChallengeStep::ReplaceSession => {
                    if self.replacing {
                        LadderState::Replacing
                    } else {
                        self.after_replacing()
                    }
                }
                ChallengeStep::ChallengeSolver => {
                    if self.solving {
                        LadderState::Solving
                    } else {
                        self.after_solving()
                    }
                }
                ChallengeStep::AskModel => {
                    if self.asking_model {
                        LadderState::AskingModel
                    } else {
                        self.after_asking_model()
                    }
                }
                ChallengeStep::HumanPause => {
                    if self.human_paused {
                        LadderState::HumanPaused
                    } else {
                        LadderState::Unsolved
                    }
                }
            },
        }
    }

    /// Resolves the next [`LadderState`] after `Detected` ends without
    /// clearing (`LadderEvent::FilterRetryEnded`), jumping to a previously
    /// learned later clearing step when one was deferred behind ADR 0047's
    /// Filter-list retry (ADRs 0035 and 0047; #1071).
    ///
    /// `None` and `Some(ChallengeStep::FilterRetry)` always advance to
    /// `Waiting` so `Detected` can never self-loop.
    pub(crate) const fn after_detected(self, learned: Option<ChallengeStep>) -> LadderState {
        match learned {
            None | Some(ChallengeStep::FilterRetry) => LadderState::Waiting,
            Some(
                step @ (ChallengeStep::TimedWait
                | ChallengeStep::ReplaceSession
                | ChallengeStep::ChallengeSolver
                | ChallengeStep::AskModel
                | ChallengeStep::HumanPause),
            ) => self.initial_state(Some(step)),
        }
    }

    /// The first present step after `Waiting`, else `Unsolved`.
    const fn after_waiting(self) -> LadderState {
        if self.replacing {
            LadderState::Replacing
        } else {
            self.after_replacing()
        }
    }

    /// The first present step after `Replacing`, else `Unsolved`.
    const fn after_replacing(self) -> LadderState {
        if self.solving {
            LadderState::Solving
        } else {
            self.after_solving()
        }
    }

    /// The first present step after `Solving`, else `Unsolved`.
    const fn after_solving(self) -> LadderState {
        if self.asking_model {
            LadderState::AskingModel
        } else {
            self.after_asking_model()
        }
    }

    /// The first present step after `AskingModel`, else `Unsolved`.
    const fn after_asking_model(self) -> LadderState {
        if self.human_paused {
            LadderState::HumanPaused
        } else {
            LadderState::Unsolved
        }
    }
}

/// The allowed result of applying an event to a Challenge ladder state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TransitionOutcome {
    /// The ladder moved to `next`.
    Changed { next: LadderState },
    /// A late event that leaves the state unchanged and is not an error.
    Late,
}

fn refuse(
    state: LadderState,
    event: LadderEvent,
) -> Result<TransitionOutcome, InvalidTransition<LadderState, LadderEvent>> {
    Err(InvalidTransition {
        state,
        event,
        refusal: Refusal::Internal,
    }
    .logged())
}

/// Applies `event` to `state` under `present`, matching `state` then `event`
/// with no wildcard arm (ADR 0128; spec #599).
///
/// # Errors
///
/// Returns [`InvalidTransition`] with [`Refusal::Internal`] (logged at `error`)
/// for the 19 pairs that only a bug in Goodfetch can raise.
#[expect(
    clippy::too_many_lines,
    reason = "exhaustive 9x11 ADR 0128 transition table with no wildcard arms"
)]
pub(crate) fn apply(
    state: LadderState,
    event: LadderEvent,
    present: PresentSteps,
    learned_after_detected: Option<ChallengeStep>,
) -> Result<TransitionOutcome, InvalidTransition<LadderState, LadderEvent>> {
    match state {
        LadderState::Detected => match event {
            LadderEvent::FilterRetryCleared => Ok(TransitionOutcome::Changed {
                next: LadderState::Passed,
            }),
            LadderEvent::FilterRetryEnded => Ok(TransitionOutcome::Changed {
                next: present.after_detected(learned_after_detected),
            }),
            LadderEvent::LadderDeadline => Ok(TransitionOutcome::Changed {
                next: LadderState::Unsolved,
            }),
            LadderEvent::CallCancelled => Ok(TransitionOutcome::Changed {
                next: LadderState::Cancelled,
            }),
            LadderEvent::WaitEnded
            | LadderEvent::ReplacementEnded
            | LadderEvent::SolversEnded
            | LadderEvent::ModelEnded
            | LadderEvent::NeedsHumanConfirmed
            | LadderEvent::PageCheckPassed
            | LadderEvent::HumanPauseEnded => refuse(state, event),
        },
        LadderState::Waiting => match event {
            LadderEvent::FilterRetryCleared | LadderEvent::FilterRetryEnded => {
                Ok(TransitionOutcome::Late)
            }
            LadderEvent::WaitEnded => Ok(TransitionOutcome::Changed {
                next: present.after_waiting(),
            }),
            LadderEvent::PageCheckPassed => Ok(TransitionOutcome::Changed {
                next: LadderState::Passed,
            }),
            LadderEvent::LadderDeadline => Ok(TransitionOutcome::Changed {
                next: LadderState::Unsolved,
            }),
            LadderEvent::CallCancelled => Ok(TransitionOutcome::Changed {
                next: LadderState::Cancelled,
            }),
            LadderEvent::ReplacementEnded
            | LadderEvent::SolversEnded
            | LadderEvent::ModelEnded
            | LadderEvent::NeedsHumanConfirmed
            | LadderEvent::HumanPauseEnded => refuse(state, event),
        },
        LadderState::Replacing => match event {
            LadderEvent::FilterRetryCleared
            | LadderEvent::FilterRetryEnded
            | LadderEvent::WaitEnded => Ok(TransitionOutcome::Late),
            LadderEvent::ReplacementEnded => Ok(TransitionOutcome::Changed {
                next: present.after_replacing(),
            }),
            LadderEvent::PageCheckPassed => Ok(TransitionOutcome::Changed {
                next: LadderState::Passed,
            }),
            LadderEvent::LadderDeadline => Ok(TransitionOutcome::Changed {
                next: LadderState::Unsolved,
            }),
            LadderEvent::CallCancelled => Ok(TransitionOutcome::Changed {
                next: LadderState::Cancelled,
            }),
            LadderEvent::SolversEnded
            | LadderEvent::ModelEnded
            | LadderEvent::NeedsHumanConfirmed
            | LadderEvent::HumanPauseEnded => refuse(state, event),
        },
        LadderState::Solving => match event {
            LadderEvent::FilterRetryCleared
            | LadderEvent::FilterRetryEnded
            | LadderEvent::WaitEnded
            | LadderEvent::ReplacementEnded => Ok(TransitionOutcome::Late),
            LadderEvent::SolversEnded => Ok(TransitionOutcome::Changed {
                next: present.after_solving(),
            }),
            LadderEvent::NeedsHumanConfirmed => Ok(TransitionOutcome::Changed {
                next: LadderState::HumanPaused,
            }),
            LadderEvent::PageCheckPassed => Ok(TransitionOutcome::Changed {
                next: LadderState::Passed,
            }),
            LadderEvent::LadderDeadline => Ok(TransitionOutcome::Changed {
                next: LadderState::Unsolved,
            }),
            LadderEvent::CallCancelled => Ok(TransitionOutcome::Changed {
                next: LadderState::Cancelled,
            }),
            LadderEvent::ModelEnded | LadderEvent::HumanPauseEnded => refuse(state, event),
        },
        LadderState::AskingModel => match event {
            LadderEvent::FilterRetryCleared
            | LadderEvent::FilterRetryEnded
            | LadderEvent::WaitEnded
            | LadderEvent::ReplacementEnded
            | LadderEvent::SolversEnded => Ok(TransitionOutcome::Late),
            LadderEvent::ModelEnded => Ok(TransitionOutcome::Changed {
                next: present.after_asking_model(),
            }),
            LadderEvent::NeedsHumanConfirmed => Ok(TransitionOutcome::Changed {
                next: LadderState::HumanPaused,
            }),
            LadderEvent::PageCheckPassed => Ok(TransitionOutcome::Changed {
                next: LadderState::Passed,
            }),
            LadderEvent::LadderDeadline => Ok(TransitionOutcome::Changed {
                next: LadderState::Unsolved,
            }),
            LadderEvent::CallCancelled => Ok(TransitionOutcome::Changed {
                next: LadderState::Cancelled,
            }),
            LadderEvent::HumanPauseEnded => refuse(state, event),
        },
        LadderState::HumanPaused => match event {
            LadderEvent::FilterRetryCleared
            | LadderEvent::FilterRetryEnded
            | LadderEvent::WaitEnded
            | LadderEvent::ReplacementEnded
            | LadderEvent::SolversEnded
            | LadderEvent::ModelEnded
            | LadderEvent::NeedsHumanConfirmed
            | LadderEvent::LadderDeadline => Ok(TransitionOutcome::Late),
            LadderEvent::PageCheckPassed => Ok(TransitionOutcome::Changed {
                next: LadderState::Passed,
            }),
            LadderEvent::HumanPauseEnded => Ok(TransitionOutcome::Changed {
                next: LadderState::Unsolved,
            }),
            LadderEvent::CallCancelled => Ok(TransitionOutcome::Changed {
                next: LadderState::Cancelled,
            }),
        },
        LadderState::Passed => match event {
            LadderEvent::FilterRetryCleared
            | LadderEvent::FilterRetryEnded
            | LadderEvent::WaitEnded
            | LadderEvent::ReplacementEnded
            | LadderEvent::SolversEnded
            | LadderEvent::ModelEnded
            | LadderEvent::NeedsHumanConfirmed
            | LadderEvent::PageCheckPassed
            | LadderEvent::HumanPauseEnded
            | LadderEvent::LadderDeadline
            | LadderEvent::CallCancelled => Ok(TransitionOutcome::Late),
        },
        LadderState::Unsolved => match event {
            LadderEvent::FilterRetryCleared
            | LadderEvent::FilterRetryEnded
            | LadderEvent::WaitEnded
            | LadderEvent::ReplacementEnded
            | LadderEvent::SolversEnded
            | LadderEvent::ModelEnded
            | LadderEvent::NeedsHumanConfirmed
            | LadderEvent::PageCheckPassed
            | LadderEvent::HumanPauseEnded
            | LadderEvent::LadderDeadline
            | LadderEvent::CallCancelled => Ok(TransitionOutcome::Late),
        },
        LadderState::Cancelled => match event {
            LadderEvent::FilterRetryCleared
            | LadderEvent::FilterRetryEnded
            | LadderEvent::WaitEnded
            | LadderEvent::ReplacementEnded
            | LadderEvent::SolversEnded
            | LadderEvent::ModelEnded
            | LadderEvent::NeedsHumanConfirmed
            | LadderEvent::PageCheckPassed
            | LadderEvent::HumanPauseEnded
            | LadderEvent::LadderDeadline
            | LadderEvent::CallCancelled => Ok(TransitionOutcome::Late),
        },
    }
}
