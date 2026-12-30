//! Human-like CDP input dispatch inside the guard's deadlines (ADR 0035;
//! spec #599, #1018, #4614): curved pointer approaches with hover-settle and
//! mechanical button-hold dwell, wheel scrolling, press-and-hold micro-tremors,
//! and key-by-key typing with split `keyDown`/`keyUp` dwell and cancel-safe
//! release drop guards.

use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::jsonrpc::ProtocolFailure;

use super::HeldPointer;
use crate::cdp::{CdpPage, KeyPress, keys};
use crate::errors::Unanswered;
use crate::human_input::{KeyKind, Keystroke, PageHumanInput, Point, Viewport, scale_keystrokes};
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

/// Minimum deadline headroom reserved by [`pace_placeholder`] so the follow-up
/// `insert_text` / `press_each` dispatch still completes under short
/// `timeout.action` settings (#1022).
const PLACEHOLDER_DISPATCH_HEADROOM: Duration = Duration::from_millis(100);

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
/// releasing (with a cancel-safe drop guard).
pub(super) async fn click(
    turn: &mut Turn,
    input: &PageHumanInput,
    (target, viewport): (Point, Viewport),
    (clock, end): (&Clock, tokio::time::Instant),
) -> Result<(), CallError> {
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
    Ok(())
}

/// Target scroll geometry and optional child-frame anchor for [`scroll`].
#[derive(Clone, Copy)]
pub(super) struct ScrollSpec {
    pub(super) delta: (f64, f64),
    pub(super) viewport: Viewport,
    pub(super) anchor_override: Option<(f64, f64)>,
}

/// Target geometry and hold duration for [`press_and_hold`].
#[derive(Clone, Copy)]
pub(super) struct HoldSpec {
    pub(super) target: Point,
    pub(super) viewport: Viewport,
    pub(super) hold: Duration,
}

/// Clock and absolute deadline shared by paced human-input helpers.
#[derive(Clone, Copy)]
pub(super) struct PaceDeadline<'a> {
    pub(super) clock: &'a Clock,
    pub(super) end: tokio::time::Instant,
}

/// Scrolls the viewport by `spec.delta` using cursor-anchored human-like wheel
/// notches, or anchored at `spec.anchor_override` in main-viewport CSS pixels
/// when scrolling inside a child frame.
pub(super) async fn scroll(
    turn: &Turn,
    input: &PageHumanInput,
    spec: ScrollSpec,
    deadline: PaceDeadline<'_>,
) -> Result<(), CallError> {
    let budget = deadline
        .end
        .saturating_duration_since(deadline.clock.now())
        .min(HUMAN_MOTION_CAP);
    let plan = input.wheel_plan(spec.delta, spec.viewport, budget).await;
    let anchor = spec
        .anchor_override
        .unwrap_or((plan.anchor.x, plan.anchor.y));
    for notch in plan.notches {
        pace(deadline.clock, deadline.end, notch.after).await;
        turn.pointer_wheel(anchor, notch.delta).await?;
    }
    Ok(())
}

/// Presses and holds `spec.target` for `spec.hold`, using human-like approach
/// and correlated Ornstein–Uhlenbeck micro-tremors when `input` is present,
/// releasing at the final tremor coordinate without snap-back.
pub(super) async fn press_and_hold(
    turn: &mut Turn,
    input: Option<&PageHumanInput>,
    spec: HoldSpec,
    deadline: PaceDeadline<'_>,
) -> Result<(), CallError> {
    let remaining = deadline
        .end
        .saturating_duration_since(deadline.clock.now())
        .min(HUMAN_HOLD_CAP);
    if let Some(input) = input {
        let plan = input
            .press_and_hold(spec.target, spec.hold, spec.viewport, remaining)
            .await;
        for step in plan.approach {
            pace(deadline.clock, deadline.end, step.after).await;
            turn.pointer_move_to(step.to.x, step.to.y).await?;
        }
        let mut current = spec.target;
        let mut pointer_guard = HeldPointer::arm(turn.cdp(), current);
        turn.pointer_down(current.x, current.y).await?;
        for tremor in plan.hold_moves {
            pace(deadline.clock, deadline.end, tremor.after).await;
            match turn.pointer_drag_to(tremor.to.x, tremor.to.y).await {
                Ok(()) => {
                    current = tremor.to;
                    pointer_guard.move_to(current);
                }
                Err(error) => {
                    if turn.pointer_up(current.x, current.y).await.is_ok() {
                        pointer_guard.disarm();
                    }
                    return Err(error);
                }
            }
        }
        pace(deadline.clock, deadline.end, plan.release_after).await;
        turn.pointer_up(current.x, current.y).await?;
        pointer_guard.disarm();
    } else {
        turn.pointer_move_to(spec.target.x, spec.target.y).await?;
        let mut pointer_guard = HeldPointer::arm(turn.cdp(), spec.target);
        turn.pointer_down(spec.target.x, spec.target.y).await?;
        pace(deadline.clock, deadline.end, spec.hold.min(remaining)).await;
        turn.pointer_up(spec.target.x, spec.target.y).await?;
        pointer_guard.disarm();
    }
    Ok(())
}

/// Whether `kind` dispatches as a physical keyboard key press (`keyDown` /
/// `keyUp`) rather than `Input.insertText`, shared by [`resolve_key`] and
/// [`slip_keydown_indices`] so keydown-index accounting cannot drift.
pub(super) const fn is_physical_key(kind: KeyKind, enter_as_key: bool) -> bool {
    match kind {
        KeyKind::Backspace => true,
        KeyKind::Character(ch) => {
            (enter_as_key && matches!(ch, '\n' | '\r')) || (ch.is_ascii() && !ch.is_ascii_control())
        }
    }
}

/// Resolves a [`KeyKind`] to a keyboard [`KeyPress`] when it maps to a
/// physical key press, or `None` when it must go through `insert_text`.
pub(super) fn resolve_key(
    kind: KeyKind,
    enter_as_key: bool,
) -> Result<Option<KeyPress>, CallError> {
    if !is_physical_key(kind, enter_as_key) {
        // Control characters (`\t`, `\n` in `fill`, etc.) and non-ASCII text go
        // through `insert_text`, matching direct `fill` so `\t` never shifts
        // focus and `\n` never submits a single-line form.
        return Ok(None);
    }
    match kind {
        KeyKind::Backspace => keys::events("Backspace").map(Some).map_err(|unknown| {
            CallError::protocol(ProtocolFailure::InternalError, unknown.to_string())
        }),
        KeyKind::Character('\n' | '\r') => keys::events("Enter").map(Some).map_err(|unknown| {
            CallError::protocol(ProtocolFailure::InternalError, unknown.to_string())
        }),
        KeyKind::Character(ch) => {
            let text = ch.to_string();
            keys::events(&text).map(Some).map_err(|unknown| {
                CallError::protocol(ProtocolFailure::InternalError, unknown.to_string())
            })
        }
    }
}

/// Returns the 0-based trusted `keydown` indices of every slipped character in
/// `strokes` (counting only strokes dispatched as physical keyboard keys in
/// `press_sequentially`, skipping characters delivered via `Input.insertText`),
/// passed to `check.js` so its in-page capture-phase slip guard suppresses any
/// following `Backspace` when the slipped key did not mutate the target field
/// (ADR 0035, #1022).
pub(super) fn slip_keydown_indices(strokes: &[Keystroke]) -> Vec<usize> {
    let mut indices = Vec::new();
    let mut keydown_idx = 0usize;
    for (index, stroke) in strokes.iter().enumerate() {
        if is_physical_key(stroke.kind, true) {
            if matches!(stroke.kind, KeyKind::Character(_))
                && strokes
                    .get(index + 1)
                    .is_some_and(|next| next.kind == KeyKind::Backspace)
            {
                indices.push(keydown_idx);
            }
            keydown_idx += 1;
        }
    }
    indices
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

        let (mut held, remaining_dwell) =
            if let Some((mut prev_held, overlap_rem)) = pending_up.take() {
                // Bounded digraph overlap: press the next key down while the
                // previous key is still held, with both keys guarded by `HeldKey`.
                let held = HeldKey::arm(turn.cdp(), key);
                turn.key_down(&held.key).await?;
                pace(clock, end, overlap_rem).await;
                turn.key_up(&prev_held.key).await?;
                prev_held.disarm();
                (held, stroke.dwell.saturating_sub(overlap_rem))
            } else {
                pace(clock, end, stroke.after).await;
                let held = HeldKey::arm(turn.cdp(), key);
                turn.key_down(&held.key).await?;
                (held, stroke.dwell)
            };
        if !next_overlap.is_zero() && next_overlap < remaining_dwell {
            pace(clock, end, remaining_dwell.saturating_sub(next_overlap)).await;
            pending_up = Some((held, next_overlap));
        } else {
            pace(clock, end, remaining_dwell).await;
            turn.key_up(&held.key).await?;
            held.disarm();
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

/// Rescales pre-planned `strokes` to the remaining deadline before `end` and
/// dispatches them sequentially into the focused target (paired with
/// `check.js`'s in-page capture-phase slip guard armed from
/// [`slip_keydown_indices`]; ADR 0035, #1022).
pub(super) async fn press_sequentially_planned(
    turn: &mut Turn,
    mut strokes: Vec<Keystroke>,
    (clock, end): (&Clock, tokio::time::Instant),
) -> Result<(), CallError> {
    let budget = end.saturating_duration_since(clock.now());
    scale_keystrokes(&mut strokes, budget);
    dispatch_strokes(turn, strokes, true, (clock, end)).await
}

/// Paces a human-like typing delay computed solely from `placeholder`
/// (`%<name>%`) so the typing model never sees a resolved Secret value
/// (ADR 0092, #1022), reserving headroom before `end` for the follow-up
/// `insert_text` / `press_each` dispatch.
pub(super) async fn pace_placeholder(
    input: &PageHumanInput,
    placeholder: &str,
    (clock, end): (&Clock, tokio::time::Instant),
) {
    let remaining = end.saturating_duration_since(clock.now());
    let pace_budget = remaining
        .saturating_sub(PLACEHOLDER_DISPATCH_HEADROOM)
        .min(remaining / 2);
    let token = format!("%{placeholder}%");
    let strokes = input.typing(&token, pace_budget).await;
    let total = strokes.iter().fold(Duration::ZERO, |acc, stroke| {
        acc.saturating_add(stroke.after)
            .saturating_add(stroke.dwell)
            .saturating_sub(stroke.overlap)
    });
    pace(clock, end, total.min(pace_budget)).await;
}
