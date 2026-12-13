//! Human-like CDP input dispatch inside the guard's deadlines (ADR 0035;
//! spec #599, #1018, #4614): curved pointer approaches with hover-settle and
//! mechanical button-hold dwell, wheel scrolling, press-and-hold micro-tremors,
//! and key-by-key typing with split `keyDown`/`keyUp` dwell and cancel-safe
//! release drop guards.

use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::jsonrpc::ProtocolFailure;

use super::{DisarmOutcome, landed};
use crate::cdp::{CdpPage, KeyPress, keys};
use crate::errors::Unanswered;
use crate::human_input::{KeyKind, Keystroke, PageHumanInput, Point, Viewport};
use crate::page_reads::Turn;

/// The most time a human-like approach move or wheel scroll takes of an
/// action's remaining deadline, keeping it well under the guard's 10 s arm
/// expiry while remaining natural.
const HUMAN_MOTION_CAP: Duration = Duration::from_secs(2);

/// The most total time a press-and-hold gesture takes so it finishes before
/// `check.js`'s 10 s interception-arm expiry.
const HUMAN_HOLD_CAP: Duration = Duration::from_secs(9);

/// Verifies the focused field holds the exact requested value after typing.
const VERIFY_FILL: &str = include_str!("verify_fill.js");

/// Cancel-safe guard that queues a best-effort `mouseReleased` if an action
/// future is dropped, timed out, or fails while the primary pointer button is
/// depressed, without leaving a pending CDP entry.
struct HeldPointer {
    cdp: CdpPage,
    at: Point,
    armed: bool,
}

impl HeldPointer {
    fn arm(cdp: CdpPage, at: Point) -> Self {
        Self {
            cdp,
            at,
            armed: true,
        }
    }

    fn move_to(&mut self, at: Point) {
        self.at = at;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for HeldPointer {
    fn drop(&mut self) {
        if self.armed {
            self.cdp.pointer_up_best_effort(self.at.x, self.at.y);
        }
    }
}

/// Cancel-safe guard that queues best-effort `keyUp` events if a typing future
/// is dropped, timed out, or fails while a key is depressed, without leaving a
/// pending CDP entry.
struct HeldKey {
    cdp: CdpPage,
    key: KeyPress,
    armed: bool,
}

impl HeldKey {
    fn arm(cdp: CdpPage, key: KeyPress) -> Self {
        Self {
            cdp,
            key,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for HeldKey {
    fn drop(&mut self) {
        if self.armed {
            self.cdp.key_up_best_effort(&self.key);
        }
    }
}

/// Sleeps `delay` bounded by `end` on `clock`.
async fn pace(clock: &Clock, end: tokio::time::Instant, delay: Duration) {
    let wait = delay.min(end.saturating_duration_since(clock.now()));
    if !wait.is_zero() {
        clock.sleep(wait).await;
    }
}

/// Moves the pointer along a human-like curve onto `target`, pauses briefly to
/// settle on hover, presses and holds for a log-normal mechanical dwell before
/// releasing (with a cancel-safe drop guard), then reads where the click landed.
pub(super) async fn click(
    turn: &mut Turn,
    input: &PageHumanInput,
    (target, viewport): (Point, Viewport),
    (clock, end): (&Clock, tokio::time::Instant),
) -> Result<DisarmOutcome, CallError> {
    let budget = end
        .saturating_duration_since(clock.now())
        .min(HUMAN_MOTION_CAP);
    let plan = input.click_plan(target, viewport, budget).await;
    for step in plan.approach {
        pace(clock, end, step.after).await;
        turn.pointer_move_to(step.to.x, step.to.y).await?;
    }
    pace(clock, end, plan.hover_settle).await;
    let mut held = HeldPointer::arm(turn.cdp(), target);
    turn.pointer_down(target.x, target.y).await?;
    pace(clock, end, plan.press_dwell).await;
    turn.pointer_up(target.x, target.y).await?;
    held.disarm();
    landed(turn).await
}

/// Scrolls the viewport by `delta` using cursor-anchored human-like wheel
/// notches.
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
    let plan = input.wheel_plan(delta, viewport, budget).await;
    let anchor = (plan.anchor.x, plan.anchor.y);
    for notch in plan.notches {
        pace(clock, end, notch.after).await;
        turn.pointer_wheel(anchor, notch.delta).await?;
    }
    Ok(())
}

/// Presses and holds `target` for `hold`, using human-like approach and
/// correlated Ornstein–Uhlenbeck micro-tremors when `input` is present,
/// releasing at the final tremor coordinate without snap-back, then reads
/// where it landed.
pub(super) async fn press_and_hold(
    turn: &mut Turn,
    input: Option<&PageHumanInput>,
    (target, viewport, hold): (Point, Viewport, Duration),
    (clock, end): (&Clock, tokio::time::Instant),
) -> Result<DisarmOutcome, CallError> {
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
        let mut current = target;
        let mut pointer_guard = HeldPointer::arm(turn.cdp(), current);
        turn.pointer_down(current.x, current.y).await?;
        for tremor in plan.hold_moves {
            pace(clock, end, tremor.after).await;
            match turn.pointer_drag_to(tremor.to.x, tremor.to.y).await {
                Ok(()) => {
                    current = tremor.to;
                    pointer_guard.move_to(current);
                }
                Err(error) => {
                    let _ = turn.pointer_up(current.x, current.y).await;
                    pointer_guard.disarm();
                    return Err(error);
                }
            }
        }
        pace(clock, end, plan.release_after).await;
        turn.pointer_up(current.x, current.y).await?;
        pointer_guard.disarm();
    } else {
        turn.pointer_move_to(target.x, target.y).await?;
        let mut pointer_guard = HeldPointer::arm(turn.cdp(), target);
        turn.pointer_down(target.x, target.y).await?;
        pace(clock, end, hold.min(remaining)).await;
        turn.pointer_up(target.x, target.y).await?;
        pointer_guard.disarm();
    }
    landed(turn).await
}

/// Resolves a [`KeyKind`] to a keyboard [`KeyPress`] when it maps to a
/// physical key press, or `None` when it must go through `insert_text`.
fn resolve_key(kind: KeyKind, enter_as_key: bool) -> Result<Option<KeyPress>, CallError> {
    match kind {
        KeyKind::Backspace => keys::events("Backspace").map(Some).map_err(|unknown| {
            CallError::protocol(ProtocolFailure::InternalError, unknown.to_string())
        }),
        KeyKind::Character(ch) if enter_as_key && matches!(ch, '\n' | '\r') => {
            keys::events("Enter").map(Some).map_err(|unknown| {
                CallError::protocol(ProtocolFailure::InternalError, unknown.to_string())
            })
        }
        KeyKind::Character(ch) if ch.is_ascii() && !ch.is_ascii_control() => {
            let text = ch.to_string();
            keys::events(&text).map(Some).map_err(|unknown| {
                CallError::protocol(ProtocolFailure::InternalError, unknown.to_string())
            })
        }
        // Control characters (`\t`, `\n` in `fill`, etc.) and non-ASCII text go
        // through `insert_text`, matching direct `fill` so `\t` never shifts
        // focus and `\n` never submits a single-line form.
        KeyKind::Character(_) => Ok(None),
    }
}

/// Plays `strokes` into the focused target using split `keyDown` / `keyUp`
/// events with log-normal dwell, bounded digraph rollover overlap, and
/// cancel-safe drop guards for every depressed key.
async fn dispatch_strokes(
    turn: &mut Turn,
    strokes: Vec<Keystroke>,
    enter_as_key: bool,
    (clock, end): (&Clock, tokio::time::Instant),
) -> Result<(), CallError> {
    let mut pending_up: Option<(HeldKey, Duration)> = None;
    for index in 0..strokes.len() {
        let stroke = strokes[index];
        let next_overlap = strokes
            .get(index + 1)
            .filter(|next| !next.overlap.is_zero())
            .map_or(Duration::ZERO, |next| next.overlap);
        let key = resolve_key(stroke.kind, enter_as_key)?;
        let Some(key) = key else {
            if let Some((mut prev_held, rem)) = pending_up.take() {
                pace(clock, end, rem).await;
                turn.key_up(&prev_held.key).await?;
                prev_held.disarm();
            }
            pace(clock, end, stroke.after).await;
            if let KeyKind::Character(ch) = stroke.kind {
                turn.insert_text(&ch.to_string()).await?;
            }
            continue;
        };

        if let Some((mut prev_held, overlap_rem)) = pending_up.take() {
            // Bounded digraph overlap: press the next key down while the
            // previous key is still held, with both keys guarded by `HeldKey`.
            let mut held = HeldKey::arm(turn.cdp(), key);
            turn.key_down(&held.key).await?;
            pace(clock, end, overlap_rem).await;
            turn.key_up(&prev_held.key).await?;
            prev_held.disarm();
            let remaining_dwell = stroke.dwell.saturating_sub(overlap_rem);
            if !next_overlap.is_zero() && next_overlap < remaining_dwell {
                pace(clock, end, remaining_dwell.saturating_sub(next_overlap)).await;
                pending_up = Some((held, next_overlap));
            } else {
                pace(clock, end, remaining_dwell).await;
                turn.key_up(&held.key).await?;
                held.disarm();
            }
        } else {
            pace(clock, end, stroke.after).await;
            let mut held = HeldKey::arm(turn.cdp(), key);
            turn.key_down(&held.key).await?;
            if !next_overlap.is_zero() && next_overlap < stroke.dwell {
                pace(clock, end, stroke.dwell.saturating_sub(next_overlap)).await;
                pending_up = Some((held, next_overlap));
            } else {
                pace(clock, end, stroke.dwell).await;
                turn.key_up(&held.key).await?;
                held.disarm();
            }
        }
    }
    if let Some((mut prev_held, rem)) = pending_up.take() {
        pace(clock, end, rem).await;
        turn.key_up(&prev_held.key).await?;
        prev_held.disarm();
    }
    Ok(())
}

/// Types `value` into the focused field key by key with split `keyDown`/`keyUp`
/// dwell and corrected neighbouring-key slips, then re-checks that the field
/// holds `value` verbatim.
pub(super) async fn fill(
    turn: &mut Turn,
    input: &PageHumanInput,
    value: &str,
    (clock, end): (&Clock, tokio::time::Instant),
) -> Result<(), CallError> {
    let budget = end.saturating_duration_since(clock.now());
    let strokes = input.typing(value, budget).await;
    dispatch_strokes(turn, strokes, false, (clock, end)).await?;
    match turn.call_if_readable::<_, bool>(VERIFY_FILL, &value).await {
        Ok(Some(false)) => turn.insert_text(value).await,
        Ok(_) | Err(Unanswered::WorldGone) => Ok(()),
        Err(Unanswered::Failed(error)) => Err(error),
    }
}

/// Types `text` sequentially into the focused target with split
/// `keyDown`/`keyUp` dwell and corrected neighbouring-key slips.
pub(super) async fn press_sequentially(
    turn: &mut Turn,
    input: &PageHumanInput,
    text: &str,
    (clock, end): (&Clock, tokio::time::Instant),
) -> Result<(), CallError> {
    let budget = end.saturating_duration_since(clock.now());
    let strokes = input.typing(text, budget).await;
    dispatch_strokes(turn, strokes, true, (clock, end)).await
}
