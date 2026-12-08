//! Goodfetch's own human-like typing model (ADR 0035): types text
//! character by character with right-skewed ex-Gaussian inter-key flight
//! pauses, bounded digraph overlap on eligible unshifted pairs, and
//! occasional neighbouring-key slips drawn from static QWERTY or AZERTY
//! tables selected from the Session's locale, each slip followed by a
//! recognition pause, a `Backspace` and the intended character, so playing
//! the plan back always produces the requested text verbatim while staying
//! inside the guard's deadline.

use std::time::Duration;

use goodfetch_engine::entropy::Entropy;

use super::{
    KeyboardLayout, below, between, ex_gaussian_clamped, log_normal_clamped, millis, unit,
};

/// Ex-Gaussian inter-key flight parameters (Gaussian `N(μ, σ²)` + exponential
/// tail `Exp(τ)`), yielding a right-skewed human flight-time distribution.
const FLIGHT_MU_MS: f64 = 55.0;
const FLIGHT_SIGMA_MS: f64 = 18.0;
const FLIGHT_TAU_MS: f64 = 45.0;
const FLIGHT_BOUNDS_MS: (f64, f64) = (15.0, 320.0);

/// Probability that two consecutive distinct unshifted alphanumeric keys
/// exhibit bounded key-rollover digraph overlap (pressing the second key
/// slightly before releasing the first).
const DIGRAPH_OVERLAP_PROBABILITY: f64 = 0.22;

/// Digraph overlap range in milliseconds, further capped to a fraction of
/// both keys' dwells so key release order never inverts.
const DIGRAPH_OVERLAP_MS: (f64, f64) = (10.0, 28.0);

/// Maximum fraction of either adjacent key's dwell that a digraph overlap may
/// occupy, guaranteeing `keyDown(k1) -> keyDown(k2) -> keyUp(k1) -> keyUp(k2)`.
const DIGRAPH_OVERLAP_MAX_DWELL_RATIO: f64 = 0.35;

/// Mechanical key-hold dwell between `keyDown` and `keyUp`: log-normal median
/// (80 ms, σ = 0.25), clamped to 55–120 ms.
const KEY_DWELL_MEDIAN_MS: f64 = 80.0;
const KEY_DWELL_SIGMA: f64 = 0.25;
const KEY_DWELL_BOUNDS_MS: (f64, f64) = (55.0, 120.0);

/// The probability that an ASCII alphanumeric character slips to an
/// adjacent key before being corrected.
const SLIP_PROBABILITY: f64 = 0.05;

/// Recognition pause after a slip before pressing `Backspace`: right-skewed
/// log-normal median (105 ms, σ = 0.28), clamped to 70–210 ms.
const SLIP_PAUSE_MEDIAN_MS: f64 = 105.0;
const SLIP_PAUSE_SIGMA: f64 = 0.28;
const SLIP_PAUSE_BOUNDS_MS: (f64, f64) = (70.0, 210.0);

/// Recovery pause after `Backspace` before typing the intended character:
/// right-skewed log-normal median (70 ms, σ = 0.26), clamped to 45–150 ms.
const CORRECTION_PAUSE_MEDIAN_MS: f64 = 70.0;
const CORRECTION_PAUSE_SIGMA: f64 = 0.26;
const CORRECTION_PAUSE_BOUNDS_MS: (f64, f64) = (45.0, 150.0);

/// One step of a typing plan: what key or character to send once `after`
/// has passed since the step before it, how long to hold the key down
/// before releasing it (`dwell`), and an optional bounded `overlap` before
/// the preceding key's `keyUp` for key-rollover digraphs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Keystroke {
    pub(crate) kind: KeyKind,
    pub(crate) after: Duration,
    pub(crate) dwell: Duration,
    pub(crate) overlap: Duration,
}

/// What one typing step sends to the focused field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyKind {
    /// Types this character (through a key press when it is a keyboard key,
    /// or text insertion otherwise).
    Character(char),
    /// Presses `Backspace` to remove the character just typed in error.
    Backspace,
}

/// Plans human-like keystrokes that produce `text` verbatim using `layout`'s
/// static neighbour table, their delays adding up to at most `budget`.
pub(super) fn plan(
    entropy: &mut Entropy,
    text: &str,
    layout: KeyboardLayout,
    budget: Duration,
) -> Vec<Keystroke> {
    let mut strokes: Vec<Keystroke> = Vec::with_capacity(text.chars().count());
    let mut first = true;
    for ch in text.chars() {
        let dwell = key_dwell(entropy);
        if let Some(wrong) = maybe_slip(entropy, ch, layout) {
            let pause = if first {
                first = false;
                Duration::ZERO
            } else {
                flight_pause(entropy)
            };
            strokes.push(Keystroke {
                kind: KeyKind::Character(wrong),
                after: pause,
                dwell,
                overlap: Duration::ZERO,
            });
            strokes.push(Keystroke {
                kind: KeyKind::Backspace,
                after: log_normal_clamped(
                    entropy,
                    SLIP_PAUSE_MEDIAN_MS,
                    SLIP_PAUSE_SIGMA,
                    SLIP_PAUSE_BOUNDS_MS,
                ),
                dwell: key_dwell(entropy),
                overlap: Duration::ZERO,
            });
            strokes.push(Keystroke {
                kind: KeyKind::Character(ch),
                after: log_normal_clamped(
                    entropy,
                    CORRECTION_PAUSE_MEDIAN_MS,
                    CORRECTION_PAUSE_SIGMA,
                    CORRECTION_PAUSE_BOUNDS_MS,
                ),
                dwell: key_dwell(entropy),
                overlap: Duration::ZERO,
            });
        } else {
            let (after, overlap) = if first {
                first = false;
                (Duration::ZERO, Duration::ZERO)
            } else if let Some(overlap) = maybe_digraph_overlap(entropy, strokes.last(), ch, dwell)
            {
                (Duration::ZERO, overlap)
            } else {
                (flight_pause(entropy), Duration::ZERO)
            };
            strokes.push(Keystroke {
                kind: KeyKind::Character(ch),
                after,
                dwell,
                overlap,
            });
        }
    }
    scale_keystrokes(&mut strokes, budget);
    strokes
}

fn flight_pause(entropy: &mut Entropy) -> Duration {
    ex_gaussian_clamped(
        entropy,
        FLIGHT_MU_MS,
        FLIGHT_SIGMA_MS,
        FLIGHT_TAU_MS,
        FLIGHT_BOUNDS_MS,
    )
}

fn key_dwell(entropy: &mut Entropy) -> Duration {
    log_normal_clamped(
        entropy,
        KEY_DWELL_MEDIAN_MS,
        KEY_DWELL_SIGMA,
        KEY_DWELL_BOUNDS_MS,
    )
}

/// Whether `ch` is an unshifted ASCII letter or digit safe for two-key
/// rollover without changing modifier (`Shift`) state.
const fn overlap_safe(ch: char) -> bool {
    ch.is_ascii_lowercase() || ch.is_ascii_digit()
}

/// Optionally produces a bounded digraph overlap when `previous` and `ch` form
/// an eligible distinct unshifted pair and `previous` did not itself start
/// during an overlap (keeping at most two keys depressed simultaneously).
fn maybe_digraph_overlap(
    entropy: &mut Entropy,
    previous: Option<&Keystroke>,
    ch: char,
    dwell: Duration,
) -> Option<Duration> {
    let prev = previous?;
    if !prev.overlap.is_zero() || !overlap_safe(ch) {
        return None;
    }
    let KeyKind::Character(prev_ch) = prev.kind else {
        return None;
    };
    if prev_ch == ch || !overlap_safe(prev_ch) {
        return None;
    }
    if unit(entropy) >= DIGRAPH_OVERLAP_PROBABILITY {
        return None;
    }
    let max_overlap_ms =
        prev.dwell.min(dwell).as_secs_f64() * 1000.0 * DIGRAPH_OVERLAP_MAX_DWELL_RATIO;
    if max_overlap_ms < 1.0 {
        return None;
    }
    let raw_ms = between(entropy, DIGRAPH_OVERLAP_MS);
    let overlap = millis(raw_ms.min(max_overlap_ms));
    (!overlap.is_zero() && overlap < prev.dwell && overlap < dwell).then_some(overlap)
}

/// Scales inter-key pauses, key-hold dwells, and digraph overlaps down
/// proportionally with integer floor division when their sum exceeds `budget`,
/// so total typing time never exceeds `budget` even by one nanosecond.
fn scale_keystrokes(strokes: &mut [Keystroke], budget: Duration) {
    let total: u128 = strokes
        .iter()
        .map(|step| step.after.as_nanos().saturating_add(step.dwell.as_nanos()))
        .sum();
    let budget_ns = budget.as_nanos();
    if total > budget_ns && total > 0 {
        for index in 0..strokes.len() {
            let after_ns = strokes[index].after.as_nanos().saturating_mul(budget_ns) / total;
            let dwell_ns = strokes[index].dwell.as_nanos().saturating_mul(budget_ns) / total;
            let overlap_ns = strokes[index].overlap.as_nanos().saturating_mul(budget_ns) / total;
            strokes[index].after =
                Duration::from_nanos(u64::try_from(after_ns).unwrap_or(u64::MAX));
            strokes[index].dwell =
                Duration::from_nanos(u64::try_from(dwell_ns).unwrap_or(u64::MAX));
            let scaled_overlap =
                Duration::from_nanos(u64::try_from(overlap_ns).unwrap_or(u64::MAX));
            // Keep overlap strictly smaller than both adjacent dwells after scaling.
            let prev_dwell = index
                .checked_sub(1)
                .map_or(Duration::ZERO, |prev| strokes[prev].dwell);
            let max_overlap = prev_dwell.min(strokes[index].dwell) / 2;
            strokes[index].overlap = if max_overlap.is_zero() {
                Duration::ZERO
            } else {
                scaled_overlap.min(max_overlap)
            };
        }
    }
}

/// Draws a neighbouring key from `layout`'s static compile-time table when
/// `ch` slips, or `None` when typed cleanly.
fn maybe_slip(entropy: &mut Entropy, ch: char, layout: KeyboardLayout) -> Option<char> {
    let lower = ch.to_ascii_lowercase();
    let neighbours = match layout {
        KeyboardLayout::Qwerty => qwerty_neighbours(lower),
        KeyboardLayout::Azerty => azerty_neighbours(lower),
    }?;
    if unit(entropy) >= SLIP_PROBABILITY {
        return None;
    }
    let chosen = neighbours.as_bytes()[below(entropy, neighbours.len())] as char;
    Some(if ch.is_ascii_uppercase() {
        chosen.to_ascii_uppercase()
    } else {
        chosen
    })
}

/// Adjacent keys on a standard QWERTY layout for lowercase ASCII letters
/// and digits.
pub(super) const fn qwerty_neighbours(ch: char) -> Option<&'static str> {
    match ch {
        'a' => Some("qwsz"),
        'b' => Some("vghn"),
        'c' => Some("xdfv"),
        'd' => Some("serfcx"),
        'e' => Some("wsdr"),
        'f' => Some("drtgvc"),
        'g' => Some("ftyhbv"),
        'h' => Some("gyujnb"),
        'i' => Some("ujko"),
        'j' => Some("huikmn"),
        'k' => Some("jiolm"),
        'l' => Some("kop"),
        'm' => Some("njk"),
        'n' => Some("bhjm"),
        'o' => Some("iklp"),
        'p' => Some("ol"),
        'q' => Some("wa"),
        'r' => Some("edft"),
        's' => Some("awedxz"),
        't' => Some("rfgy"),
        'u' => Some("yhji"),
        'v' => Some("cfgb"),
        'w' => Some("qase"),
        'x' => Some("zsdc"),
        'y' => Some("tghu"),
        'z' => Some("asx"),
        // Digits slip only to adjacent digits so `<input type="number">`
        // accepts the slip before `Backspace` removes it (never deleting the
        // preceding valid digit).
        '0' => Some("9"),
        '1' => Some("2"),
        '2' => Some("13"),
        '3' => Some("24"),
        '4' => Some("35"),
        '5' => Some("46"),
        '6' => Some("57"),
        '7' => Some("68"),
        '8' => Some("79"),
        '9' => Some("80"),
        _ => None,
    }
}

/// Adjacent keys on a French AZERTY layout for lowercase ASCII letters and
/// digits (static compile-time lookup, zero runtime allocation).
pub(super) const fn azerty_neighbours(ch: char) -> Option<&'static str> {
    match ch {
        'a' => Some("zq"),
        'b' => Some("vngh"),
        'c' => Some("xvdf"),
        'd' => Some("sfrexc"),
        'e' => Some("zrds"),
        'f' => Some("dgtrcv"),
        'g' => Some("fhytvb"),
        'h' => Some("gjuybn"),
        'i' => Some("uojk"),
        'j' => Some("hkiun"),
        'k' => Some("jloi"),
        'l' => Some("kmpo"),
        'm' => Some("lp"),
        'n' => Some("bhj"),
        'o' => Some("ipkl"),
        'p' => Some("olm"),
        'q' => Some("aswz"),
        'r' => Some("etdf"),
        's' => Some("qdzewx"),
        't' => Some("ryfg"),
        'u' => Some("yihj"),
        'v' => Some("cbfg"),
        'w' => Some("qxs"),
        'x' => Some("wcsd"),
        'y' => Some("tugh"),
        'z' => Some("aeqs"),
        // Digits slip only to adjacent digits so `<input type="number">`
        // accepts the slip before `Backspace` removes it.
        '0' => Some("9"),
        '1' => Some("2"),
        '2' => Some("13"),
        '3' => Some("24"),
        '4' => Some("35"),
        '5' => Some("46"),
        '6' => Some("57"),
        '7' => Some("68"),
        '8' => Some("79"),
        '9' => Some("80"),
        _ => None,
    }
}
