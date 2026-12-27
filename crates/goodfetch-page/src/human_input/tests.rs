#![expect(
    clippy::disallowed_methods,
    reason = "unit tests seed Entropy directly (ADR 0059)"
)]

use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use goodfetch_engine::entropy::Entropy;
use proptest::prelude::*;
use rstest::rstest;
use serde_json::json;

use super::recordings::{CURSORY_FILE, RecordingsError, cursory_pin, replacement_path};
use super::{
    EVENTS_PER_GESTURE, HumanInput, InputStyle, KeyKind, KeyboardLayout, Keystroke, Point,
    Recordings, ScrollStyle, Shapes, TREMOR_RADIUS, Viewport,
};

impl HumanInput {
    /// Where the pointer is, once a path moved it.
    fn at(&self) -> Option<Point> {
        self.at
    }
}

fn default_input(seed: u64, recorded: bool) -> HumanInput {
    HumanInput::with_style(
        Entropy::seeded(seed),
        shapes(recorded),
        InputStyle::default(),
    )
}

/// Replays a typing plan into a buffer, applying `Backspace` to the last
/// typed character.
fn replay(strokes: &[Keystroke]) -> String {
    let mut buffer = String::new();
    for stroke in strokes {
        match stroke.kind {
            KeyKind::Character(ch) => buffer.push(ch),
            KeyKind::Backspace => {
                buffer.pop();
            }
        }
    }
    buffer
}

const VIEWPORT: Viewport = Viewport {
    width: 1280.0,
    height: 720.0,
};

/// Cursory's format, gzip-compressed, holding `recordings`.
fn compressed(recordings: &serde_json::Value) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(recordings.to_string().as_bytes())
        .unwrap();
    encoder.finish().unwrap()
}

/// A recording of an arc from `(0, 0)` to `(length, 0)` bowing `bow`
/// pixels off the line, sampled every 16 ms, in Cursory's format.
fn arc(length: f64, bow: f64, samples: u32) -> serde_json::Value {
    let points: Vec<[f64; 2]> = (0..=samples)
        .map(|sample| {
            let t = f64::from(sample) / f64::from(samples);
            [length * t, bow * (std::f64::consts::PI * t).sin()]
        })
        .collect();
    let timing: Vec<f64> = (0..=samples)
        .map(|sample| 1000.0 + 16.0 * f64::from(sample))
        .collect();
    json!({
        "start": points[0], "end": points[points.len() - 1], "points": points,
        "timing": timing, "dx": length, "dy": 0.0, "length": length,
    })
}

/// A handful of arcs of several lengths, one with more samples than a
/// gesture's bound.
fn recordings() -> Recordings {
    let file = json!([
        arc(80.0, 12.0, 20),
        arc(300.0, -40.0, 45),
        arc(600.0, 60.0, 70),
        arc(900.0, 90.0, 160),
        arc(1400.0, -120.0, 90),
        arc(0.2, 0.0, 10),
    ]);
    Recordings::parse(&compressed(&file)).unwrap()
}

fn shapes(recorded: bool) -> Arc<Shapes> {
    Arc::new(if recorded {
        Shapes::Recorded(recordings())
    } else {
        Shapes::GhostCursor
    })
}

/// The farthest a path's points are from the straight line between its
/// ends.
fn bow(from: Point, points: &[Point]) -> f64 {
    let to = points[points.len() - 1];
    let length = from.distance(to);
    points
        .iter()
        .map(|point| {
            ((to.x - from.x) * (from.y - point.y) - (from.x - point.x) * (to.y - from.y)).abs()
                / length
        })
        .fold(0.0, f64::max)
}

fn point() -> impl Strategy<Value = Point> {
    (0.0..1280.0_f64, 0.0..720.0_f64).prop_map(|(x, y)| Point { x, y })
}

proptest! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    /// For every seed, a path from wherever the pointer is ends exactly on
    /// its target, stays in the viewport, sends at most the gesture's
    /// bound of moves and fits the time the guard gives it, whatever the
    /// shapes; so does the next path, from where the first ended.
    ///
    /// Covers: `story:8-43`, `setting:stealth.human_input`
    #[test]
    fn a_path_ends_on_its_target_within_the_guards_deadline(
        seed: u64,
        recorded: bool,
        targets in (point(), point()),
        budget in 0..3_000_u64,
    ) {
        let budget = Duration::from_millis(budget);
        let mut input = default_input(seed, recorded);
        for target in [targets.0, targets.1] {
            let moves = input.click_plan(target, VIEWPORT, budget).approach;

            prop_assert!(!moves.is_empty() && moves.len() <= EVENTS_PER_GESTURE);
            prop_assert_eq!(moves[moves.len() - 1].to, target);
            prop_assert!(moves.iter().map(|step| step.after).sum::<Duration>() <= budget);
            prop_assert!(moves.iter().all(|step| (0.0..VIEWPORT.width).contains(&step.to.x) && (0.0..VIEWPORT.height).contains(&step.to.y)));
            prop_assert_eq!(input.at(), Some(target));
        }
    }

    /// For every seed and scroll style, a scroll's notches add up to its
    /// distance, are at most the gesture's bound, anchor inside the viewport,
    /// and fit the time the guard gives them.
    ///
    /// Covers: `story:8-42`
    #[test]
    fn a_scroll_adds_up_to_its_distance_within_the_deadline(
        seed: u64,
        trackpad: bool,
        delta in (-20_000.0..20_000.0_f64, -20_000.0..20_000.0_f64),
        budget in 0..3_000_u64,
    ) {
        let budget = Duration::from_millis(budget);
        let style = InputStyle {
            scroll: if trackpad {
                ScrollStyle::TrackpadInertial
            } else {
                ScrollStyle::MouseWheel
            },
            ..InputStyle::default()
        };
        let plan = HumanInput::with_style(Entropy::seeded(seed), shapes(false), style)
            .wheel_plan(delta, VIEWPORT, budget);

        prop_assert!((0.0..VIEWPORT.width).contains(&plan.anchor.x));
        prop_assert!((0.0..VIEWPORT.height).contains(&plan.anchor.y));
        prop_assert!(!plan.notches.is_empty() && plan.notches.len() <= EVENTS_PER_GESTURE);
        let sum = plan.notches.iter().fold((0.0, 0.0), |sum, notch| (sum.0 + notch.delta.0, sum.1 + notch.delta.1));
        prop_assert!((sum.0 - delta.0).abs() < 1e-6 && (sum.1 - delta.1).abs() < 1e-6);
        prop_assert!(plan.notches.iter().map(|notch| notch.after).sum::<Duration>() <= budget);
    }

    /// For every seed, typing produces the requested text verbatim after
    /// any slipped-key corrections, within the guard's deadline.
    ///
    /// Covers: `story:8-42`
    #[test]
    fn typing_reproduces_the_exact_text_within_the_deadline(
        seed: u64,
        text in "[a-zA-Z0-9 ._-]{0,80}",
        budget in 0..5_000_u64,
    ) {
        let budget = Duration::from_millis(budget);
        let strokes = default_input(seed, false).typing(&text, budget);

        prop_assert_eq!(replay(&strokes), text);
        prop_assert!(
            strokes
                .iter()
                .map(|step| step.after + step.dwell)
                .sum::<Duration>()
                <= budget
        );
    }

    /// For every seed, a press-and-hold approaches the target, holds with
    /// micro-tremors inside the viewport and within the event bound, and
    /// finishes inside the guard's deadline.
    ///
    /// Covers: `story:8-42`
    #[test]
    fn press_and_hold_stays_on_target_within_the_deadline(
        seed: u64,
        recorded: bool,
        target in point(),
        hold in 0..2_000_u64,
        budget in 0..3_000_u64,
    ) {
        let hold = Duration::from_millis(hold);
        let budget = Duration::from_millis(budget);
        let mut input = default_input(seed, recorded);
        let plan = input.press_and_hold(target, hold, VIEWPORT, budget);

        prop_assert!(!plan.approach.is_empty());
        prop_assert!(plan.approach.len() + plan.hold_moves.len() <= EVENTS_PER_GESTURE);
        prop_assert_eq!(plan.approach[plan.approach.len() - 1].to, target);
        let total: Duration = plan
            .approach
            .iter()
            .chain(&plan.hold_moves)
            .map(|step| step.after)
            .sum::<Duration>()
            + plan.release_after;
        prop_assert!(total <= budget);
        let in_viewport = plan.hold_moves.iter().all(|step| {
            (0.0..VIEWPORT.width).contains(&step.to.x)
                && (0.0..VIEWPORT.height).contains(&step.to.y)
                && step.to.distance(target) <= TREMOR_RADIUS + 1e-9
        });
        prop_assert!(in_viewport);
        let expected_at = plan.hold_moves.last().map_or(target, |step| step.to);
        prop_assert_eq!(input.at(), Some(expected_at));
    }
}

/// Typing occasionally makes a neighbouring-key slip and corrects it with
/// `Backspace` before producing the requested text.
///
/// Covers: `story:8-42`
#[test]
fn typing_makes_and_corrects_neighbouring_key_slips() {
    let text = "the quick brown fox jumps over the lazy dog 1234567890";
    let mut saw_slip = false;
    for seed in 0..20 {
        let strokes = default_input(seed, false).typing(text, Duration::from_secs(30));
        assert_eq!(replay(&strokes), text);
        if strokes
            .iter()
            .any(|step| matches!(step.kind, KeyKind::Backspace))
        {
            saw_slip = true;
        }
    }
    assert!(
        saw_slip,
        "expected at least one corrected slip across 20 seeds"
    );
}

/// Digit typing slips only to adjacent digits, so `<input type="number">`
/// accepts the slipped key before `Backspace` removes it (never deleting
/// the preceding valid digit).
#[test]
fn digit_typing_slips_only_to_digits() {
    let text = "012345678901234567890123456789";
    let mut saw_slip = false;
    for seed in 0..20 {
        let strokes = default_input(seed, false).typing(text, Duration::from_secs(5));
        assert_eq!(replay(&strokes), text, "seed {seed}");
        for stroke in &strokes {
            match stroke.kind {
                KeyKind::Character(ch) => {
                    assert!(ch.is_ascii_digit(), "non-digit slip {ch:?} on seed {seed}");
                }
                KeyKind::Backspace => saw_slip = true,
            }
        }
    }
    assert!(saw_slip, "expected at least one digit slip across 20 seeds");
}

/// A gzip decompression bomb (small compressed archive expanding past the
/// decompressed cap) is refused with `RecordingsError::TooLarge` rather
/// than exhausting memory.
#[test]
fn decompression_bomb_is_refused_without_exhausting_memory() {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    let chunk = vec![b' '; 1024 * 1024];
    for _ in 0..65 {
        encoder.write_all(&chunk).unwrap();
    }
    let bomb = encoder.finish().unwrap();
    assert!(
        bomb.len() < 1024 * 1024,
        "expected tiny compressed bomb, got {} bytes",
        bomb.len()
    );
    assert!(matches!(
        Recordings::parse(&bomb),
        Err(RecordingsError::TooLarge)
    ));
}

/// Cursory's pinned artifact is a runtime Browser cache download of kind
/// `mouse_movements` whose replacement path sits inside the cache.
///
/// Covers: `story:8-43`
#[test]
fn cursory_pin_targets_mouse_movements_cache_entry() {
    let pin = cursory_pin();
    assert_eq!(
        pin.id.kind,
        goodfetch_protocol::browser_cache::ArtifactKind::MouseMovements
    );
    assert!(pin.url.starts_with("https://"));
    assert!(pin.url.ends_with(CURSORY_FILE));
    assert!(pin.archive_digest.is_some());
    assert!(
        replacement_path(std::path::Path::new("/cache"))
            .ends_with("mouse_movements/cursory/trajectories.json.gz")
    );
}

/// A long move is a curve, not a straight line, from the recordings and
/// from the ghost-cursor port alike, and takes some time.
///
/// Covers: `story:8-43`
#[rstest]
fn a_long_move_is_not_a_straight_line(#[values(true, false)] recorded: bool) {
    let from = Point { x: 100.0, y: 600.0 };
    let to = Point { x: 900.0, y: 200.0 };
    for seed in 0..20 {
        let mut input = default_input(seed, recorded);
        input.click_plan(from, VIEWPORT, Duration::from_secs(2));

        let moves = input
            .click_plan(to, VIEWPORT, Duration::from_secs(2))
            .approach;

        let points: Vec<Point> = moves.iter().map(|step| step.to).collect();
        assert!(bow(from, &points) > 5.0, "seed {seed}: {points:?}");
        assert!(moves.len() > 5, "seed {seed}");
        assert!(moves.iter().map(|step| step.after).sum::<Duration>() > Duration::from_millis(100));
    }
}

/// One seed gives one path; another seed gives another.
#[rstest]
fn a_seed_gives_one_path(#[values(true, false)] recorded: bool) {
    let path = |seed| {
        default_input(seed, recorded)
            .click_plan(
                Point { x: 640.0, y: 360.0 },
                VIEWPORT,
                Duration::from_secs(1),
            )
            .approach
    };

    assert_eq!(path(7), path(7));
    assert_ne!(path(7), path(8));
}

/// A file that is not Cursory's gzip-compressed JSON, or holds no usable
/// movement, is refused, and the Run falls back on the ghost-cursor port.
#[rstest]
#[case::not_gzip(b"[]".to_vec(), "Unreadable")]
#[case::not_the_format(compressed(&json!({ "points": [] })), "Format")]
#[case::no_usable_movement(compressed(&json!([arc(0.2, 0.0, 10), { "points": [[0, 0], [5, 5]], "timing": [0] }])), "Empty")]
fn unusable_recordings_are_refused(#[case] file: Vec<u8>, #[case] expected: &str) {
    let error = Recordings::parse(&file).unwrap_err();

    let kind = match error {
        RecordingsError::Unreadable(_) => "Unreadable",
        RecordingsError::TooLarge => "TooLarge",
        RecordingsError::Format(_) => "Format",
        RecordingsError::Empty => "Empty",
    };
    assert_eq!(kind, expected);
}

/// Click offset candidates are deterministic per seed, bounded inside the inner
/// safe band (`[-0.325, 0.325]`), and avoid exact dead-center `(0, 0)`.
#[test]
fn click_offsets_are_deterministic_and_inside_inner_safe_band() {
    let first = default_input(11, false).click_offsets();
    let again = default_input(11, false).click_offsets();
    let other = default_input(12, false).click_offsets();

    assert_eq!(first, again);
    assert_ne!(first, other);
    assert_eq!(first.len(), super::CLICK_OFFSET_CANDIDATES);
    for [dx, dy] in first {
        assert!(dx.is_finite() && dy.is_finite());
        assert!(
            (-0.325..=0.325).contains(&dx) && (-0.325..=0.325).contains(&dy),
            "offset outside inner safe band: [{dx}, {dy}]"
        );
        assert!(
            dx.abs() > f64::EPSILON || dy.abs() > f64::EPSILON,
            "offset should not be exact geometric center"
        );
    }
}

/// A human-like click plan includes non-zero log-normal hover-settle and
/// button-hold dwell within the specified bands when unscaled, and scales
/// cleanly to fit any tight action budget.
#[test]
fn click_plan_has_hover_settle_and_press_dwell_within_budget() {
    let target = Point { x: 400.0, y: 300.0 };
    for seed in 0..30 {
        let mut input = default_input(seed, false);
        let generous = Duration::from_secs(5);
        let plan = input.click_plan(target, VIEWPORT, generous);
        assert!(!plan.approach.is_empty() && plan.approach.len() <= EVENTS_PER_GESTURE);
        assert_eq!(plan.approach[plan.approach.len() - 1].to, target);
        assert!(
            plan.hover_settle >= Duration::from_millis(35)
                && plan.hover_settle <= Duration::from_millis(140),
            "seed {seed}: hover_settle={:?}",
            plan.hover_settle
        );
        assert!(
            plan.press_dwell >= Duration::from_millis(55)
                && plan.press_dwell <= Duration::from_millis(135),
            "seed {seed}: press_dwell={:?}",
            plan.press_dwell
        );
        let total: Duration = plan
            .approach
            .iter()
            .map(|step| step.after)
            .sum::<Duration>()
            + plan.hover_settle
            + plan.press_dwell;
        assert!(total <= generous, "seed {seed}: total={total:?}");

        let tight = Duration::from_millis(80);
        let tight_plan = default_input(seed, false).click_plan(target, VIEWPORT, tight);
        let tight_total: Duration = tight_plan
            .approach
            .iter()
            .map(|step| step.after)
            .sum::<Duration>()
            + tight_plan.hover_settle
            + tight_plan.press_dwell;
        assert!(
            tight_total <= tight,
            "seed {seed}: tight_total={tight_total:?}"
        );
        assert!(!tight_plan.hover_settle.is_zero() || !tight_plan.press_dwell.is_zero());
    }
}

/// Every human-like typing stroke carries a non-zero log-normal key dwell
/// within the natural mechanical band when unscaled and fits tight budgets.
#[test]
fn typing_strokes_carry_log_normal_dwell_within_budget() {
    for seed in 0..20 {
        let strokes = default_input(seed, false).typing("hello world", Duration::from_secs(30));
        assert_eq!(replay(&strokes), "hello world");
        for stroke in &strokes {
            assert!(
                stroke.dwell >= Duration::from_millis(55)
                    && stroke.dwell <= Duration::from_millis(120),
                "seed {seed}: dwell={:?}",
                stroke.dwell
            );
        }

        let tight = Duration::from_millis(100);
        let tight_strokes = default_input(seed, false).typing("hello world", tight);
        let total: Duration = tight_strokes
            .iter()
            .map(|stroke| stroke.after + stroke.dwell)
            .sum();
        assert!(total <= tight, "seed {seed}: total={total:?}");
    }
}

/// Human-like typing emits right-skewed ex-Gaussian inter-key flights and
/// bounded digraph overlaps on eligible unshifted pairs.
#[test]
fn typing_emits_right_skewed_ex_gaussian_flights_and_bounded_digraph_overlap() {
    let text = "the quick brown fox jumps over the lazy dog and types naturally";
    let mut flights_ms = Vec::new();
    let mut overlap_count = 0usize;
    for seed in 0..40 {
        let strokes = default_input(seed, false).typing(text, Duration::from_secs(60));
        assert_eq!(replay(&strokes), text);
        for pair in strokes.windows(2) {
            let (prev, curr) = (pair[0], pair[1]);
            if !curr.overlap.is_zero() {
                overlap_count += 1;
                assert!(curr.after.is_zero());
                assert!(
                    prev.overlap.is_zero(),
                    "must not chain >2 simultaneous keys"
                );
                assert!(curr.overlap < prev.dwell && curr.overlap < curr.dwell);
            } else if matches!(prev.kind, KeyKind::Character(_))
                && matches!(curr.kind, KeyKind::Character(_))
            {
                flights_ms.push(curr.after.as_secs_f64() * 1000.0);
            }
        }
    }
    assert!(
        overlap_count > 50,
        "expected bounded digraph overlaps, got {overlap_count}"
    );
    assert!(flights_ms.len() > 500);
    let count = f64::from(u32::try_from(flights_ms.len()).unwrap());
    let mean = flights_ms.iter().sum::<f64>() / count;
    let mut sorted = flights_ms.clone();
    sorted.sort_by(f64::total_cmp);
    let median = sorted[sorted.len() / 2];
    let variance = flights_ms.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / count;
    let std_dev = variance.sqrt();
    let skewness = flights_ms
        .iter()
        .map(|v| ((v - mean) / std_dev).powi(3))
        .sum::<f64>()
        / count;
    assert!(
        mean > median,
        "expected right-skewed mean ({mean:.2}) > median ({median:.2})"
    );
    assert!(
        skewness > 0.35,
        "expected positive ex-Gaussian skewness, got {skewness:.3}"
    );
}

/// French locales select the static AZERTY neighbour table while other locales
/// default to QWERTY; slipped keys always belong to the active layout's table.
#[test]
fn typing_selects_azerty_neighbours_for_french_locales_and_qwerty_otherwise() {
    assert_eq!(
        KeyboardLayout::from_locale(Some("fr")),
        KeyboardLayout::Azerty
    );
    assert_eq!(
        KeyboardLayout::from_locale(Some("fr-FR")),
        KeyboardLayout::Azerty
    );
    assert_eq!(
        KeyboardLayout::from_locale(Some("FR-ca")),
        KeyboardLayout::Azerty
    );
    assert_eq!(
        KeyboardLayout::from_locale(Some("en-US")),
        KeyboardLayout::Qwerty
    );
    assert_eq!(
        KeyboardLayout::from_locale(Some("de-DE")),
        KeyboardLayout::Qwerty
    );
    assert_eq!(KeyboardLayout::from_locale(None), KeyboardLayout::Qwerty);

    // Characters whose adjacent keys differ distinctly between AZERTY and QWERTY,
    // checked against independent physical keyboard neighbour sets.
    let probe = "aaaaaaaaaaammmmmmmmmmmzzzzzzzzzzzqqqqqqqqqqqwwwwwwwwwww";
    let expected_azerty = |ch: char| match ch {
        'a' => "zq",
        'm' => "lp",
        'z' => "aeqs",
        'q' => "aswz",
        'w' => "qxs",
        other => panic!("unexpected probe char {other:?}"),
    };
    let expected_qwerty = |ch: char| match ch {
        'a' => "qwsz",
        'm' => "njk",
        'z' => "asx",
        'q' => "wa",
        'w' => "qase",
        other => panic!("unexpected probe char {other:?}"),
    };
    let mut azerty_slips = Vec::new();
    let mut qwerty_slips = Vec::new();
    for seed in 0..30 {
        let az_style = InputStyle {
            keyboard: KeyboardLayout::Azerty,
            ..InputStyle::default()
        };
        let az = HumanInput::with_style(Entropy::seeded(seed), shapes(false), az_style)
            .typing(probe, Duration::from_secs(60));
        assert_eq!(replay(&az), probe);
        for trio in az.windows(3) {
            if matches!(trio[1].kind, KeyKind::Backspace)
                && let (KeyKind::Character(wrong), KeyKind::Character(intended)) =
                    (trio[0].kind, trio[2].kind)
            {
                let allowed = expected_azerty(intended);
                assert!(
                    allowed.contains(wrong),
                    "AZERTY slip {wrong:?} not in {allowed:?} for {intended:?}"
                );
                azerty_slips.push((intended, wrong));
            }
        }
        let qw = default_input(seed, false).typing(probe, Duration::from_secs(60));
        assert_eq!(replay(&qw), probe);
        for trio in qw.windows(3) {
            if matches!(trio[1].kind, KeyKind::Backspace)
                && let (KeyKind::Character(wrong), KeyKind::Character(intended)) =
                    (trio[0].kind, trio[2].kind)
            {
                let allowed = expected_qwerty(intended);
                assert!(
                    allowed.contains(wrong),
                    "QWERTY slip {wrong:?} not in {allowed:?} for {intended:?}"
                );
                qwerty_slips.push((intended, wrong));
            }
        }
    }
    assert!(azerty_slips.len() > 20 && qwerty_slips.len() > 20);
    // On AZERTY, 'm' only slips to 'l' or 'p' (never 'n', 'j', 'k').
    assert!(
        azerty_slips
            .iter()
            .filter(|(intended, _)| *intended == 'm')
            .all(|(_, wrong)| matches!(wrong, 'l' | 'p'))
    );
    // On QWERTY, 'm' only slips to 'n', 'j', or 'k' (never 'l' or 'p').
    assert!(
        qwerty_slips
            .iter()
            .filter(|(intended, _)| *intended == 'm')
            .all(|(_, wrong)| matches!(wrong, 'n' | 'j' | 'k'))
    );
}

/// Press-and-hold tremors follow a positively correlated Ornstein–Uhlenbeck
/// walk bounded inside `TREMOR_RADIUS`, updating `at()` to the final tremor
/// coordinate rather than snapping back to `target`.
#[test]
fn press_and_hold_tremor_is_ou_correlated_and_updates_tracked_pointer() {
    let target = Point { x: 420.0, y: 310.0 };
    let mut pairs_x = Vec::new();
    let mut saw_shifted_release = false;
    for seed in 0..30 {
        let mut input = default_input(seed, false);
        let plan = input.press_and_hold(
            target,
            Duration::from_secs(4),
            VIEWPORT,
            Duration::from_secs(6),
        );
        assert!(plan.hold_moves.len() >= 10, "seed {seed}");
        for step in &plan.hold_moves {
            assert!(step.to.distance(target) <= TREMOR_RADIUS + 1e-9);
        }
        let last = plan.hold_moves.last().unwrap().to;
        assert_eq!(input.at(), Some(last));
        if last != target {
            saw_shifted_release = true;
        }
        for pair in plan.hold_moves.windows(2) {
            pairs_x.push((pair[0].to.x - target.x, pair[1].to.x - target.x));
        }
    }
    assert!(saw_shifted_release);
    let n = f64::from(u32::try_from(pairs_x.len()).unwrap());
    let mean_a = pairs_x.iter().map(|(a, _)| *a).sum::<f64>() / n;
    let mean_b = pairs_x.iter().map(|(_, b)| *b).sum::<f64>() / n;
    let cov = pairs_x
        .iter()
        .map(|(a, b)| (a - mean_a) * (b - mean_b))
        .sum::<f64>()
        / n;
    let var_a = pairs_x
        .iter()
        .map(|(a, _)| (a - mean_a).powi(2))
        .sum::<f64>()
        / n;
    let var_b = pairs_x
        .iter()
        .map(|(_, b)| (b - mean_b).powi(2))
        .sum::<f64>()
        / n;
    let corr = cov / (var_a * var_b).sqrt();
    assert!(
        corr > 0.25,
        "expected positive lag-1 OU autocorrelation, got {corr:.3}"
    );
}

/// Press-and-hold tremors near the right and bottom 1 px viewport edges stay
/// inside both `[0, width) × [0, height)` and `TREMOR_RADIUS` around `target`,
/// even where `Viewport::clamp` pulls points inward along a clamped axis.
///
/// Covers: `story:8-42`
#[rstest]
#[case::right_edge(
    4_170_671_347_749_085_156,
    false,
    Point { x: 1_279.887_050_048_112_8, y: 449.266_465_836_817_7 },
    1_482,
    1_482,
)]
#[case::bottom_edge(
    16_365_001_523_895_217_591,
    true,
    Point { x: 0.0, y: 719.585_918_575_652_5 },
    1_214,
    1_214,
)]
#[case::bottom_right_corner(
    7,
    false,
    Point { x: 1279.99, y: 719.99 },
    2_000,
    3_000,
)]
fn press_and_hold_near_viewport_edge_stays_within_tremor_radius(
    #[case] seed: u64,
    #[case] recorded: bool,
    #[case] target: Point,
    #[case] hold_ms: u64,
    #[case] budget_ms: u64,
) {
    let hold = Duration::from_millis(hold_ms);
    let budget = Duration::from_millis(budget_ms);
    for offset in 0_u64..16 {
        let current_seed = seed.wrapping_add(offset);
        let mut input = default_input(current_seed, recorded);
        let plan = input.press_and_hold(target, hold, VIEWPORT, budget);
        assert!(
            !plan.hold_moves.is_empty(),
            "seed {current_seed} target {target:?}: expected tremor moves"
        );
        for step in &plan.hold_moves {
            assert!(
                (0.0..VIEWPORT.width).contains(&step.to.x)
                    && (0.0..VIEWPORT.height).contains(&step.to.y),
                "seed {current_seed} target {target:?}: step {:?} outside viewport",
                step.to
            );
            let dist = step.to.distance(target);
            assert!(
                dist <= TREMOR_RADIUS + 1e-9,
                "seed {current_seed} target {target:?}: step {:?} distance {dist} > {TREMOR_RADIUS}",
                step.to
            );
        }
        assert_eq!(input.at(), plan.hold_moves.last().map(|step| step.to));
    }
}

/// Human-like scrolling anchors near the tracked pointer coordinate rather
/// than the fixed viewport center, and emits inertial deceleration curves for
/// macOS trackpad Identity profiles.
#[test]
fn wheel_scroll_anchors_near_pointer_and_decelerates_on_trackpad() {
    let tracked = Point { x: 240.0, y: 180.0 };
    let style = InputStyle {
        scroll: ScrollStyle::TrackpadInertial,
        ..InputStyle::default()
    };
    let mut input = HumanInput::with_style(Entropy::seeded(17), shapes(false), style);
    input.click_plan(tracked, VIEWPORT, Duration::from_secs(2));
    let plan = input.wheel_plan((0.0, 900.0), VIEWPORT, Duration::from_secs(2));

    assert!(
        plan.anchor.distance(tracked) <= 10.0,
        "expected anchor near tracked pointer {tracked:?}, got {:?}",
        plan.anchor
    );
    assert!(plan.notches.len() >= 10 && plan.notches.len() <= EVENTS_PER_GESTURE);
    let first_three: f64 = plan.notches[..3].iter().map(|n| n.delta.1).sum();
    let last_three: f64 = plan.notches[plan.notches.len() - 3..]
        .iter()
        .map(|n| n.delta.1)
        .sum();
    assert!(
        first_three > last_three * 3.0,
        "expected inertial deceleration: first_three={first_three:.2}, last_three={last_three:.2}"
    );

    // Without a prior pointer move, anchor initializes to an interior point
    // off exact viewport center and updates `at()`.
    let mut fresh = default_input(29, false);
    let fresh_plan = fresh.wheel_plan((0.0, 400.0), VIEWPORT, Duration::from_secs(2));
    assert_ne!(fresh_plan.anchor, Point { x: 640.0, y: 360.0 });
    assert_eq!(fresh.at(), Some(fresh_plan.anchor));
}

/// Offline ghost-cursor fallback paths apply minimum-jerk easing with
/// non-uniform step durations that accelerate through mid-flight and
/// decelerate smoothly onto the target.
#[test]
fn ghost_cursor_fallback_uses_minimum_jerk_easing_and_non_uniform_timing() {
    let from = Point { x: 120.0, y: 440.0 };
    let to = Point { x: 420.0, y: 220.0 }; // 372 px (<= 500 px): single curve without overshoot
    let mut input = default_input(13, false);
    input.click_plan(from, VIEWPORT, Duration::from_secs(2));
    let moves = input
        .click_plan(to, VIEWPORT, Duration::from_secs(2))
        .approach;

    assert!(moves.len() >= 10 && moves.len() <= EVENTS_PER_GESTURE);
    assert_eq!(moves.last().unwrap().to, to);
    let min_after = moves.iter().map(|m| m.after).min().unwrap();
    let max_after = moves.iter().map(|m| m.after).max().unwrap();
    assert!(
        max_after > min_after,
        "expected non-uniform step durations, got min={min_after:?} max={max_after:?}"
    );
    // Compute instantaneous speed (px/s) across steps; peak speed in the middle
    // half must exceed both initial acceleration and final deceleration speeds.
    let mut speeds = Vec::with_capacity(moves.len());
    let mut prev = from;
    for step in &moves {
        let dt = step.after.as_secs_f64().max(1e-6);
        speeds.push(prev.distance(step.to) / dt);
        prev = step.to;
    }
    let quarter = (speeds.len() / 4).max(1);
    let quarter_f = f64::from(u32::try_from(quarter).unwrap());
    let start_avg = speeds[..quarter].iter().sum::<f64>() / quarter_f;
    let mid_slice = &speeds[quarter..speeds.len() - quarter];
    let mid_avg =
        mid_slice.iter().sum::<f64>() / f64::from(u32::try_from(mid_slice.len()).unwrap());
    let end_avg = speeds[speeds.len() - quarter..].iter().sum::<f64>() / quarter_f;
    assert!(
        mid_avg > start_avg * 1.4 && mid_avg > end_avg * 1.4,
        "expected bell-shaped minimum-jerk speed profile: start={start_avg:.1} mid={mid_avg:.1} end={end_avg:.1}"
    );
}

/// Android mobile stealth Identity profiles emit bounded, varied touch contact
/// geometry (`radiusX`, `radiusY`, `force`); desktop Identity profiles emit
/// `None`.
#[test]
fn mobile_touch_contact_geometry_is_bounded_and_varied_for_android_only() {
    let mut desktop = default_input(7, false);
    assert_eq!(desktop.touch_contact(), None);

    let android = InputStyle {
        mobile_touch: true,
        ..InputStyle::default()
    };
    let mut mobile = HumanInput::with_style(Entropy::seeded(7), shapes(false), android);
    let first = mobile
        .touch_contact()
        .expect("Android mobile touch contact");
    let second = mobile
        .touch_contact()
        .expect("Android mobile touch contact");
    assert_ne!(first, second, "consecutive touch contacts should vary");
    for contact in [first, second] {
        assert!((8.0..=18.0).contains(&contact.radius_x), "{contact:?}");
        assert!((9.0..=20.0).contains(&contact.radius_y), "{contact:?}");
        assert!((0.25..=0.85).contains(&contact.force), "{contact:?}");
    }
    // Determinism per seed.
    let again = HumanInput::with_style(Entropy::seeded(7), shapes(false), android)
        .touch_contact()
        .unwrap();
    assert_eq!(first, again);
}

/// Under `strict_replay`, Cursory mouse-movement recordings force `Fetching`
/// offline so an absent cache entry falls back cleanly to ghost-cursor with
/// zero network download of `CURSORY_URL` (#4868).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives LiveRun's in-memory engine"
)]
#[tokio::test]
async fn cursory_recordings_load_forces_offline_under_strict_replay() {
    use goodfetch_engine::home::Home;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_test_support::TestEnv;

    use crate::live_run::LiveRun;

    let env = TestEnv::new();
    let (live, served) = LiveRun::start_strict_replay(&env).await;
    assert!(live.run.identity.is_strict_replay());

    let home = Home::new(env.home().to_path_buf());
    let pinned_by = PinnedBy {
        product: Product::Collie,
        product_version: goodfetch_protocol::connection::ProductVersion::parse(env!(
            "CARGO_PKG_VERSION"
        ))
        .unwrap(),
    };
    let loaded = tokio::select! {
        loaded = super::recordings::load(&home, &live.run.identity, &pinned_by) => loaded,
        () = served => panic!("engine exited early"),
    };
    assert!(
        loaded.is_none(),
        "empty cache under strict_replay must return None offline without downloading CURSORY_URL"
    );
}

/// Across 10,000 seeds and every move orientation (diagonal, horizontal,
/// vertical, short first-start, and long overshoot), `ghost_cursor::path`
/// never collapses into a near-straight line while preserving natural bow
/// variation on both sides of the move.
#[rstest]
#[case::repro_diagonal(Point { x: 302.0, y: 607.0 }, Point { x: 442.0, y: 288.0 })]
#[case::horizontal_ltr(Point { x: 120.0, y: 360.0 }, Point { x: 520.0, y: 360.0 })]
#[case::horizontal_rtl(Point { x: 520.0, y: 360.0 }, Point { x: 120.0, y: 360.0 })]
#[case::vertical_down(Point { x: 400.0, y: 120.0 }, Point { x: 400.0, y: 520.0 })]
#[case::vertical_up(Point { x: 400.0, y: 520.0 }, Point { x: 400.0, y: 120.0 })]
#[case::short_first_start(Point { x: 300.0, y: 300.0 }, Point { x: 450.0, y: 300.0 })]
#[case::overshoot_diagonal(Point { x: 100.0, y: 600.0 }, Point { x: 900.0, y: 200.0 })]
fn ghost_cursor_long_moves_never_collapse_into_a_straight_line(
    #[case] from: Point,
    #[case] to: Point,
) {
    let mut min_bow = f64::INFINITY;
    let mut max_bow = 0.0_f64;
    let mut saw_positive_side = false;
    let mut saw_negative_side = false;

    for seed in 0..10_000_u64 {
        let mut entropy = Entropy::seeded(seed);
        let moves = super::ghost_cursor::path(&mut entropy, from, to);
        assert!(
            moves.len() >= 3,
            "seed {seed}: too few moves ({})",
            moves.len()
        );
        assert_eq!(moves[moves.len() - 1].to, to, "seed {seed}");

        let points: Vec<Point> = moves.iter().map(|step| step.to).collect();
        assert!(
            points
                .iter()
                .all(|point| point.x.is_finite() && point.y.is_finite()),
            "seed {seed}: non-finite coordinates in path from {from:?} to {to:?}"
        );
        let full_bow = bow(from, &points);
        let observed_bow = bow(points[0], &points);
        let rounded_points: Vec<Point> = points
            .iter()
            .map(|point| Point {
                x: point.x.round(),
                y: point.y.round(),
            })
            .collect();
        let rounded_observed_bow = bow(rounded_points[0], &rounded_points);
        assert!(
            full_bow > 3.0 && observed_bow > 3.0 && rounded_observed_bow > 3.0,
            "seed {seed}: near-straight path from {from:?} to {to:?}: full_bow={full_bow:.2}, observed_bow={observed_bow:.2}, rounded_observed_bow={rounded_observed_bow:.2}"
        );

        let length = from.distance(to);
        let signed = points
            .iter()
            .map(|point| {
                ((to.x - from.x) * (from.y - point.y) - (from.x - point.x) * (to.y - from.y))
                    / length
            })
            .fold(
                0.0_f64,
                |peak, d| {
                    if d.abs() > peak.abs() { d } else { peak }
                },
            );
        if signed > 0.0 {
            saw_positive_side = true;
        } else if signed < 0.0 {
            saw_negative_side = true;
        }

        min_bow = min_bow.min(full_bow);
        max_bow = max_bow.max(full_bow);
    }

    assert!(
        saw_positive_side && saw_negative_side,
        "expected curves on both sides of {from:?} -> {to:?}"
    );
    assert!(
        max_bow > min_bow * 3.0,
        "expected natural bow variation across 10,000 seeds, got min={min_bow:.2} max={max_bow:.2}"
    );
}
