//! Human-like input (ADR 0035): the paths, keystrokes, wheel notches and
//! press-and-hold motions a `stealth` Session's own gestures are sent with
//! when `stealth.human_input` is on. A pointer path is one of the recorded
//! movements from the Browser cache (Boğaziçi and/or Cursory) reshaped by
//! Goodfetch's own step to end exactly on the target ([`Recordings`]), or,
//! when the recordings are not in the Browser cache, a curve of the Rust port
//! of ghost-cursor. Typing, scrolling and press-and-hold use Goodfetch's own
//! model. Every random choice comes from the page's own `Entropy`, so a seed
//! gives one path; a path never changes what a gesture targets or the value
//! the guard checks, and fits the time the guard gives it, with at most
//! [`EVENTS_PER_GESTURE`] moves. Human-like input applies only to the
//! engine's own actions; a library attached to a Lent page keeps its own
//! input (ADR 0089).

mod bogazici;
#[cfg(test)]
mod bogazici_cache_tests;
#[cfg(test)]
mod bogazici_tests;
mod ghost_cursor;
mod recordings;
#[cfg(test)]
mod tests;
mod typing;

use std::sync::Arc;
use std::time::Duration;

use crate::sync::AsyncMutex as Mutex;
use goodfetch_engine::browser_cache::HeldArtifact;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::Home;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::run::RunWarning;
use goodfetch_protocol::run::warning::HUMAN_INPUT_FALLBACK;
use serde_json::json;

use crate::browser_run::BrowserRun;
use crate::trace;

pub(crate) use self::recordings::Recordings;
pub use self::recordings::{
    BOGAZICI_NAME, CURSORY_NAME, bogazici_pin, cursory_pin, fuzz_bogazici_csv,
};
pub(crate) use self::typing::{KeyKind, Keystroke, scale_keystrokes};

/// The Provenance action of a `stealth` Session's human-like input choice.
const HUMAN_INPUT_ACTION: &str = "human_input";

/// The Provenance scope stating human-like input applies only to the
/// engine's own actions, never to a library attached to a Lent page
/// (ADR 0089).
pub(crate) const ENGINE_ACTIONS_ONLY: &str = "engine_actions_only";

/// The most input events one gesture's path, scroll or press-and-hold sends:
/// the bound of human-like input's own action kind on `C3.commands` (ADR
/// 0140, #1018's Shared paths decision), until B2's first measure of it
/// sets the figure.
pub(crate) const EVENTS_PER_GESTURE: usize = 100;

/// How far a page's first path starts from its target, in CSS pixels: the
/// pointer was somewhere on the page before the first gesture.
const FIRST_START: (f64, f64) = (150.0, 450.0);

/// The pixels one wheel notch scrolls, as a mouse's does.
const NOTCH: f64 = 100.0;

/// The pause between two discrete mouse-wheel notches inside a burst, in ms
/// (log-normal median 50 ms, σ = 0.28, clamped 22–105 ms).
const WHEEL_INTRA_BURST_MEDIAN_MS: f64 = 50.0;
const WHEEL_INTRA_BURST_SIGMA: f64 = 0.28;
const WHEEL_INTRA_BURST_BOUNDS_MS: (f64, f64) = (22.0, 105.0);

/// Pause between discrete mouse-wheel bursts (log-normal median 155 ms,
/// σ = 0.25, clamped 100–240 ms).
const WHEEL_INTER_BURST_MEDIAN_MS: f64 = 155.0;
const WHEEL_INTER_BURST_SIGMA: f64 = 0.25;
const WHEEL_INTER_BURST_BOUNDS_MS: (f64, f64) = (100.0, 240.0);

/// Approximate pixel step size for trackpad inertial scroll event density.
const TRACKPAD_SLICE_PX: f64 = 35.0;

/// Exponential decay constant range for macOS/trackpad inertial deceleration.
const TRACKPAD_DECAY: (f64, f64) = (2.2, 3.2);

/// Maximum deterministic jitter (in CSS pixels) around the tracked pointer
/// coordinate when anchoring wheel scroll events.
const SCROLL_ANCHOR_JITTER_PX: f64 = 6.0;

/// How long between two subtle hand tremors while holding a button down,
/// in milliseconds.
const TREMOR_INTERVAL: (f64, f64) = (80.0, 180.0);

/// How far a hand tremor drifts from the press point, in CSS pixels.
const TREMOR_RADIUS: f64 = 1.5;

/// Ornstein–Uhlenbeck mean-reversion rate (1/s) and stationary standard
/// deviation (CSS px) for correlated press-and-hold micro-tremor.
const TREMOR_OU_THETA: f64 = 3.0;
const TREMOR_OU_SIGMA_EQ: f64 = 0.65;

/// Android mobile fingertip contact geometry bounds: CSS pixel radii and
/// normalized pressure force on native CDP `Input.dispatchTouchEvent`.
const TOUCH_RADIUS_X_MEDIAN_PX: f64 = 12.5;
const TOUCH_RADIUS_X_SIGMA: f64 = 0.16;
const TOUCH_RADIUS_X_BOUNDS_PX: (f64, f64) = (8.0, 18.0);
const TOUCH_RADIUS_Y_ASPECT: (f64, f64) = (0.98, 1.24);
const TOUCH_RADIUS_Y_BOUNDS_PX: (f64, f64) = (9.0, 20.0);
const TOUCH_FORCE_MEAN: f64 = 0.55;
const TOUCH_FORCE_SIGMA: f64 = 0.14;
const TOUCH_FORCE_BOUNDS: (f64, f64) = (0.25, 0.85);

/// How many approach moves a press-and-hold reserves out of
/// [`EVENTS_PER_GESTURE`] so tremor moves still fit under the bound.
const HOLD_APPROACH_CAP: usize = 60;

/// How many truncated 2D Gaussian click offset candidates are passed to
/// `check.js` per human-like pointer check so a single isolated-world round
/// trip can pick the first hit-tested point inside the element's inner safe
/// band before falling back to the geometric center.
pub(crate) const CLICK_OFFSET_CANDIDATES: usize = 5;

/// Half-width of the inner safe band (`±30%` = inner 60% of the element's
/// bounding box, within the 50%–65% safe band).
const CLICK_OFFSET_HALF_BAND: f64 = 0.30;

/// Standard deviation of the normalized truncated 2D Gaussian click offset
/// (`2.5σ = 0.30`, giving natural central clustering inside the inner 60% band).
const CLICK_OFFSET_SIGMA: f64 = 0.12;

/// Hover-settle pause before pressing the pointer button: log-normal median
/// (70 ms, σ = 0.35), clamped to 35–140 ms.
const HOVER_SETTLE_MEDIAN_MS: f64 = 70.0;
const HOVER_SETTLE_SIGMA: f64 = 0.35;
const HOVER_SETTLE_BOUNDS_MS: (f64, f64) = (35.0, 140.0);

/// Mechanical button-hold dwell between `mousePressed` and `mouseReleased`:
/// log-normal median (85 ms, σ = 0.25), clamped to 55–135 ms.
const PRESS_DWELL_MEDIAN_MS: f64 = 85.0;
const PRESS_DWELL_SIGMA: f64 = 0.25;
const PRESS_DWELL_BOUNDS_MS: (f64, f64) = (55.0, 135.0);

/// A point of the page's viewport, in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Point {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

impl Point {
    fn distance(self, to: Self) -> f64 {
        (to.x - self.x).hypot(to.y - self.y)
    }
}

/// The page's viewport, which every point of a path stays in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Viewport {
    pub(crate) width: f64,
    pub(crate) height: f64,
}

impl Viewport {
    fn clamp(self, point: Point) -> Point {
        let max_x = if self.width.is_finite() {
            (self.width - 1.0).max(0.0)
        } else {
            0.0
        };
        let max_y = if self.height.is_finite() {
            (self.height - 1.0).max(0.0)
        } else {
            0.0
        };
        Point {
            x: if point.x.is_nan() {
                0.0
            } else {
                point.x.clamp(0.0, max_x)
            },
            y: if point.y.is_nan() {
                0.0
            } else {
                point.y.clamp(0.0, max_y)
            },
        }
    }
}

/// One move of a path: where the pointer goes, once `after` has passed
/// since the move before it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Move {
    pub(crate) to: Point,
    pub(crate) after: Duration,
}

/// Keyboard layout driving static compile-time neighbouring-key slip tables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum KeyboardLayout {
    #[default]
    Qwerty,
    Azerty,
}

impl KeyboardLayout {
    /// Selects AZERTY for French BCP 47 locales (`fr` or `fr-*`,
    /// case-insensitive), defaulting to QWERTY otherwise.
    pub(crate) fn from_locale(locale: Option<&str>) -> Self {
        match locale {
            Some(tag)
                if tag.eq_ignore_ascii_case("fr")
                    || tag.get(..3).is_some_and(|prefix| {
                        prefix.eq_ignore_ascii_case("fr-") || prefix.eq_ignore_ascii_case("fr_")
                    }) =>
            {
                Self::Azerty
            }
            _ => Self::Qwerty,
        }
    }
}

/// Wheel scrolling physics matching the Session's Identity profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ScrollStyle {
    /// Discrete mouse-wheel bursts with varied notch weights and pauses.
    #[default]
    MouseWheel,
    /// Inertial deceleration curve matching macOS trackpad Identity profiles.
    TrackpadInertial,
}

/// Per-Session input style attributes derived from the Session's Identity
/// profile and read by [`HumanInput`]. Optional ambient non-target drift
/// remains off by default so per-action command counts stay deterministic and
/// bounded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct InputStyle {
    pub(crate) keyboard: KeyboardLayout,
    pub(crate) scroll: ScrollStyle,
    pub(crate) mobile_touch: bool,
}

/// Bounded fingertip contact geometry attached to native CDP touch events on
/// Android mobile stealth Identity profiles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TouchContact {
    pub(crate) radius_x: f64,
    pub(crate) radius_y: f64,
    pub(crate) force: f64,
}

/// One notch of a scroll: the wheel's delta, once `after` has passed since
/// the notch before it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Notch {
    pub(crate) delta: (f64, f64),
    pub(crate) after: Duration,
}

/// A cursor-anchored human-like wheel scroll plan: the viewport anchor near
/// the tracked pointer position and the sequence of wheel notches.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ScrollPlan {
    pub(crate) anchor: Point,
    pub(crate) notches: Vec<Notch>,
}

/// One press-and-hold gesture: approach moves onto the target, subtle
/// micro-tremor moves while the button stays down, and the remaining wait
/// before release. Total moves (`approach.len() + hold_moves.len()`) stay
/// within [`EVENTS_PER_GESTURE`] and total duration within `budget`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HoldPlan {
    pub(crate) approach: Vec<Move>,
    pub(crate) hold_moves: Vec<Move>,
    pub(crate) release_after: Duration,
}

/// One human-like click gesture: approach moves onto the target, a brief
/// hover-settle pause before pressing, and a mechanical button-hold dwell
/// before releasing. Approach moves stay within [`EVENTS_PER_GESTURE`] and
/// total duration within `budget`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClickPlan {
    pub(crate) approach: Vec<Move>,
    pub(crate) hover_settle: Duration,
    pub(crate) press_dwell: Duration,
}

/// Where a Run's pointer paths take their shapes from.
#[derive(Debug)]
pub(crate) enum Shapes {
    /// Recorded movements (Boğaziçi, Cursory, or both), from the Browser cache.
    Recorded(Recordings),
    /// The ghost-cursor port, when the recordings are not there.
    GhostCursor,
}

impl Shapes {
    /// The source name recorded in Provenance.
    pub(crate) const fn source_name(&self) -> &'static str {
        match self {
            Self::Recorded(recordings) => recordings.source().as_str(),
            Self::GhostCursor => "ghost_cursor",
        }
    }

    /// Whether these shapes fell back to the ghost-cursor port.
    pub(crate) const fn is_fallback(&self) -> bool {
        matches!(self, Self::GhostCursor)
    }
}

/// A `stealth` Session's human-like input plan: the shapes its pages share
/// and the Browser cache holds that keep cached recordings on disk while the
/// Session lives.
#[derive(Clone)]
pub(crate) struct Plan {
    shapes: Arc<Shapes>,
    _held: Arc<[HeldArtifact]>,
}

impl Plan {
    /// Opens a human-like input plan for `run`, loading recorded movements
    /// (Boğaziçi and/or Cursory) from the Browser cache under `home` or
    /// falling back to the ghost-cursor port when absent or offline.
    pub(crate) async fn open(home: &Home, run: &RunIdentity, pinned_by: &PinnedBy) -> Self {
        match recordings::load(home, run, pinned_by).await {
            Some(loaded) => Self {
                shapes: Arc::new(Shapes::Recorded(loaded.recordings)),
                _held: loaded.held.into(),
            },
            None => Self {
                shapes: Arc::new(Shapes::GhostCursor),
                _held: Arc::from([]),
            },
        }
    }

    /// Records the Session's human-like input choice in Provenance, and
    /// emits `human_input_fallback` in the Run report when recorded mouse
    /// movements were absent and the ghost-cursor port is used.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may lose the Provenance or warning write not yet
    /// completed.
    pub(crate) async fn chosen(&self, run: &BrowserRun, session: &SessionId) {
        trace::provenance(
            &run.trace,
            json!({
                "action": HUMAN_INPUT_ACTION,
                "session_id": session,
                "source": self.shapes.source_name(),
                "fell_back": self.shapes.is_fallback(),
                "scope": ENGINE_ACTIONS_ONLY,
            }),
        )
        .await;
        if self.shapes.is_fallback() {
            let warning = RunWarning {
                code: HUMAN_INPUT_FALLBACK.to_owned(),
                message: "Mouse-movement recordings were not in the Browser cache: human-like input fell back to the ghost-cursor port.".to_owned(),
                sessions: vec![session.0.clone()],
                folder: None,
                path: None,
                details: None,
            };
            if let Err(error) = run.warnings.warn(warning).await {
                tracing::warn!(%error, "the warning of a Session's human-like input fallback was not kept");
            }
        }
    }

    /// Creates a page's human-like input handle seeded by `entropy`,
    /// sharing this Session's shapes and input `style`.
    pub(crate) fn for_page(&self, entropy: Entropy, style: InputStyle) -> PageHumanInput {
        PageHumanInput::with_style(entropy, Arc::clone(&self.shapes), style)
    }
}

/// Shared handle to one page's [`HumanInput`], locked only long enough to
/// compute pure movement/typing/scroll plans, never across an `.await`.
#[derive(Clone, Debug)]
pub(crate) struct PageHumanInput(Arc<Mutex<HumanInput>>);

impl PageHumanInput {
    pub(crate) fn with_style(entropy: Entropy, shapes: Arc<Shapes>, style: InputStyle) -> Self {
        Self(Arc::new(Mutex::new(HumanInput::with_style(
            entropy, shapes, style,
        ))))
    }

    pub(crate) async fn click_offsets(&self) -> [[f64; 2]; CLICK_OFFSET_CANDIDATES] {
        self.0.lock().await.click_offsets()
    }

    pub(crate) async fn click_plan(
        &self,
        to: Point,
        viewport: Viewport,
        budget: Duration,
    ) -> ClickPlan {
        self.0.lock().await.click_plan(to, viewport, budget)
    }

    pub(crate) async fn wheel_plan(
        &self,
        delta: (f64, f64),
        viewport: Viewport,
        budget: Duration,
    ) -> ScrollPlan {
        self.0.lock().await.wheel_plan(delta, viewport, budget)
    }

    pub(crate) async fn typing(&self, text: &str, budget: Duration) -> Vec<Keystroke> {
        self.0.lock().await.typing(text, budget)
    }

    pub(crate) async fn touch_contact(&self) -> Option<TouchContact> {
        self.0.lock().await.touch_contact()
    }

    pub(crate) async fn press_and_hold(
        &self,
        to: Point,
        hold: Duration,
        viewport: Viewport,
        budget: Duration,
    ) -> HoldPlan {
        self.0
            .lock()
            .await
            .press_and_hold(to, hold, viewport, budget)
    }
}

/// The human-like input of one page: its entropy, where its paths take
/// their shapes from, its Session input style, and where its pointer is.
#[derive(Debug)]
pub(crate) struct HumanInput {
    entropy: Entropy,
    shapes: Arc<Shapes>,
    style: InputStyle,
    at: Option<Point>,
}

impl HumanInput {
    pub(crate) fn with_style(entropy: Entropy, shapes: Arc<Shapes>, style: InputStyle) -> Self {
        Self {
            entropy,
            shapes,
            style,
            at: None,
        }
    }

    /// Deterministic batch of normalized truncated 2D Gaussian click offset
    /// candidates inside the inner 60% safe band (`[-0.30, 0.30]` of element
    /// width/height), passed to `check.js` so hit-testing runs in the existing
    /// single guard check round trip.
    pub(crate) fn click_offsets(&mut self) -> [[f64; 2]; CLICK_OFFSET_CANDIDATES] {
        std::array::from_fn(|_| {
            let mut dx = truncated_normal(
                &mut self.entropy,
                CLICK_OFFSET_SIGMA,
                CLICK_OFFSET_HALF_BAND,
            );
            let dy = truncated_normal(
                &mut self.entropy,
                CLICK_OFFSET_SIGMA,
                CLICK_OFFSET_HALF_BAND,
            );
            // Avoid exact geometric center `(0.0, 0.0)`.
            if dx.abs() <= f64::EPSILON && dy.abs() <= f64::EPSILON {
                dx = CLICK_OFFSET_SIGMA * 0.25;
            }
            [dx, dy]
        })
    }

    /// Plans a human-like click onto `to` within `viewport`: approach moves,
    /// log-normal hover-settle pause before pressing, and log-normal button
    /// dwell before releasing, all scaled to fit `budget`.
    pub(crate) fn click_plan(
        &mut self,
        to: Point,
        viewport: Viewport,
        budget: Duration,
    ) -> ClickPlan {
        let mut hover_settle = log_normal_clamped(
            &mut self.entropy,
            HOVER_SETTLE_MEDIAN_MS,
            HOVER_SETTLE_SIGMA,
            HOVER_SETTLE_BOUNDS_MS,
        );
        let mut press_dwell = log_normal_clamped(
            &mut self.entropy,
            PRESS_DWELL_MEDIAN_MS,
            PRESS_DWELL_SIGMA,
            PRESS_DWELL_BOUNDS_MS,
        );
        // Compute natural unscaled approach timing, then scale approach +
        // hover_settle + press_dwell together if they exceed `budget`.
        let mut approach = self.path_to_capped(to, viewport, Duration::MAX, EVENTS_PER_GESTURE);
        let approach_ns: u128 = approach.iter().map(|step| step.after.as_nanos()).sum();
        let total_ns = approach_ns
            .saturating_add(hover_settle.as_nanos())
            .saturating_add(press_dwell.as_nanos());
        let budget_ns = budget.as_nanos();
        if total_ns > budget_ns && total_ns > 0 {
            for step in &mut approach {
                let scaled = step.after.as_nanos().saturating_mul(budget_ns) / total_ns;
                step.after = Duration::from_nanos(u64::try_from(scaled).unwrap_or(u64::MAX));
            }
            hover_settle = Duration::from_nanos(
                u64::try_from(hover_settle.as_nanos().saturating_mul(budget_ns) / total_ns)
                    .unwrap_or(u64::MAX),
            );
            press_dwell = Duration::from_nanos(
                u64::try_from(press_dwell.as_nanos().saturating_mul(budget_ns) / total_ns)
                    .unwrap_or(u64::MAX),
            );
        }
        ClickPlan {
            approach,
            hover_settle,
            press_dwell,
        }
    }

    fn path_to_capped(
        &mut self,
        to: Point,
        viewport: Viewport,
        budget: Duration,
        cap: usize,
    ) -> Vec<Move> {
        let from = self.at.unwrap_or_else(|| self.first_start(to, viewport));
        let moves = if from.distance(to) < 2.0 {
            vec![Move {
                to,
                after: Duration::ZERO,
            }]
        } else {
            match &*self.shapes {
                Shapes::Recorded(recordings) => recordings.path(&mut self.entropy, from, to),
                Shapes::GhostCursor => ghost_cursor::path(&mut self.entropy, from, to),
            }
        };
        self.at = Some(to);
        fitted(moves, to, viewport, budget, cap)
    }

    /// Plans cursor-anchored wheel notches that scroll the page by `delta`,
    /// emitting inertial deceleration curves for macOS trackpad Identity
    /// profiles or varied burst cadence for discrete mouse wheels, within
    /// [`EVENTS_PER_GESTURE`] and `budget`.
    pub(crate) fn wheel_plan(
        &mut self,
        delta: (f64, f64),
        viewport: Viewport,
        budget: Duration,
    ) -> ScrollPlan {
        let anchor = self.scroll_anchor(viewport);
        let longest = delta.0.abs().max(delta.1.abs());
        let mut notches = match self.style.scroll {
            ScrollStyle::TrackpadInertial => self.trackpad_notches(delta, longest),
            ScrollStyle::MouseWheel => self.mouse_wheel_notches(delta, longest),
        };
        scale_delays(&mut notches, |notch| &mut notch.after, budget);
        ScrollPlan { anchor, notches }
    }

    fn scroll_anchor(&mut self, viewport: Viewport) -> Point {
        if let Some(pos) = self.at {
            let dx = between(
                &mut self.entropy,
                (-SCROLL_ANCHOR_JITTER_PX, SCROLL_ANCHOR_JITTER_PX),
            );
            let dy = between(
                &mut self.entropy,
                (-SCROLL_ANCHOR_JITTER_PX, SCROLL_ANCHOR_JITTER_PX),
            );
            viewport.clamp(Point {
                x: pos.x + dx,
                y: pos.y + dy,
            })
        } else {
            let mut x = between(
                &mut self.entropy,
                (viewport.width * 0.25, viewport.width * 0.75),
            );
            let y = between(
                &mut self.entropy,
                (viewport.height * 0.25, viewport.height * 0.75),
            );
            let center_x = viewport.width / 2.0;
            let center_y = viewport.height / 2.0;
            if (x - center_x).abs() < 1.0 && (y - center_y).abs() < 1.0 {
                x += 12.0;
            }
            let anchor = viewport.clamp(Point { x, y });
            self.at = Some(anchor);
            anchor
        }
    }

    fn trackpad_notches(&mut self, delta: (f64, f64), longest: f64) -> Vec<Notch> {
        let min_slices = if longest >= TRACKPAD_SLICE_PX { 4 } else { 1 };
        let count = whole((longest / TRACKPAD_SLICE_PX).ceil()).clamp(min_slices, bound());
        let n = usize::try_from(count).expect("invariant: notch count fits usize");
        if n == 1 {
            return vec![Notch {
                delta,
                after: millis(between(&mut self.entropy, (8.0, 18.0))),
            }];
        }
        let decay = between(&mut self.entropy, TRACKPAD_DECAY);
        let denom = f64::from(count - 1);
        let mut weights = Vec::with_capacity(n);
        let mut sum = 0.0;
        for index in 0..count {
            let progress = f64::from(index) / denom;
            let base = (-decay * progress).exp();
            let jitter = between(&mut self.entropy, (0.94, 1.06));
            let weight = base * jitter;
            weights.push((progress, weight));
            sum += weight;
        }
        weights
            .into_iter()
            .map(|(progress, weight)| {
                let fraction = weight / sum;
                // Frame pacing begins near 60–120 Hz (~9–15 ms) and gently
                // lengthens as inertial glide decays (~18–30 ms).
                let frame_ms = (10.0 + 14.0 * progress) * between(&mut self.entropy, (0.85, 1.15));
                Notch {
                    delta: (delta.0 * fraction, delta.1 * fraction),
                    after: millis(frame_ms),
                }
            })
            .collect()
    }

    fn mouse_wheel_notches(&mut self, delta: (f64, f64), longest: f64) -> Vec<Notch> {
        let count = whole((longest / NOTCH).ceil()).clamp(1, bound());
        let n = usize::try_from(count).expect("invariant: notch count fits usize");
        let mut weights = Vec::with_capacity(n);
        let mut sum = 0.0;
        for _ in 0..n {
            let weight = between(&mut self.entropy, (0.75, 1.25));
            weights.push(weight);
            sum += weight;
        }
        let burst_len = 2 + below(&mut self.entropy, 4);
        weights
            .into_iter()
            .enumerate()
            .map(|(index, weight)| {
                let fraction = weight / sum;
                let after = if index > 0 && index.is_multiple_of(burst_len) {
                    log_normal_clamped(
                        &mut self.entropy,
                        WHEEL_INTER_BURST_MEDIAN_MS,
                        WHEEL_INTER_BURST_SIGMA,
                        WHEEL_INTER_BURST_BOUNDS_MS,
                    )
                } else {
                    log_normal_clamped(
                        &mut self.entropy,
                        WHEEL_INTRA_BURST_MEDIAN_MS,
                        WHEEL_INTRA_BURST_SIGMA,
                        WHEEL_INTRA_BURST_BOUNDS_MS,
                    )
                };
                Notch {
                    delta: (delta.0 * fraction, delta.1 * fraction),
                    after,
                }
            })
            .collect()
    }

    /// Deterministic bounded fingertip contact geometry for Android mobile
    /// stealth touch events, or `None` on desktop Identity profiles.
    pub(crate) fn touch_contact(&mut self) -> Option<TouchContact> {
        if !self.style.mobile_touch {
            return None;
        }
        let radius_x = (TOUCH_RADIUS_X_MEDIAN_PX
            * (TOUCH_RADIUS_X_SIGMA * standard_normal(&mut self.entropy)).exp())
        .clamp(TOUCH_RADIUS_X_BOUNDS_PX.0, TOUCH_RADIUS_X_BOUNDS_PX.1);
        let aspect = between(&mut self.entropy, TOUCH_RADIUS_Y_ASPECT);
        let radius_y =
            (radius_x * aspect).clamp(TOUCH_RADIUS_Y_BOUNDS_PX.0, TOUCH_RADIUS_Y_BOUNDS_PX.1);
        let force = (TOUCH_FORCE_MEAN + TOUCH_FORCE_SIGMA * standard_normal(&mut self.entropy))
            .clamp(TOUCH_FORCE_BOUNDS.0, TOUCH_FORCE_BOUNDS.1);
        Some(TouchContact {
            radius_x,
            radius_y,
            force,
        })
    }

    /// The keystrokes that type `text` with ex-Gaussian pacing, bounded
    /// digraph overlap, and occasional corrected neighbouring-key slips drawn
    /// from the Session's keyboard layout, their delays adding up to at most
    /// `budget`.
    pub(crate) fn typing(&mut self, text: &str, budget: Duration) -> Vec<Keystroke> {
        typing::plan(&mut self.entropy, text, self.style.keyboard, budget)
    }

    /// A press-and-hold on `to` held for `hold` inside `viewport`, with
    /// correlated Ornstein–Uhlenbeck micro-tremors clamped inside
    /// [`TREMOR_RADIUS`] and `viewport`, updating the tracked pointer position
    /// to the final tremor coordinate so release has no snap-back.
    pub(crate) fn press_and_hold(
        &mut self,
        to: Point,
        hold: Duration,
        viewport: Viewport,
        budget: Duration,
    ) -> HoldPlan {
        let hold_duration = hold.min(budget);
        let approach_budget = budget.saturating_sub(hold_duration);
        let approach = self.path_to_capped(to, viewport, approach_budget, HOLD_APPROACH_CAP);
        let approach_time: Duration = approach.iter().map(|step| step.after).sum();
        let remaining_hold = hold_duration.min(budget.saturating_sub(approach_time));
        let tremor_cap = EVENTS_PER_GESTURE.saturating_sub(approach.len());
        let anchor = viewport.clamp(to);
        let mut hold_moves = Vec::new();
        let mut elapsed = Duration::ZERO;
        let mut offset_x = 0.0_f64;
        let mut offset_y = 0.0_f64;
        while hold_moves.len() < tremor_cap {
            let step = millis(between(&mut self.entropy, TREMOR_INTERVAL));
            if step.is_zero() || elapsed + step >= remaining_hold {
                break;
            }
            elapsed += step;
            let dt = step.as_secs_f64();
            let decay = (-TREMOR_OU_THETA * dt).exp();
            let diffusion = TREMOR_OU_SIGMA_EQ * (1.0 - decay * decay).max(0.0).sqrt();
            offset_x = decay * offset_x + diffusion * standard_normal(&mut self.entropy);
            offset_y = decay * offset_y + diffusion * standard_normal(&mut self.entropy);
            let dist = offset_x.hypot(offset_y);
            if dist > TREMOR_RADIUS {
                let scale = TREMOR_RADIUS / dist;
                offset_x *= scale;
                offset_y *= scale;
            }
            let mut point = viewport.clamp(Point {
                x: to.x + offset_x,
                y: to.y + offset_y,
            });
            if point.distance(to) > TREMOR_RADIUS {
                point = constrain_tremor_point(to, anchor, point, viewport);
            }
            offset_x = point.x - to.x;
            offset_y = point.y - to.y;
            hold_moves.push(Move {
                to: point,
                after: step,
            });
        }
        let release_after = remaining_hold.saturating_sub(elapsed);
        let final_point = hold_moves.last().map_or(to, |step| step.to);
        self.at = Some(final_point);
        HoldPlan {
            approach,
            hold_moves,
            release_after,
        }
    }

    /// Where a page's first path starts: a point of the viewport some way
    /// from `to`, in a random direction.
    fn first_start(&mut self, to: Point, viewport: Viewport) -> Point {
        let angle = unit(&mut self.entropy) * std::f64::consts::TAU;
        let length = between(&mut self.entropy, FIRST_START);
        viewport.clamp(Point {
            x: to.x + angle.cos() * length,
            y: to.y + angle.sin() * length,
        })
    }
}

/// Intersects the in-viewport segment `anchor -> point` (where
/// `anchor = viewport.clamp(to)`) with the disk `B(to, TREMOR_RADIUS)`.
///
/// Because `[0, width - 1] × [0, height - 1]` is convex, every point on the
/// segment remains inside `viewport`, and for every
/// `to ∈ [0, width) × [0, height)` on `>= 1×1` viewports
/// `anchor.distance(to) < √2 < TREMOR_RADIUS`, so the intersection is
/// guaranteed non-empty.
fn constrain_tremor_point(to: Point, anchor: Point, point: Point, viewport: Viewport) -> Point {
    let ax = anchor.x - to.x;
    let ay = anchor.y - to.y;
    let headroom = TREMOR_RADIUS * TREMOR_RADIUS - (ax * ax + ay * ay);
    if headroom <= 0.0 {
        return anchor;
    }
    let dx = point.x - anchor.x;
    let dy = point.y - anchor.y;
    let a = dx * dx + dy * dy;
    if a <= 0.0 {
        return anchor;
    }
    // `anchor` is the orthogonal projection of `to` onto the viewport box, so
    // `(anchor - to) · (point - anchor) >= 0` for any in-viewport `point`.
    let b_half = (ax * dx + ay * dy).max(0.0);
    let t = (headroom / (b_half + (b_half * b_half + a * headroom).sqrt())).clamp(0.0, 1.0);
    viewport.clamp(Point {
        x: anchor.x + t * dx,
        y: anchor.y + t * dy,
    })
}

/// `moves` within `viewport`, thinned to `cap` with the last kept, ending
/// exactly on `to`, their delays scaled down to fit `budget`.
fn fitted(
    mut moves: Vec<Move>,
    to: Point,
    viewport: Viewport,
    budget: Duration,
    cap: usize,
) -> Vec<Move> {
    let cap = cap.max(1);
    if moves.len() > cap {
        let mut kept = Vec::with_capacity(cap);
        let mut pending = Duration::ZERO;
        let count = moves.len();
        for (index, step) in moves.into_iter().enumerate() {
            pending = pending.saturating_add(step.after);
            let slot = (index + 1) * cap / count;
            if slot > kept.len() {
                kept.push(Move {
                    to: step.to,
                    after: pending,
                });
                pending = Duration::ZERO;
            }
        }
        moves = kept;
    }
    for step in &mut moves {
        step.to = viewport.clamp(step.to);
    }
    match moves.last_mut() {
        Some(last) => last.to = to,
        None => moves.push(Move {
            to,
            after: Duration::ZERO,
        }),
    }
    scale_delays(&mut moves, |step| &mut step.after, budget);
    moves
}

/// Scales the delays of `items` down proportionally with integer floor
/// division when their sum exceeds `budget`, so the total never exceeds
/// `budget` even by one nanosecond.
pub(super) fn scale_delays<T>(
    items: &mut [T],
    mut delay: impl FnMut(&mut T) -> &mut Duration,
    budget: Duration,
) {
    let total: u128 = items.iter_mut().map(|item| delay(item).as_nanos()).sum();
    let budget_ns = budget.as_nanos();
    if total > budget_ns && total > 0 {
        for item in items {
            let slot = delay(item);
            let scaled = slot.as_nanos().saturating_mul(budget_ns) / total;
            *slot = Duration::from_nanos(u64::try_from(scaled).unwrap_or(u64::MAX));
        }
    }
}

/// [`EVENTS_PER_GESTURE`] as a count of notches.
fn bound() -> u32 {
    u32::try_from(EVENTS_PER_GESTURE).expect("invariant: the bound fits a u32")
}

/// A uniform draw in `[0, 1)`, from 52 bits of `entropy`.
fn unit(entropy: &mut Entropy) -> f64 {
    f64::from_bits(0x3FF0_0000_0000_0000 | (entropy.next_u64() >> 12)) - 1.0
}

/// A standard normal draw `N(0, 1)` via Box-Muller from two uniform draws.
pub(super) fn standard_normal(entropy: &mut Entropy) -> f64 {
    let u1 = unit(entropy).max(f64::MIN_POSITIVE);
    let u2 = unit(entropy);
    (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
}

/// A zero-mean Gaussian draw with standard deviation `sigma`, truncated to
/// `[-bound, bound]` via bounded rejection sampling with clamping fallback.
fn truncated_normal(entropy: &mut Entropy, sigma: f64, bound: f64) -> f64 {
    for _ in 0..8 {
        let sample = standard_normal(entropy) * sigma;
        if sample.abs() <= bound {
            return sample;
        }
    }
    (standard_normal(entropy) * sigma).clamp(-bound, bound)
}

/// A log-normal duration draw with median `median_ms` and log-space spread
/// `sigma`, clamped to `bounds_ms`.
pub(super) fn log_normal_clamped(
    entropy: &mut Entropy,
    median_ms: f64,
    sigma: f64,
    (min_ms, max_ms): (f64, f64),
) -> Duration {
    let sample = median_ms * (sigma * standard_normal(entropy)).exp();
    millis(sample.clamp(min_ms, max_ms))
}

/// An ex-Gaussian duration draw `N(mu_ms, sigma_ms^2) + Exp(tau_ms)` clamped
/// to `bounds_ms`, yielding a natural right-skewed human timing distribution.
pub(super) fn ex_gaussian_clamped(
    entropy: &mut Entropy,
    mu_ms: f64,
    sigma_ms: f64,
    tau_ms: f64,
    (min_ms, max_ms): (f64, f64),
) -> Duration {
    let gaussian = mu_ms + sigma_ms * standard_normal(entropy);
    let exp_u = unit(entropy).max(f64::MIN_POSITIVE);
    let exponential = -tau_ms * exp_u.ln();
    millis((gaussian + exponential).clamp(min_ms, max_ms))
}

/// A uniform draw in `[low, high)`.
fn between(entropy: &mut Entropy, (low, high): (f64, f64)) -> f64 {
    low + unit(entropy) * (high - low)
}

/// A uniform draw of an index below `count`, which is not zero.
fn below(entropy: &mut Entropy, count: usize) -> usize {
    let count = u64::try_from(count).expect("invariant: a count fits a u64");
    usize::try_from(entropy.next_u64() % count).expect("invariant: below a usize count")
}

/// `value` milliseconds, none when it is not positive.
fn millis(value: f64) -> Duration {
    Duration::try_from_secs_f64(value / 1000.0).unwrap_or(Duration::ZERO)
}

/// `value`, a non-negative whole number, as a count; 0 for anything else,
/// `u32::MAX` past it.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped into u32's range first, and a whole number has no fraction to lose"
)]
fn whole(value: f64) -> u32 {
    if value.is_nan() {
        return 0;
    }
    value.clamp(0.0, f64::from(u32::MAX)) as u32
}
