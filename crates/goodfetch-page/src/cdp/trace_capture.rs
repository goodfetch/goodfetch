//! CDP-side visual frame, DOM snapshot, and console capture for the Run
//! trace Timeline (ADRs 0031, 0140, 0145, 0146; issue #1026).
//!
//! All capture happens purely on the CDP side with zero JavaScript injection
//! into the page and zero `Runtime.enable`. When Live view is actively
//! watching a tab, its most recent screencast JPEG frame is reused via
//! [`LatestFrame`] instead of issuing a duplicate `Page.captureScreenshot`.
//! When `trace.keep` is `never` (or diagnostic tracing has stopped),
//! [`TraceCaptureStage`] is `None` on the Session and sends zero CDP commands.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_cdp::generated::{console, dom_snapshot, page};
use goodfetch_engine::CapturedTracePage;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::frame_mask::{ViewportBox, blank_jpeg_boxes};
use goodfetch_engine::mask::Redaction;
use goodfetch_engine::run_trace::{RunTrace, StoredArtifact, TimelineRecord};
use goodfetch_protocol::connection::{CALL_CANCELLED, DEADLINE_EXCEEDED};
use goodfetch_protocol::effect::EFFECT_UNCERTAIN;
use goodfetch_protocol::page::{PAGE_CRASHED, PageId};
use goodfetch_protocol::run_trace::TimelineKind;
use tokio::time::Instant;

use super::CdpPage;
use super::driver::{MaskedFieldKind, PageDriver};
use crate::sync::Mutex;

/// JPEG quality for Timeline visual frames captured via
/// `Page.captureScreenshot` (ADR 0031).
const TRACE_FRAME_QUALITY: i64 = 70;

/// Maximum time one diagnostic trace capture CDP command waits before giving
/// up so capture never stalls an action, Effect, or background frame ticker.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum age of a Live view screencast frame that an action or Effect
/// capture reuses instead of sending a fresh `Page.captureScreenshot`.
const ACTION_FRAME_REUSE_AGE: Duration = Duration::from_millis(500);

/// Latest JPEG frame (Base64) observed by Live view's screencast for one open
/// tab, shared between [`super::live_view`] and [`TraceCaptureStage`] so
/// Timeline capture reuses Live view frames when a viewer is attached.
///
/// When tracing is off (`trace.keep: never`) or stopped, `inner` is `None` or
/// `trace.is_timeline_active()` is false so Shared path C6 performs zero
/// allocations, zero `String` clones, and zero mutex traffic (ADR 0140).
#[derive(Clone)]
pub(crate) struct LatestFrame {
    inner: Option<Arc<LatestFrameInner>>,
}

struct LatestFrameInner {
    clock: Clock,
    trace: RunTrace,
    slot: Mutex<Option<(Instant, Arc<str>)>>,
}

impl LatestFrame {
    /// Creates an active slot stamped with `clock` (ADR 0059) and gated on
    /// `trace.is_timeline_active()`.
    #[must_use]
    pub(crate) fn new(clock: Clock, trace: RunTrace) -> Self {
        Self {
            inner: Some(Arc::new(LatestFrameInner {
                clock,
                trace,
                slot: Mutex::new(None),
            })),
        }
    }

    /// Creates a zero-cost disabled slot when Timeline capture is inactive.
    #[must_use]
    pub(crate) const fn disabled() -> Self {
        Self { inner: None }
    }

    /// Whether Live view should copy its current screencast frame into this
    /// slot for Timeline reuse. Returns `false` with zero lock or allocation
    /// when `trace.keep: never` or tracing has stopped.
    #[must_use]
    pub(crate) fn is_active(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.trace.is_timeline_active())
    }

    /// Records the latest Base64 JPEG frame produced by Live view's
    /// screencast for this tab. No-op when disabled or tracing stopped.
    pub(crate) fn record(&self, jpeg_base64: Arc<str>) {
        let Some(inner) = self.inner.as_ref() else {
            return;
        };
        if !inner.trace.is_timeline_active() {
            return;
        }
        *inner.slot.lock() = Some((inner.clock.now(), jpeg_base64));
    }

    /// Clears any cached screencast frame when Live view stops watching this
    /// tab (or its watch task drops) so subsequent captures do not reuse a
    /// stale frame.
    pub(crate) fn clear(&self) {
        if let Some(inner) = self.inner.as_ref() {
            *inner.slot.lock() = None;
        }
    }

    /// Returns the cached Base64 JPEG frame (shared via `Arc<str>` with zero
    /// second copy) if it was captured within `max_age` and at or after
    /// `not_before` (when supplied).
    #[must_use]
    pub(crate) fn recent(
        &self,
        max_age: Duration,
        not_before: Option<Instant>,
    ) -> Option<Arc<str>> {
        let inner = self.inner.as_ref()?;
        if !inner.trace.is_timeline_active() {
            return None;
        }
        let guard = inner.slot.lock();
        let (at, data) = guard.as_ref()?;
        if let Some(floor) = not_before
            && *at < floor
        {
            return None;
        }
        (inner.clock.now().saturating_duration_since(*at) <= max_age).then(|| Arc::clone(data))
    }
}

/// Whether post-action Timeline recording may issue fresh CDP capture commands
/// (`Page.captureScreenshot`, `DOMSnapshot.captureSnapshot`) or must return
/// immediately without blocking on the renderer (ADR 0080).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActionCapture {
    /// Capture a fresh visual frame (reusing a fresh Live view frame when
    /// available) and DOM snapshot over CDP.
    WithCdp,
    /// Skip blocking CDP capture commands and append the Timeline action step
    /// immediately (reusing any already-cached Live view frame only), so a
    /// timed-out, cancelled, or crashed action returns at its deadline instead
    /// of stalling an extra [`CAPTURE_TIMEOUT`] on an unresponsive page.
    SkipCdp,
}

impl ActionCapture {
    /// Chooses whether a failed action with protocol error `code` may issue
    /// post-action CDP capture commands.
    #[must_use]
    pub(crate) fn for_error_code(code: &str) -> Self {
        if code == DEADLINE_EXCEEDED.name
            || code == EFFECT_UNCERTAIN.name
            || code == CALL_CANCELLED.name
            || code == PAGE_CRASHED.name
        {
            Self::SkipCdp
        } else {
            Self::WithCdp
        }
    }
}

/// Metadata for one completed page action recorded in the Run trace Timeline.
pub(crate) struct ActionTrace<'a> {
    /// Page ID the action ran on.
    pub(crate) page_id: &'a PageId,
    /// Canonical operation name (e.g. `locator.click`, `page.goto`).
    pub(crate) operation: &'a str,
    /// Page URL at completion, if known.
    pub(crate) url: Option<String>,
    /// Elapsed action duration in milliseconds.
    pub(crate) duration_ms: u64,
    /// Outcome label (`"ok"` or error code).
    pub(crate) outcome: Option<String>,
    /// Optional concise action summary (e.g. masked typed input or `%name%`).
    pub(crate) message: Option<String>,
    /// Whether post-action CDP screenshot/DOM capture may run.
    pub(crate) capture: ActionCapture,
}

/// Captured visual frame and DOM snapshot for one Timeline step.
#[derive(Clone, Debug, Default)]
pub(crate) struct CapturedStep {
    /// Captured visual frame (`image/jpeg`), if available.
    pub(crate) frame: Option<StoredArtifact>,
    /// Captured `DOMSnapshot.captureSnapshot` JSON (`application/json`), if
    /// available.
    pub(crate) dom_snapshot: Option<StoredArtifact>,
}

/// Per-Session Timeline capture stage built once when the Session opens
/// (ADR 0140). `None` when `trace.keep: never` so every action and page
/// lifecycle check takes a zero-cost `Option::is_none()` branch with zero
/// CDP commands and zero allocations.
#[derive(Clone)]
pub(crate) struct TraceCaptureStage {
    trace: RunTrace,
}

impl TraceCaptureStage {
    /// Builds a capture stage for `trace`, returning `None` when Timeline
    /// recording is disabled (`trace.keep: never` or stopped).
    #[must_use]
    pub(crate) fn for_run(trace: &RunTrace) -> Option<Self> {
        trace.is_timeline_active().then(|| Self {
            trace: trace.clone(),
        })
    }

    /// Periodic frame capture interval configured on the Run (`Duration::ZERO`
    /// disables periodic frame capture).
    #[must_use]
    pub(crate) fn frame_interval(&self) -> Duration {
        self.trace.frame_interval()
    }

    /// Whether `trace.mask_typed_input` is enabled for this Run.
    #[must_use]
    pub(crate) fn mask_typed_input(&self) -> bool {
        self.trace.mask_typed_input()
    }

    /// Whether `security.redaction` is on or off for this Run's trace outputs.
    #[must_use]
    pub(crate) fn redaction(&self) -> Redaction {
        self.trace.redaction()
    }

    /// Joins a literal password-field value (`>= SHORT` characters) into the
    /// Run's trace/HAR mask under `%password%` so a form submission carrying
    /// it is masked in kept trace and HAR outputs.
    pub(crate) fn record_password_input(&self, value: &str) {
        if value.chars().count() >= goodfetch_engine::mask::SHORT {
            self.trace
                .join_password_input(&secrecy::SecretString::from(value.to_owned()));
        }
    }

    /// Captures a post-action visual frame (only reusing a Live view
    /// screencast frame captured at or after `not_before`, never a stale
    /// pre-action frame) and a `DOMSnapshot.captureSnapshot` on `driver`,
    /// blanking sensitive boxes at capture time when `security.redaction` is
    /// on, and returning empty artifacts immediately if tracing stopped
    /// meanwhile.
    pub(crate) async fn capture_step(
        &self,
        driver: &PageDriver,
        latest: &LatestFrame,
        not_before: Instant,
    ) -> CapturedStep {
        if !self.trace.is_timeline_active() {
            return CapturedStep::default();
        }
        let cdp = CdpPage::of(driver);
        let (frame_b64, dom_bytes) = tokio::join!(
            cdp.capture_trace_frame(Some(latest), ACTION_FRAME_REUSE_AGE, Some(not_before)),
            cdp.capture_dom_snapshot(),
        );
        if let Some(bytes) = dom_bytes.as_deref() {
            record_dom_snapshot_password_boxes(driver, bytes);
        }
        let frame =
            frame_b64.and_then(|b64| blank_trace_frame_artifact(driver, &self.trace, b64.as_ref()));
        let dom_snapshot = dom_bytes
            .as_deref()
            .map(|bytes| StoredArtifact::from_bytes("application/json", bytes));
        CapturedStep {
            frame,
            dom_snapshot,
        }
    }

    /// Captures and records one completed page action in the Run trace
    /// Timeline, never failing the caller's action if capture or writing fails.
    pub(crate) async fn record_action(
        &self,
        driver: &PageDriver,
        latest: &LatestFrame,
        not_before: Instant,
        action: ActionTrace<'_>,
    ) {
        if !self.trace.is_timeline_active() {
            return;
        }
        let captured = match action.capture {
            ActionCapture::WithCdp => self.capture_step(driver, latest, not_before).await,
            ActionCapture::SkipCdp => CapturedStep {
                frame: latest
                    .recent(ACTION_FRAME_REUSE_AGE, Some(not_before))
                    .and_then(|b64| blank_trace_frame_artifact(driver, &self.trace, b64.as_ref())),
                dom_snapshot: None,
            },
        };
        if let Err(error) = self
            .trace
            .timeline_append(TimelineRecord {
                page_id: Some(action.page_id.0.clone()),
                name: Some(action.operation.to_owned()),
                url: action.url,
                duration_ms: Some(action.duration_ms),
                outcome: action.outcome,
                message: action.message,
                frame: captured.frame,
                dom_snapshot: captured.dom_snapshot,
                ..TimelineRecord::new(TimelineKind::Action)
            })
            .await
        {
            tracing::debug!(
                %error,
                operation = action.operation,
                "failed to append Timeline action step"
            );
        }
    }

    /// Captures and enqueues one periodic visual frame tick for `page_id`
    /// (`trace.frame_interval`). Reuses a recent Live view screencast frame
    /// when available so watched sessions send zero extra screenshots.
    pub(crate) async fn record_periodic_frame(
        &self,
        driver: &PageDriver,
        latest: &LatestFrame,
        page_id: &PageId,
        url: Option<String>,
    ) {
        if !self.trace.is_timeline_active() {
            return;
        }
        let reuse_age = self.trace.frame_interval().max(ACTION_FRAME_REUSE_AGE);
        let Some(frame_b64) = CdpPage::of(driver)
            .capture_trace_frame(Some(latest), reuse_age, None)
            .await
        else {
            return;
        };
        let Some(frame) = blank_trace_frame_artifact(driver, &self.trace, frame_b64.as_ref())
        else {
            return;
        };
        self.trace
            .timeline_enqueue(TimelineRecord {
                page_id: Some(page_id.0.clone()),
                name: Some("frame".to_owned()),
                url,
                frame: Some(frame),
                ..TimelineRecord::new(TimelineKind::Frame)
            })
            .await;
    }

    /// Captures frame + DOM snapshot for the engine's `TracePageCapturer`
    /// hook on declared Effects (`effect.open` / `effect.close`), rejecting
    /// screencast frames older than `not_before` and blanking sensitive boxes
    /// according to `trace`'s capture-time policy.
    pub(crate) async fn capture_for_effect(
        driver: &PageDriver,
        trace: &RunTrace,
        latest: &LatestFrame,
        not_before: Instant,
        page_id: &PageId,
        url: Option<String>,
    ) -> CapturedTracePage {
        let cdp = CdpPage::of(driver);
        let (frame_jpeg_base64, dom_snapshot_json) = tokio::join!(
            cdp.capture_trace_frame(Some(latest), ACTION_FRAME_REUSE_AGE, Some(not_before)),
            cdp.capture_dom_snapshot(),
        );
        if let Some(bytes) = dom_snapshot_json.as_deref() {
            record_dom_snapshot_password_boxes(driver, bytes);
        }
        let frame_jpeg_base64 = frame_jpeg_base64
            .and_then(|b64| blank_trace_frame_artifact(driver, trace, b64.as_ref()))
            .map(|art| art.data_base64);
        CapturedTracePage {
            page_id: Some(page_id.0.clone()),
            url,
            frame_jpeg_base64,
            dom_snapshot_json,
        }
    }
}

/// Blanks sensitive boxes on a captured JPEG trace frame according to `trace`'s
/// `security.redaction` and `trace.mask_typed_input` settings. Fails closed
/// (`None`) if blanking is required and the JPEG cannot be blanked.
fn blank_trace_frame_artifact(
    driver: &PageDriver,
    trace: &RunTrace,
    frame_b64: &str,
) -> Option<StoredArtifact> {
    if trace.redaction() == Redaction::Off {
        return StoredArtifact::from_base64("image/jpeg", frame_b64.to_owned());
    }
    let boxes = driver.mask_boxes_for_trace(trace.mask_typed_input());
    if boxes.is_empty() {
        return StoredArtifact::from_base64("image/jpeg", frame_b64.to_owned());
    }
    let raw = data_encoding::BASE64.decode(frame_b64.as_bytes()).ok()?;
    match blank_jpeg_boxes(&raw, &boxes) {
        Ok(std::borrow::Cow::Borrowed(_)) => {
            StoredArtifact::from_base64("image/jpeg", frame_b64.to_owned())
        }
        Ok(std::borrow::Cow::Owned(blanked)) => {
            Some(StoredArtifact::from_bytes("image/jpeg", &blanked))
        }
        Err(error) => {
            tracing::warn!(%error, "refused to store unblanked trace frame");
            None
        }
    }
}

/// Extracts layout rectangles of `<input type="password">` nodes from the
/// main document of a `DOMSnapshot.captureSnapshot` JSON payload and registers
/// them on `driver` so even untouched password inputs are blanked in frames
/// with zero extra CDP commands.
fn record_dom_snapshot_password_boxes(driver: &PageDriver, dom_bytes: &[u8]) {
    let Ok(snapshot) = serde_json::from_slice::<dom_snapshot::CaptureSnapshotReturns>(dom_bytes)
    else {
        return;
    };
    let Some(doc) = snapshot.documents.first() else {
        return;
    };
    let Some(viewport_w) = doc.content_width.filter(|w| w.is_finite() && *w > 0.0) else {
        return;
    };
    let Some(viewport_h) = doc.content_height.filter(|h| h.is_finite() && *h > 0.0) else {
        return;
    };
    let scroll_x = doc.scroll_offset_x.unwrap_or(0.0);
    let scroll_y = doc.scroll_offset_y.unwrap_or(0.0);
    let Some(node_names) = doc.nodes.node_name.as_ref() else {
        return;
    };
    let Some(attrs_list) = doc.nodes.attributes.as_ref() else {
        return;
    };
    let str_at = |idx: i64| -> Option<&str> {
        usize::try_from(idx)
            .ok()
            .and_then(|i| snapshot.strings.get(i))
            .map(String::as_str)
    };
    let mut pw_nodes = std::collections::HashSet::new();
    for (node_idx, &name_idx) in node_names.iter().enumerate() {
        if !str_at(name_idx).is_some_and(|n| n.eq_ignore_ascii_case("input")) {
            continue;
        }
        let Some(attrs) = attrs_list.get(node_idx) else {
            continue;
        };
        let mut k = 0usize;
        while k + 1 < attrs.len() {
            if str_at(attrs[k]).is_some_and(|n| n.eq_ignore_ascii_case("type"))
                && str_at(attrs[k + 1]).is_some_and(|v| v.eq_ignore_ascii_case("password"))
            {
                pw_nodes.insert(node_idx);
                break;
            }
            k += 2;
        }
    }
    if pw_nodes.is_empty() {
        return;
    }
    for (layout_idx, &node_idx_i64) in doc.layout.node_index.iter().enumerate() {
        let Ok(node_idx) = usize::try_from(node_idx_i64) else {
            continue;
        };
        if !pw_nodes.contains(&node_idx) {
            continue;
        }
        let Some(rect) = doc.layout.bounds.get(layout_idx) else {
            continue;
        };
        if rect.len() < 4 || rect[2] <= 0.0 || rect[3] <= 0.0 {
            continue;
        }
        driver.record_mask_box(
            ViewportBox {
                x: rect[0] - scroll_x,
                y: rect[1] - scroll_y,
                width: rect[2],
                height: rect[3],
                viewport_width: viewport_w,
                viewport_height: viewport_h,
            },
            MaskedFieldKind::Password,
        );
    }
}

impl CdpPage {
    /// Captures one JPEG visual frame of the page for the Run trace Timeline,
    /// reusing a recent Live view screencast frame when `latest` holds one
    /// younger than `max_reuse_age` and at or after `not_before`; returns
    /// `None` if capture fails or times out so diagnostic tracing never breaks
    /// an operation.
    pub(crate) async fn capture_trace_frame(
        &self,
        latest: Option<&LatestFrame>,
        max_reuse_age: Duration,
        not_before: Option<Instant>,
    ) -> Option<Arc<str>> {
        if let Some(cached) = latest.and_then(|slot| slot.recent(max_reuse_age, not_before)) {
            return Some(cached);
        }
        let params = page::CaptureScreenshotParams {
            format: Some(page::CaptureScreenshotFormat::Jpeg),
            quality: Some(TRACE_FRAME_QUALITY),
            optimize_for_speed: Some(true),
            ..page::CaptureScreenshotParams::default()
        };
        match tokio::time::timeout(CAPTURE_TIMEOUT, self.page.command(&params)).await {
            Ok(Ok(captured)) => Some(Arc::from(captured.data)),
            Ok(Err(failure)) => {
                tracing::debug!(%failure, "Page.captureScreenshot for Timeline skipped");
                None
            }
            Err(_) => {
                tracing::debug!("Page.captureScreenshot for Timeline timed out");
                None
            }
        }
    }

    /// Captures one CDP `DOMSnapshot.captureSnapshot` (empty `computedStyles`,
    /// `includeDOMRects: true`) serialized to JSON bytes; returns `None` if
    /// capture fails or times out.
    pub(crate) async fn capture_dom_snapshot(&self) -> Option<Vec<u8>> {
        let params = dom_snapshot::CaptureSnapshotParams {
            computed_styles: Vec::new(),
            include_paint_order: None,
            include_dom_rects: Some(true),
            include_blended_background_colors: None,
            include_text_color_opacities: None,
        };
        match tokio::time::timeout(CAPTURE_TIMEOUT, self.page.command(&params)).await {
            Ok(Ok(snapshot)) => match serde_json::to_vec(&snapshot) {
                Ok(bytes) => Some(bytes),
                Err(error) => {
                    tracing::debug!(%error, "DOMSnapshot.captureSnapshot serialization failed");
                    None
                }
            },
            Ok(Err(failure)) => {
                tracing::debug!(%failure, "DOMSnapshot.captureSnapshot for Timeline skipped");
                None
            }
            Err(_) => {
                tracing::debug!("DOMSnapshot.captureSnapshot for Timeline timed out");
                None
            }
        }
    }

    /// Enables the CDP `Console` domain (`Console.enable`) so
    /// `Console.messageAdded` events flow into the Run trace Timeline without
    /// enabling `Runtime` (ADR 0019, ADR 0031).
    pub(crate) async fn enable_console(&self) {
        if let Err(failure) = self.page.command(&console::EnableParams {}).await {
            tracing::debug!(%failure, "Console.enable for Timeline skipped");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::mask::{Masks, Redaction};
    use goodfetch_engine::run_trace::RunTrace;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_test_support::TestEnv;

    use super::{ActionCapture, LatestFrame};

    #[test]
    fn action_capture_skips_cdp_for_expired_or_gone_error_codes() {
        assert_eq!(
            ActionCapture::for_error_code(goodfetch_protocol::connection::DEADLINE_EXCEEDED.name),
            ActionCapture::SkipCdp
        );
        assert_eq!(
            ActionCapture::for_error_code(goodfetch_protocol::effect::EFFECT_UNCERTAIN.name),
            ActionCapture::SkipCdp
        );
        assert_eq!(
            ActionCapture::for_error_code(goodfetch_protocol::connection::CALL_CANCELLED.name),
            ActionCapture::SkipCdp
        );
        assert_eq!(
            ActionCapture::for_error_code(goodfetch_protocol::page::PAGE_CRASHED.name),
            ActionCapture::SkipCdp
        );
        assert_eq!(
            ActionCapture::for_error_code(goodfetch_protocol::page::TARGET_NOT_UNIQUE.name),
            ActionCapture::WithCdp
        );
    }

    #[test]
    fn latest_frame_disabled_ignores_records_and_returns_none() {
        let slot = LatestFrame::disabled();
        assert!(!slot.is_active());
        slot.record(std::sync::Arc::from("Zm9v"));
        assert!(slot.recent(Duration::from_secs(10), None).is_none());
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "unit test controls virtual time with Clock::paused"
    )]
    #[test]
    fn latest_frame_rejects_pre_action_frames_when_not_before_is_set() {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let owner = std::sync::Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let clock = Clock::paused(SystemTime::UNIX_EPOCH);
            let trace = RunTrace::new(
                std::sync::Arc::clone(&owner),
                env.folder(),
                Masks::new().for_run(Redaction::On),
                CountedWork::default(),
                true,
            );
            let slot = LatestFrame::new(clock, trace.clone());
            assert!(slot.is_active());

            slot.record(std::sync::Arc::from("cHJlLWFjdGlvbg=="));
            // Periodic ticks (`not_before = None`) reuse the recent frame.
            assert_eq!(
                slot.recent(Duration::from_secs(1), None).as_deref(),
                Some("cHJlLWFjdGlvbg==")
            );

            // Advance past the pre-action frame and require a post-action frame.
            tokio::time::advance(Duration::from_millis(50)).await;
            let action_completed_at = clock.now();
            assert!(
                slot.recent(Duration::from_secs(1), Some(action_completed_at))
                    .is_none(),
                "pre-action screencast frame must not be reused after action completion"
            );

            // A frame recorded at or after `action_completed_at` IS eligible.
            slot.record(std::sync::Arc::from("cG9zdC1hY3Rpb24="));
            assert_eq!(
                slot.recent(Duration::from_secs(1), Some(action_completed_at))
                    .as_deref(),
                Some("cG9zdC1hY3Rpb24=")
            );

            // Stopping the trace immediately deactivates the slot (Shared path C6).
            trace
                .stop_for_storage(env.folder().to_path_buf(), SystemTime::UNIX_EPOCH)
                .await;
            assert!(!slot.is_active());
            assert!(slot.recent(Duration::from_secs(1), None).is_none());

            owner.stop().await;
        });
    }
}
