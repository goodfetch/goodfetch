//! Human-like CDP input dispatch inside the guard's deadlines (ADR 0035;
//! spec #599, #1018): curved pointer approaches, wheel scrolling, press-and-
//! hold micro-tremors and key-by-key typing with corrected slips.

use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::jsonrpc::ProtocolFailure;

use super::{CALL_VERIFY_FILL, GUARD_BUNDLE, Landed, landed};
use crate::cdp::keys;
use crate::errors::Unanswered;
use crate::human_input::{KeyKind, PageHumanInput, Point, Viewport};
use crate::page_reads::Turn;

/// The most time a human-like approach move or wheel scroll takes of an
/// action's remaining deadline, keeping it well under the guard's 10 s arm
/// expiry while remaining natural.
const HUMAN_MOTION_CAP: Duration = Duration::from_secs(2);

/// The most total time a press-and-hold gesture takes so it finishes before
/// `check.js`'s 10 s interception-arm expiry.
const HUMAN_HOLD_CAP: Duration = Duration::from_secs(9);

/// Share of the remaining action deadline budgeted to human-like typing
/// pauses, keeping headroom for CDP keystroke round trips and `verifyFill`.
const HUMAN_TYPING_BUDGET_SHARE: f64 = 0.75;

/// Computes the pacing budget for human-like typing within `end` on `clock`.
pub(super) fn typing_budget(clock: &Clock, end: tokio::time::Instant) -> Duration {
    end.saturating_duration_since(clock.now())
        .mul_f64(HUMAN_TYPING_BUDGET_SHARE)
}

/// Sleeps `delay` bounded by `end` on `clock`.
pub(super) async fn pace(clock: &Clock, end: tokio::time::Instant, delay: Duration) {
    let wait = delay.min(end.saturating_duration_since(clock.now()));
    if !wait.is_zero() {
        clock.sleep(wait).await;
    }
}

/// Moves the pointer along a human-like curve onto `target`, presses and
/// releases as one atomic burst, then reads where the click landed.
pub(super) async fn click(
    turn: &mut Turn,
    input: &PageHumanInput,
    (target, viewport): (Point, Viewport),
    (clock, end): (&Clock, tokio::time::Instant),
) -> Result<Landed, CallError> {
    let budget = end
        .saturating_duration_since(clock.now())
        .min(HUMAN_MOTION_CAP);
    let moves = input.path_to(target, viewport, budget).await;
    for step in moves {
        pace(clock, end, step.after).await;
        turn.pointer_move_to(step.to.x, step.to.y).await?;
    }
    turn.pointer_press_release(target.x, target.y).await?;
    landed(turn).await
}

/// Scrolls the viewport by `delta` using human-like wheel notches.
pub(super) async fn scroll(
    turn: &Turn,
    input: &PageHumanInput,
    delta: (f64, f64),
    viewport: Viewport,
    (clock, end): (&Clock, tokio::time::Instant),
) -> Result<(), CallError> {
    let budget = end
        .saturating_duration_since(clock.now())
        .min(HUMAN_MOTION_CAP);
    let notches = input.wheel(delta, budget).await;
    let anchor = (viewport.width / 2.0, viewport.height / 2.0);
    for notch in notches {
        pace(clock, end, notch.after).await;
        turn.pointer_wheel(anchor, notch.delta).await?;
    }
    Ok(())
}

/// Presses and holds `target` for `hold`, using human-like approach and
/// micro-tremors when `input` is present, then reads where it landed.
pub(super) async fn press_and_hold(
    turn: &mut Turn,
    input: Option<&PageHumanInput>,
    (target, viewport, hold): (Point, Viewport, Duration),
    (clock, end): (&Clock, tokio::time::Instant),
) -> Result<Landed, CallError> {
    let remaining = end
        .saturating_duration_since(clock.now())
        .min(HUMAN_HOLD_CAP);
    if let Some(input) = input {
        let plan = input
            .press_and_hold(target, hold, viewport, remaining)
            .await;
        for step in plan.approach {
            pace(clock, end, step.after).await;
            turn.pointer_move_to(step.to.x, step.to.y).await?;
        }
        turn.pointer_down(target.x, target.y).await?;
        for tremor in plan.hold_moves {
            pace(clock, end, tremor.after).await;
            if let Err(error) = turn.pointer_drag_to(tremor.to.x, tremor.to.y).await {
                let _ = turn.pointer_up(target.x, target.y).await;
                return Err(error);
            }
        }
        pace(clock, end, plan.release_after).await;
        turn.pointer_up(target.x, target.y).await?;
    } else {
        turn.pointer_move_to(target.x, target.y).await?;
        turn.pointer_down(target.x, target.y).await?;
        pace(clock, end, hold.min(remaining)).await;
        turn.pointer_up(target.x, target.y).await?;
    }
    landed(turn).await
}

/// Types `typed` into the focused field key by key with human-like pacing
/// and corrected neighbouring-key slips, then re-checks via the kept guard
/// bundle that the field holds `expected` verbatim (restoring `expected` if
/// the page altered or dropped a stroke).
pub(super) async fn fill(
    turn: &mut Turn,
    input: &PageHumanInput,
    (typed, expected): (&str, &str),
    (clock, end): (&Clock, tokio::time::Instant),
) -> Result<(), CallError> {
    let budget = typing_budget(clock, end);
    let strokes = input.typing(typed, budget).await;
    for stroke in strokes {
        pace(clock, end, stroke.after).await;
        match stroke.kind {
            KeyKind::Backspace => {
                let key = keys::events("Backspace").map_err(|unknown| {
                    CallError::protocol(ProtocolFailure::InternalError, unknown.to_string())
                })?;
                turn.press_keys(&key).await?;
            }
            KeyKind::Character(ch) if ch.is_ascii() && !ch.is_ascii_control() => {
                let text = ch.to_string();
                let key = keys::events(&text).map_err(|unknown| {
                    CallError::protocol(ProtocolFailure::InternalError, unknown.to_string())
                })?;
                turn.press_keys(&key).await?;
            }
            // Control characters (`\t`, `\n`, etc.) and non-ASCII text go
            // through `insert_text`, matching direct `fill` so `\t` never
            // shifts focus and `\n` never submits a single-line form.
            KeyKind::Character(ch) => {
                turn.insert_text(&ch.to_string()).await?;
            }
        }
    }
    match turn
        .call_guard::<_, bool>(&GUARD_BUNDLE, CALL_VERIFY_FILL, &expected, false)
        .await
    {
        Ok(Some(false)) => turn.insert_text(expected).await,
        Ok(_) | Err(Unanswered::WorldGone) => Ok(()),
        Err(Unanswered::Failed(error)) => Err(error),
    }
}

/// Sends `text` key by key directly without human-like pacing or slips, for
/// non-stealth `pressSequentially`.
pub(super) async fn type_direct(turn: &mut Turn, text: &str) -> Result<(), CallError> {
    for ch in text.chars() {
        if ch.is_ascii() && !ch.is_ascii_control() {
            let single = ch.to_string();
            let key = keys::events(&single).map_err(|unknown| {
                CallError::protocol(ProtocolFailure::InternalError, unknown.to_string())
            })?;
            turn.press_keys(&key).await?;
        } else {
            turn.insert_text(&ch.to_string()).await?;
        }
    }
    Ok(())
}
