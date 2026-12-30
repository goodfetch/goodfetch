//! CDP-side visual frame, DOM snapshot, and console capture for the Run
//! trace Timeline (ADRs 0031, 0140, 0145, 0146; issue #1026).
//!
//! All capture happens purely on the CDP side with zero JavaScript injection
//! into the page and zero `Runtime.enable`. When Live view is actively
//! watching a tab, its most recent screencast JPEG frame is reused via
//! [`LatestFrame`] instead of issuing a duplicate `Page.captureScreenshot`.
//! When `trace.keep` is `never` (or diagnostic tracing has stopped),
//! [`TraceCaptureStage`] is `None` on the Session and sends zero CDP commands.

mod dom_boxes;

use std::sync::Arc;
use std::time::Duration;

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_cdp::generated::{console, dom, dom_snapshot, page, runtime};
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

use self::dom_boxes::{
    FramePlacement, SNAPSHOT_COMPUTED_STYLES, ViewportGeometry, extract_snapshot_boxes,
    snapshot_has_sensitive_nodes,
};
use super::CdpPage;
use super::driver::PageDriver;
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

/// One screencast frame cached by Live view for Timeline reuse, carrying the
/// raw JPEG (for `security.redaction = false` traces), the Live-view-blanked
/// JPEG (`Password` and `Secret` already blanked at capture time), and the
/// exact CDP [`page::ScreencastFrameMetadata`] for optional `TypedInput`
/// blanking.
#[derive(Clone)]
pub(crate) struct CachedScreencastFrame {
    pub(crate) raw_base64: Arc<str>,
    pub(crate) live_blanked_base64: Arc<str>,
    pub(crate) metadata: page::ScreencastFrameMetadata,
}

/// Latest JPEG frame observed by Live view's screencast for one open tab,
/// shared between [`super::live_view`] and [`TraceCaptureStage`] so Timeline
/// capture reuses Live view frames when a viewer is attached.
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
    slot: Mutex<Option<(Instant, CachedScreencastFrame)>>,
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

    /// Records the latest Base64 JPEG frame (raw + Live-view-blanked +
    /// metadata) produced by Live view's screencast for this tab. No-op when
    /// disabled or tracing stopped.
    pub(crate) fn record(
        &self,
        raw_base64: Arc<str>,
        live_blanked_base64: Arc<str>,
        metadata: page::ScreencastFrameMetadata,
    ) {
        let Some(inner) = self.inner.as_ref() else {
            return;
        };
        if !inner.trace.is_timeline_active() {
            return;
        }
        *inner.slot.lock() = Some((
            inner.clock.now(),
            CachedScreencastFrame {
                raw_base64,
                live_blanked_base64,
                metadata,
            },
        ));
    }

    /// Clears any cached screencast frame when Live view stops watching this
    /// tab (or its watch task drops) so subsequent captures do not reuse a
    /// stale frame.
    pub(crate) fn clear(&self) {
        if let Some(inner) = self.inner.as_ref() {
            *inner.slot.lock() = None;
        }
    }

    /// Returns the cached screencast frame if it was captured within `max_age`
    /// and at or after `not_before` (when supplied).
    #[must_use]
    pub(crate) fn recent(
        &self,
        max_age: Duration,
        not_before: Option<Instant>,
    ) -> Option<CachedScreencastFrame> {
        let inner = self.inner.as_ref()?;
        if !inner.trace.is_timeline_active() {
            return None;
        }
        let guard = inner.slot.lock();
        let (at, frame) = guard.as_ref()?;
        if let Some(floor) = not_before
            && *at < floor
        {
            return None;
        }
        (inner.clock.now().saturating_duration_since(*at) <= max_age).then(|| frame.clone())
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

/// Source of a visual frame captured for a Run trace Timeline entry.
enum TraceFrameSource {
    Screencast(CachedScreencastFrame),
    Screenshot(Arc<str>),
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

    /// Joins any non-empty literal password-field value into the Run's
    /// trace/HAR mask under `%password%` so a form submission carrying it
    /// (including short passwords `< SHORT` chars, B4) is masked in kept
    /// trace and HAR outputs.
    pub(crate) fn record_password_input(&self, value: &str) {
        if !value.is_empty() {
            self.trace
                .join_password_input(&secrecy::SecretString::from(value.to_owned()));
        }
    }

    /// Captures a post-action visual frame (only reusing a Live view
    /// screencast frame captured at or after `not_before`, never a stale
    /// pre-action frame) and a `DOMSnapshot.captureSnapshot` on `driver`,
    /// blanking sensitive boxes at capture time from live DOM geometry when
    /// `security.redaction` is on, and returning empty artifacts immediately
    /// if tracing stopped meanwhile.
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
        let (frame_source, dom_bytes) = tokio::join!(
            cdp.capture_trace_frame_source(Some(latest), ACTION_FRAME_REUSE_AGE, Some(not_before)),
            cdp.capture_dom_snapshot(),
        );
        let frame = match frame_source {
            Some(source) => {
                blank_trace_frame_source(driver, &self.trace, source, dom_bytes.as_deref()).await
            }
            None => None,
        };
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
            ActionCapture::SkipCdp => {
                let frame = latest
                    .recent(ACTION_FRAME_REUSE_AGE, Some(not_before))
                    .and_then(|cached| {
                        if self.trace.redaction() == Redaction::Off {
                            StoredArtifact::from_base64("image/jpeg", cached.raw_base64.to_string())
                        } else if !self.trace.mask_typed_input() {
                            // Live view already blanked all Password and Secret boxes
                            // using this screencast frame's exact metadata.
                            StoredArtifact::from_base64(
                                "image/jpeg",
                                cached.live_blanked_base64.to_string(),
                            )
                        } else {
                            // Cannot query live DOMSnapshot for TypedInput under SkipCdp:
                            // fail closed instead of storing an unverified frame.
                            None
                        }
                    });
                CapturedStep {
                    frame,
                    dom_snapshot: None,
                }
            }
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
        let cdp = CdpPage::of(driver);
        let reuse_age = self.trace.frame_interval().max(ACTION_FRAME_REUSE_AGE);
        let frame = if self.trace.redaction() == Redaction::Off {
            let Some(source) = cdp
                .capture_trace_frame_source(Some(latest), reuse_age, None)
                .await
            else {
                return;
            };
            blank_trace_frame_source(driver, &self.trace, source, None).await
        } else if let Some(cached) = latest.recent(reuse_age, None) {
            if self.trace.mask_typed_input() {
                let dom_bytes = cdp.capture_dom_snapshot().await;
                blank_trace_frame_source(
                    driver,
                    &self.trace,
                    TraceFrameSource::Screencast(cached),
                    dom_bytes.as_deref(),
                )
                .await
            } else {
                StoredArtifact::from_base64("image/jpeg", cached.live_blanked_base64.to_string())
            }
        } else {
            let (screenshot, dom_bytes) =
                tokio::join!(cdp.capture_screenshot(), cdp.capture_dom_snapshot());
            let Some(b64) = screenshot else {
                return;
            };
            blank_trace_frame_source(
                driver,
                &self.trace,
                TraceFrameSource::Screenshot(b64),
                dom_bytes.as_deref(),
            )
            .await
        };
        let Some(frame) = frame else {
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
        let (frame_source, dom_snapshot_json) = tokio::join!(
            cdp.capture_trace_frame_source(Some(latest), ACTION_FRAME_REUSE_AGE, Some(not_before)),
            cdp.capture_dom_snapshot(),
        );
        let frame_jpeg_base64 = match frame_source {
            Some(source) => {
                blank_trace_frame_source(driver, trace, source, dom_snapshot_json.as_deref())
                    .await
                    .map(|art| art.data_base64)
            }
            None => None,
        };
        CapturedTracePage {
            page_id: Some(page_id.0.clone()),
            url,
            frame_jpeg_base64,
            dom_snapshot_json,
        }
    }
}

/// Resolves live sensitive bounding boxes (`Password` + tracked `Secret` nodes,
/// across main document, open/closed Shadow DOM, same-origin iframes, and
/// cross-origin OOPIFs) for one Live view screencast frame using its exact
/// `ScreencastFrameMetadata`. Fails closed on any CDP or geometry error so
/// Live view never forwards an unverified frame (B1, B4).
pub(crate) async fn resolve_live_view_mask_boxes(
    driver: &PageDriver,
    metadata: &page::ScreencastFrameMetadata,
) -> Result<Vec<ViewportBox>, String> {
    let viewport = ViewportGeometry::from_screencast(metadata);
    if !viewport.is_valid() {
        return Err("invalid screencast frame metadata geometry".to_owned());
    }
    let cdp = CdpPage::of(driver);
    let main_snapshot = cdp.capture_dom_snapshot_on(None).await?;
    let main_secrets = driver.secret_nodes_for_session(None);
    let mut boxes = extract_snapshot_boxes(&main_snapshot, viewport, None, &main_secrets, false)
        .map_err(str::to_owned)?;
    if main_snapshot.documents.is_empty() || driver.has_unresolved_secret_box() {
        boxes.extend(driver.mask_boxes_for_live_view());
    }
    if !driver.worlds().oopifs().is_empty() {
        collect_oopif_boxes(driver, viewport, false, &mut boxes).await?;
    }
    Ok(boxes)
}

/// Resolves live sensitive bounding boxes for one Run trace visual frame.
/// Skips `Page.getLayoutMetrics` when neither the main snapshot nor any OOPIF
/// holds sensitive nodes so non-sensitive pages and C3 count harnesses send
/// zero extra CDP commands; fails closed whenever `dom_bytes` is missing or
/// viewport/OOPIF geometry cannot be proven.
async fn resolve_trace_frame_boxes(
    driver: &PageDriver,
    include_typed_input: bool,
    dom_bytes: Option<&[u8]>,
    forced_geometry: Option<ViewportGeometry>,
) -> Result<Vec<ViewportBox>, String> {
    let bytes =
        dom_bytes.ok_or_else(|| "DOMSnapshot unavailable for trace frame masking".to_owned())?;
    let main_snapshot: dom_snapshot::CaptureSnapshotReturns = serde_json::from_slice(bytes)
        .map_err(|error| format!("invalid DOMSnapshot JSON: {error}"))?;
    let main_secrets = driver.secret_nodes_for_session(None);
    let has_oopifs = !driver.worlds().oopifs().is_empty();
    let main_has_sensitive =
        snapshot_has_sensitive_nodes(&main_snapshot, &main_secrets, include_typed_input);
    if !main_has_sensitive && !has_oopifs {
        let mut fallback = Vec::new();
        if main_snapshot.documents.is_empty() || driver.has_unresolved_secret_box() {
            fallback.extend(driver.mask_boxes_for_trace(include_typed_input));
        }
        return Ok(fallback);
    }

    let viewport = if let Some(geom) = forced_geometry {
        if !geom.is_valid() {
            return Err("invalid screencast viewport geometry for trace frame".to_owned());
        }
        geom
    } else {
        let (vw, vh, px, py) = CdpPage::of(driver)
            .visual_viewport_metrics()
            .await
            .ok_or_else(|| {
                "Page.getLayoutMetrics unavailable for trace frame masking".to_owned()
            })?;
        ViewportGeometry::for_screenshot(vw, vh, px, py)
    };
    let mut boxes = extract_snapshot_boxes(
        &main_snapshot,
        viewport,
        None,
        &main_secrets,
        include_typed_input,
    )
    .map_err(str::to_owned)?;
    if driver.has_unresolved_secret_box() {
        boxes.extend(driver.mask_boxes_for_live_view());
    }
    if has_oopifs {
        collect_oopif_boxes(driver, viewport, include_typed_input, &mut boxes).await?;
    }
    Ok(boxes)
}

async fn collect_oopif_boxes(
    driver: &PageDriver,
    viewport: ViewportGeometry,
    include_typed_input: bool,
    out: &mut Vec<ViewportBox>,
) -> Result<(), String> {
    let cdp = CdpPage::of(driver);
    let oopifs = cdp.oopif_targets().await;
    for target in oopifs {
        let snap = cdp.capture_dom_snapshot_on(Some(&target.session)).await?;
        let secrets = driver.secret_nodes_for_session(Some(&target.session.0));
        if !snapshot_has_sensitive_nodes(&snap, &secrets, include_typed_input) {
            continue;
        }
        let Some(frame_placement) = cdp
            .child_frame_content_box(&target.owner_chain)
            .await
            .map_err(str::to_owned)?
        else {
            continue;
        };
        let child_boxes = extract_snapshot_boxes(
            &snap,
            viewport,
            Some(frame_placement),
            &secrets,
            include_typed_input,
        )
        .map_err(str::to_owned)?;
        out.extend(child_boxes);
    }
    Ok(())
}

/// Blanks sensitive boxes on a captured trace frame source according to
/// `trace`'s `security.redaction` and `trace.mask_typed_input` settings.
/// Fails closed (`None`) if blanking is required and live boxes or JPEG
/// blanking fail.
async fn blank_trace_frame_source(
    driver: &PageDriver,
    trace: &RunTrace,
    source: TraceFrameSource,
    dom_bytes: Option<&[u8]>,
) -> Option<StoredArtifact> {
    if trace.redaction() == Redaction::Off {
        let raw_b64 = match source {
            TraceFrameSource::Screencast(cached) => cached.raw_base64,
            TraceFrameSource::Screenshot(b64) => b64,
        };
        return StoredArtifact::from_base64("image/jpeg", raw_b64.to_string());
    }
    let (base_b64, forced_geometry) = match source {
        TraceFrameSource::Screencast(cached) => {
            if !trace.mask_typed_input() {
                return StoredArtifact::from_base64(
                    "image/jpeg",
                    cached.live_blanked_base64.to_string(),
                );
            }
            (
                cached.live_blanked_base64,
                Some(ViewportGeometry::from_screencast(&cached.metadata)),
            )
        }
        TraceFrameSource::Screenshot(b64) => (b64, None),
    };
    let boxes = match resolve_trace_frame_boxes(
        driver,
        trace.mask_typed_input(),
        dom_bytes,
        forced_geometry,
    )
    .await
    {
        Ok(boxes) => boxes,
        Err(error) => {
            tracing::warn!(%error, "refused to store unverified trace frame");
            return None;
        }
    };
    if boxes.is_empty() {
        return StoredArtifact::from_base64("image/jpeg", base_b64.to_string());
    }
    let raw = data_encoding::BASE64.decode(base_b64.as_bytes()).ok()?;
    match blank_jpeg_boxes(&raw, &boxes) {
        Ok(std::borrow::Cow::Borrowed(_)) => {
            StoredArtifact::from_base64("image/jpeg", base_b64.to_string())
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

impl CdpPage {
    /// Captures one visual frame source for the Run trace Timeline, reusing a
    /// recent Live view screencast frame when `latest` holds one younger than
    /// `max_reuse_age` and at or after `not_before`.
    async fn capture_trace_frame_source(
        &self,
        latest: Option<&LatestFrame>,
        max_reuse_age: Duration,
        not_before: Option<Instant>,
    ) -> Option<TraceFrameSource> {
        if let Some(cached) = latest.and_then(|slot| slot.recent(max_reuse_age, not_before)) {
            return Some(TraceFrameSource::Screencast(cached));
        }
        self.capture_screenshot()
            .await
            .map(TraceFrameSource::Screenshot)
    }

    /// Captures one JPEG visual frame via `Page.captureScreenshot`; returns
    /// `None` if capture fails or times out so diagnostic tracing never breaks
    /// an operation.
    async fn capture_screenshot(&self) -> Option<Arc<str>> {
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

    /// Captures one typed `DOMSnapshot.captureSnapshot` on `session` (`None`
    /// for the main page session, `Some(target)` for an OOPIF), returning an
    /// error if the CDP call fails or times out.
    pub(crate) async fn capture_dom_snapshot_on(
        &self,
        session: Option<&TargetSession>,
    ) -> Result<dom_snapshot::CaptureSnapshotReturns, String> {
        let params = dom_snapshot::CaptureSnapshotParams {
            computed_styles: SNAPSHOT_COMPUTED_STYLES
                .iter()
                .map(|style| (*style).to_owned())
                .collect(),
            include_paint_order: None,
            include_dom_rects: Some(true),
            include_blended_background_colors: None,
            include_text_color_opacities: None,
        };
        match tokio::time::timeout(CAPTURE_TIMEOUT, self.page.command_target(session, &params))
            .await
        {
            Ok(Ok(snapshot)) => Ok(snapshot),
            Ok(Err(failure)) => Err(format!("DOMSnapshot.captureSnapshot failed: {failure}")),
            Err(_) => Err("DOMSnapshot.captureSnapshot timed out".to_owned()),
        }
    }

    /// Captures one CDP `DOMSnapshot.captureSnapshot` serialized to JSON bytes
    /// (including `-webkit-user-modify` for `document.designMode = "on"` and
    /// iframe padding insets); returns `None` if capture fails or times out.
    pub(crate) async fn capture_dom_snapshot(&self) -> Option<Vec<u8>> {
        match self.capture_dom_snapshot_on(None).await {
            Ok(snapshot) => match serde_json::to_vec(&snapshot) {
                Ok(bytes) => Some(bytes),
                Err(error) => {
                    tracing::debug!(%error, "DOMSnapshot.captureSnapshot serialization failed");
                    None
                }
            },
            Err(error) => {
                tracing::debug!(%error, "DOMSnapshot.captureSnapshot for Timeline skipped");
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

    /// Passively reads an OOPIF's content-box placement in main-frame viewport
    /// CSS coordinates (`DOM.getFrameOwner` + `DOM.getBoxModel`, never calling
    /// `DOM.scrollIntoViewIfNeeded`). Returns `Ok(None)` only when an owner
    /// `<iframe>` has no painted layout box (`display: none` or clipped to zero
    /// area), and `Err(...)` on any CDP or geometry failure so frame masking
    /// fails closed.
    async fn child_frame_content_box(
        &self,
        owner_chain: &[(TargetSession, String)],
    ) -> Result<Option<FramePlacement>, &'static str> {
        if owner_chain.is_empty() {
            return Err("empty OOPIF owner chain");
        }
        let mut origin_x = 0.0_f64;
        let mut origin_y = 0.0_f64;
        let mut clip_left = f64::NEG_INFINITY;
        let mut clip_top = f64::NEG_INFINITY;
        let mut clip_right = f64::INFINITY;
        let mut clip_bottom = f64::INFINITY;
        for (parent_session, frame_id) in owner_chain {
            let owner = self
                .page
                .command_on(
                    parent_session,
                    &dom::GetFrameOwnerParams {
                        frame_id: frame_id.clone(),
                    },
                )
                .await
                .map_err(|_| "OOPIF DOM.getFrameOwner failed")?;
            let model = match self
                .page
                .command_on(
                    parent_session,
                    &dom::GetBoxModelParams {
                        node_id: None,
                        backend_node_id: Some(owner.backend_node_id),
                        object_id: None,
                    },
                )
                .await
            {
                Ok(resp) => resp.model,
                Err(goodfetch_cdp::Failure::Refused {
                    refusal: goodfetch_cdp::Refusal::NoBoxModel,
                    ..
                }) => return Ok(None),
                Err(_) => return Err("OOPIF DOM.getBoxModel failed"),
            };
            if model.content.len() < 8 {
                return Err("OOPIF content quad truncated");
            }
            let xs = [
                model.content[0],
                model.content[2],
                model.content[4],
                model.content[6],
            ];
            let ys = [
                model.content[1],
                model.content[3],
                model.content[5],
                model.content[7],
            ];
            if !xs.iter().all(|v| v.is_finite()) || !ys.iter().all(|v| v.is_finite()) {
                return Err("OOPIF content quad non-finite");
            }
            let min_x = xs.into_iter().fold(f64::INFINITY, f64::min);
            let max_x = xs.into_iter().fold(f64::NEG_INFINITY, f64::max);
            let min_y = ys.into_iter().fold(f64::INFINITY, f64::min);
            let max_y = ys.into_iter().fold(f64::NEG_INFINITY, f64::max);
            let hop_left = origin_x + min_x;
            let hop_top = origin_y + min_y;
            let hop_right = origin_x + max_x;
            let hop_bottom = origin_y + max_y;
            origin_x = hop_left;
            origin_y = hop_top;
            clip_left = clip_left.max(hop_left);
            clip_top = clip_top.max(hop_top);
            clip_right = clip_right.min(hop_right);
            clip_bottom = clip_bottom.min(hop_bottom);
        }
        let clip_width = clip_right - clip_left;
        let clip_height = clip_bottom - clip_top;
        if !clip_width.is_finite()
            || !clip_height.is_finite()
            || clip_width <= 0.0
            || clip_height <= 0.0
        {
            return Ok(None);
        }
        Ok(Some(FramePlacement {
            origin_x,
            origin_y,
            clip_x: clip_left,
            clip_y: clip_top,
            clip_width,
            clip_height,
        }))
    }

    /// Resolves the `(oopif_session_id, backendNodeId)` of the element stashed
    /// by `check.js` under `goodfetch.guard.focusedTarget` via
    /// `DOM.describeNode` and releases the temporary remote object handle.
    pub(crate) async fn take_guard_focused_backend_node_id(
        &self,
        session: Option<&TargetSession>,
        context: i64,
    ) -> Option<(Option<String>, i64)> {
        const TAKE_FOCUSED: &str = "(() => { \
            const k = Symbol.for('goodfetch.guard.focusedTarget'); \
            const el = globalThis[k]; \
            delete globalThis[k]; \
            return el; \
        })()";
        let eval = self
            .page
            .command_target(
                session,
                &runtime::EvaluateParams {
                    expression: TAKE_FOCUSED.to_owned(),
                    object_group: None,
                    include_command_line_api: None,
                    silent: Some(true),
                    context_id: Some(context),
                    return_by_value: Some(false),
                    generate_preview: None,
                    user_gesture: None,
                    await_promise: Some(false),
                    throw_on_side_effect: None,
                    timeout: None,
                    disable_breaks: None,
                    repl_mode: None,
                    allow_unsafe_eval_blocked_by_csp: None,
                    unique_context_id: None,
                    serialization_options: None,
                },
            )
            .await
            .ok()?;
        let object_id = eval.result.object_id?;
        let described = self
            .page
            .command_target(
                session,
                &dom::DescribeNodeParams {
                    node_id: None,
                    backend_node_id: None,
                    object_id: Some(object_id.clone()),
                    depth: Some(0),
                    pierce: None,
                },
            )
            .await
            .ok();
        let _ = self
            .page
            .command_target(session, &runtime::ReleaseObjectParams { object_id })
            .await;
        let oopif_session = session
            .filter(|s| !self.is_main_session(s))
            .map(|s| s.0.clone());
        described.map(|d| (oopif_session, d.node.backend_node_id))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use goodfetch_cdp::generated::page::ScreencastFrameMetadata;
    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::mask::{Masks, Redaction};
    use goodfetch_engine::run_trace::RunTrace;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_test_support::TestEnv;

    use super::{ActionCapture, LatestFrame};

    fn sample_metadata() -> ScreencastFrameMetadata {
        ScreencastFrameMetadata {
            offset_top: 0.0,
            page_scale_factor: 1.0,
            device_width: 1280.0,
            device_height: 720.0,
            scroll_offset_x: 0.0,
            scroll_offset_y: 0.0,
            timestamp: None,
            monotonic_timestamp: None,
        }
    }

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
        let data = std::sync::Arc::from("Zm9v");
        slot.record(std::sync::Arc::clone(&data), data, sample_metadata());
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

            slot.record(
                std::sync::Arc::from("cHJlLWFjdGlvbg=="),
                std::sync::Arc::from("cHJlLWFjdGlvbi1ibGFua2Vk"),
                sample_metadata(),
            );
            // Periodic ticks (`not_before = None`) reuse the recent frame.
            let reused = slot
                .recent(Duration::from_secs(1), None)
                .expect("recent frame");
            assert_eq!(reused.raw_base64.as_ref(), "cHJlLWFjdGlvbg==");
            assert_eq!(
                reused.live_blanked_base64.as_ref(),
                "cHJlLWFjdGlvbi1ibGFua2Vk"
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
            let post = std::sync::Arc::from("cG9zdC1hY3Rpb24=");
            slot.record(std::sync::Arc::clone(&post), post, sample_metadata());
            assert_eq!(
                slot.recent(Duration::from_secs(1), Some(action_completed_at))
                    .map(|f| f.raw_base64.to_string())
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
