//! Pure DOM-snapshot bounding-box extraction for capture-time frame blanking
//! in both Live view and Run trace Timeline frames (ADRs 0031 and 0092;
//! issue #1044).
//!
//! Translates `DOMSnapshot.captureSnapshot` layout rects and inline text-line
//! rects (`textBoxes`) across:
//! - Main document scroll offsets and visual-viewport geometry (never using
//!   `contentWidth`/`contentHeight` as viewport dimensions);
//! - Same-origin nested iframes (`snapshot.documents[1..]`) resolved via
//!   `nodes.contentDocumentIndex`, border/padding insets, child scroll offsets,
//!   and parent iframe clipping (failing closed if any unplaced subframe holds
//!   sensitive nodes with positive layout bounds);
//! - Open and closed Shadow DOM (traversed natively by `DOMSnapshot`);
//! - `<input type="password">`, tracked Secret `backendNodeId` subtrees,
//!   non-empty `<input>`/`<textarea>`/`[contenteditable]` (including multi-line
//!   wrapped inline `textBoxes`), and `document.designMode = "on"` via computed
//!   `-webkit-user-modify`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use goodfetch_cdp::generated::{dom_snapshot, page};
use goodfetch_engine::frame_mask::ViewportBox;

/// Computed styles requested on `DOMSnapshot.captureSnapshot`:
/// - index 0: `-webkit-user-modify` (`"read-write"` /
///   `"read-write-plaintext-only"` covers both `[contenteditable]` and
///   `document.designMode = "on"`);
/// - index 1, 2: `padding-left` / `padding-top` (for pixel-exact iframe
///   content-box origins when an `<iframe>` carries CSS padding).
pub(crate) const SNAPSHOT_COMPUTED_STYLES: [&str; 3] =
    ["-webkit-user-modify", "padding-left", "padding-top"];

/// Visual-viewport geometry of a captured JPEG frame (`Page.captureScreenshot`
/// or `Page.screencastFrame`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ViewportGeometry {
    /// Width of the captured frame's viewport coordinate space (CSS pixels for
    /// screenshots; DIPs for screencast frames).
    pub(crate) viewport_width: f64,
    /// Height of the captured frame's viewport coordinate space.
    pub(crate) viewport_height: f64,
    /// Main-document horizontal scroll offset visible at the frame's left edge.
    pub(crate) scroll_x: f64,
    /// Main-document vertical scroll offset visible at the frame's top edge.
    pub(crate) scroll_y: f64,
    /// Pinch-zoom scale factor (`1.0` for screenshots where `cssVisualViewport`
    /// is already in CSS pixels; `metadata.pageScaleFactor` for screencasts).
    pub(crate) page_scale_factor: f64,
    /// Top inset in frame coordinates (`0.0` for screenshots;
    /// `metadata.offsetTop` for screencasts).
    pub(crate) offset_top: f64,
}

impl ViewportGeometry {
    /// Builds viewport geometry for `Page.captureScreenshot` from
    /// `Page.getLayoutMetrics`'s `cssVisualViewport`.
    #[must_use]
    pub(crate) const fn for_screenshot(
        client_width: f64,
        client_height: f64,
        page_x: f64,
        page_y: f64,
    ) -> Self {
        Self {
            viewport_width: client_width,
            viewport_height: client_height,
            scroll_x: page_x,
            scroll_y: page_y,
            page_scale_factor: 1.0,
            offset_top: 0.0,
        }
    }

    /// Builds viewport geometry for `Page.screencastFrame` from its CDP
    /// `ScreencastFrameMetadata`.
    #[must_use]
    pub(crate) const fn from_screencast(metadata: &page::ScreencastFrameMetadata) -> Self {
        Self {
            viewport_width: metadata.device_width,
            viewport_height: metadata.device_height,
            scroll_x: metadata.scroll_offset_x,
            scroll_y: metadata.scroll_offset_y,
            page_scale_factor: metadata.page_scale_factor,
            offset_top: metadata.offset_top,
        }
    }

    /// Whether every geometry field is finite and in its valid domain.
    #[must_use]
    pub(crate) fn is_valid(&self) -> bool {
        self.viewport_width.is_finite()
            && self.viewport_height.is_finite()
            && self.scroll_x.is_finite()
            && self.scroll_y.is_finite()
            && self.page_scale_factor.is_finite()
            && self.offset_top.is_finite()
            && self.viewport_width > 0.0
            && self.viewport_height > 0.0
            && self.page_scale_factor > 0.0
            && self.offset_top >= 0.0
    }

    /// Projects a rectangle already in main-frame viewport CSS coordinates
    /// into a clamped [`ViewportBox`], returning `None` if completely outside
    /// the captured frame.
    fn project_viewport_rect(&self, vp_x: f64, vp_y: f64, w: f64, h: f64) -> Option<ViewportBox> {
        let fx0 = vp_x * self.page_scale_factor;
        let fy0 = vp_y * self.page_scale_factor + self.offset_top;
        let fx1 = (vp_x + w) * self.page_scale_factor;
        let fy1 = (vp_y + h) * self.page_scale_factor + self.offset_top;
        if !fx0.is_finite() || !fy0.is_finite() || !fx1.is_finite() || !fy1.is_finite() {
            return None;
        }
        let cx0 = fx0.clamp(0.0, self.viewport_width);
        let cy0 = fy0.clamp(0.0, self.viewport_height);
        let cx1 = fx1.clamp(0.0, self.viewport_width);
        let cy1 = fy1.clamp(0.0, self.viewport_height);
        let cw = cx1 - cx0;
        let ch = cy1 - cy0;
        if cw <= 0.0 || ch <= 0.0 {
            return None;
        }
        Some(ViewportBox {
            x: cx0,
            y: cy0,
            width: cw,
            height: ch,
            viewport_width: self.viewport_width,
            viewport_height: self.viewport_height,
        })
    }
}

/// Content-box origin and visible clip rectangle of a child frame or OOPIF in
/// main-frame viewport CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FramePlacement {
    pub(crate) origin_x: f64,
    pub(crate) origin_y: f64,
    pub(crate) clip_x: f64,
    pub(crate) clip_y: f64,
    pub(crate) clip_width: f64,
    pub(crate) clip_height: f64,
}

impl FramePlacement {
    fn clip_rect(&self, x: f64, y: f64, w: f64, h: f64) -> Option<(f64, f64, f64, f64)> {
        let x0 = x.max(self.clip_x);
        let y0 = y.max(self.clip_y);
        let x1 = (x + w).min(self.clip_x + self.clip_width);
        let y1 = (y + h).min(self.clip_y + self.clip_height);
        let cw = x1 - x0;
        let ch = y1 - y0;
        if !cw.is_finite() || !ch.is_finite() || cw <= 0.0 || ch <= 0.0 {
            return None;
        }
        Some((x0, y0, cw, ch))
    }

    fn intersect_child(
        &self,
        child_x: f64,
        child_y: f64,
        child_w: f64,
        child_h: f64,
    ) -> Option<Self> {
        let (clip_x, clip_y, clip_width, clip_height) =
            self.clip_rect(child_x, child_y, child_w, child_h)?;
        Some(Self {
            origin_x: child_x,
            origin_y: child_y,
            clip_x,
            clip_y,
            clip_width,
            clip_height,
        })
    }
}

/// Fast pre-check over all documents in `snapshot`: returns `true` if any
/// document contains a `<input type="password">`, tracked Secret node, or
/// (when `include_typed_input`) non-empty editable typed-input node.
///
/// Used by trace capture so pages with zero sensitive nodes (and empty test
/// snapshots) skip calling `Page.getLayoutMetrics`.
#[must_use]
pub(crate) fn snapshot_has_sensitive_nodes(
    snapshot: &dom_snapshot::CaptureSnapshotReturns,
    secret_node_ids: &BTreeSet<i64>,
    include_typed_input: bool,
) -> bool {
    snapshot.documents.iter().any(|doc| {
        let sensitive =
            classify_sensitive_nodes(doc, &snapshot.strings, secret_node_ids, include_typed_input);
        !sensitive.is_empty()
    })
}

/// Extracts all visible sensitive [`ViewportBox`]es from `snapshot` (covering
/// the root document, every reachable same-origin child iframe document in
/// `snapshot.documents[1..]`, open/closed Shadow DOM, tracked Secret nodes,
/// and wrapped inline `textBoxes`).
///
/// When `oopif_root` is `None`, `snapshot.documents[0]` is the main session's
/// top-level document; when `Some(placement)`, `snapshot` came from an OOPIF
/// session placed at `placement` in main-frame viewport coordinates.
///
/// # Errors
///
/// Fails closed if `viewport` is invalid, if any sensitive node has non-finite
/// layout or scroll coordinates, or if an unplaced subframe document in
/// `snapshot.documents[1..]` holds sensitive nodes with positive layout bounds.
pub(crate) fn extract_snapshot_boxes(
    snapshot: &dom_snapshot::CaptureSnapshotReturns,
    viewport: ViewportGeometry,
    oopif_root: Option<FramePlacement>,
    secret_node_ids: &BTreeSet<i64>,
    include_typed_input: bool,
) -> Result<Vec<ViewportBox>, &'static str> {
    if !viewport.is_valid() {
        return Err("invalid viewport geometry for frame masking");
    }
    if snapshot.documents.is_empty() {
        return Ok(Vec::new());
    }

    let mut boxes = Vec::new();
    let mut visited = vec![false; snapshot.documents.len()];
    let mut hidden_subframes = vec![false; snapshot.documents.len()];
    // Queue entries: (doc_idx, is_main_root, Option<FramePlacement>)
    let mut queue: VecDeque<(usize, bool, Option<FramePlacement>)> = VecDeque::new();
    visited[0] = true;
    queue.push_back((0, oopif_root.is_none(), oopif_root));

    while let Some((doc_idx, is_main_root, placement)) = queue.pop_front() {
        let Some(doc) = snapshot.documents.get(doc_idx) else {
            continue;
        };
        let doc_scroll_x = doc.scroll_offset_x.unwrap_or(0.0);
        let doc_scroll_y = doc.scroll_offset_y.unwrap_or(0.0);
        if !doc_scroll_x.is_finite() || !doc_scroll_y.is_finite() {
            return Err("non-finite document scroll offset in DOMSnapshot");
        }
        let scroll = if is_main_root {
            (viewport.scroll_x, viewport.scroll_y)
        } else {
            (doc_scroll_x, doc_scroll_y)
        };

        let mut node_layouts: HashMap<usize, Vec<usize>> = HashMap::new();
        for (layout_idx, &node_idx_i64) in doc.layout.node_index.iter().enumerate() {
            if let Ok(node_idx) = usize::try_from(node_idx_i64) {
                node_layouts.entry(node_idx).or_default().push(layout_idx);
            }
        }

        collect_document_sensitive_boxes(
            doc,
            &snapshot.strings,
            &node_layouts,
            secret_node_ids,
            include_typed_input,
            scroll,
            placement,
            &viewport,
            &mut boxes,
        )?;
        enqueue_child_subframes(
            doc,
            &snapshot.strings,
            snapshot.documents.len(),
            &node_layouts,
            scroll,
            placement,
            &mut visited,
            &mut hidden_subframes,
            &mut queue,
        )?;
    }

    reject_unplaced_sensitive_subframes(
        snapshot,
        &visited,
        &hidden_subframes,
        secret_node_ids,
        include_typed_input,
    )?;

    Ok(boxes)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal DOMSnapshot pass carries document geometry, classification inputs, and output accumulator"
)]
fn collect_document_sensitive_boxes(
    doc: &dom_snapshot::DocumentSnapshot,
    strings: &[String],
    node_layouts: &HashMap<usize, Vec<usize>>,
    secret_node_ids: &BTreeSet<i64>,
    include_typed_input: bool,
    scroll: (f64, f64),
    placement: Option<FramePlacement>,
    viewport: &ViewportGeometry,
    boxes: &mut Vec<ViewportBox>,
) -> Result<(), &'static str> {
    let sensitive_nodes =
        classify_sensitive_nodes(doc, strings, secret_node_ids, include_typed_input);
    if sensitive_nodes.is_empty() {
        return Ok(());
    }
    let (scroll_x, scroll_y) = scroll;
    let mut sensitive_layouts: HashSet<usize> = HashSet::new();
    for &node_idx in &sensitive_nodes {
        if let Some(indices) = node_layouts.get(&node_idx) {
            for &layout_idx in indices {
                sensitive_layouts.insert(layout_idx);
                if let Some(rect) = doc.layout.bounds.get(layout_idx) {
                    emit_doc_rect(rect, scroll_x, scroll_y, placement, viewport, boxes)?;
                }
            }
        }
    }
    // Emit every inline text-line box belonging to a sensitive layout node
    // (covers multi-line wrapped inline `[contenteditable]`, B4).
    for (tb_idx, &layout_idx_i64) in doc.text_boxes.layout_index.iter().enumerate() {
        if let Ok(layout_idx) = usize::try_from(layout_idx_i64)
            && sensitive_layouts.contains(&layout_idx)
            && let Some(rect) = doc.text_boxes.bounds.get(tb_idx)
        {
            emit_doc_rect(rect, scroll_x, scroll_y, placement, viewport, boxes)?;
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal DOMSnapshot BFS traversal updates visited, hidden_subframes, and queue in place"
)]
fn enqueue_child_subframes(
    doc: &dom_snapshot::DocumentSnapshot,
    strings: &[String],
    doc_count: usize,
    node_layouts: &HashMap<usize, Vec<usize>>,
    scroll: (f64, f64),
    placement: Option<FramePlacement>,
    visited: &mut [bool],
    hidden_subframes: &mut [bool],
    queue: &mut VecDeque<(usize, bool, Option<FramePlacement>)>,
) -> Result<(), &'static str> {
    let Some(cdi) = doc.nodes.content_document_index.as_ref() else {
        return Ok(());
    };
    let (scroll_x, scroll_y) = scroll;
    for (&owner_node_i64, &child_doc_i64) in cdi.index.iter().zip(cdi.value.iter()) {
        let (Ok(owner_node_idx), Ok(child_doc_idx)) = (
            usize::try_from(owner_node_i64),
            usize::try_from(child_doc_i64),
        ) else {
            continue;
        };
        if child_doc_idx >= doc_count || visited[child_doc_idx] {
            continue;
        }
        let Some(owner_layout_idx) = node_layouts
            .get(&owner_node_idx)
            .and_then(|indices| indices.first().copied())
        else {
            // Iframe owner has no layout box (`display: none`): not painted.
            hidden_subframes[child_doc_idx] = true;
            continue;
        };
        let Some(owner_bounds) = doc.layout.bounds.get(owner_layout_idx) else {
            hidden_subframes[child_doc_idx] = true;
            continue;
        };
        if owner_bounds.len() < 4 {
            hidden_subframes[child_doc_idx] = true;
            continue;
        }
        let (bx, by, bw, bh) = (
            owner_bounds[0],
            owner_bounds[1],
            owner_bounds[2],
            owner_bounds[3],
        );
        if !bx.is_finite() || !by.is_finite() || !bw.is_finite() || !bh.is_finite() {
            return Err("non-finite iframe owner bounds in DOMSnapshot");
        }
        if bw <= 0.0 || bh <= 0.0 {
            hidden_subframes[child_doc_idx] = true;
            continue;
        }
        let (border_left, border_top) = doc
            .layout
            .client_rects
            .as_ref()
            .and_then(|rects| rects.get(owner_layout_idx))
            .and_then(|r| {
                (r.len() >= 2 && r[0].is_finite() && r[1].is_finite())
                    .then_some((r[0].max(0.0), r[1].max(0.0)))
            })
            .unwrap_or((0.0, 0.0));
        let pad_left = style_px_at(doc, strings, owner_layout_idx, 1);
        let pad_top = style_px_at(doc, strings, owner_layout_idx, 2);
        let content_x = bx + border_left + pad_left;
        let content_y = by + border_top + pad_top;
        let content_w = (bw - border_left - pad_left).max(0.0);
        let content_h = (bh - border_top - pad_top).max(0.0);
        if content_w <= 0.0 || content_h <= 0.0 {
            hidden_subframes[child_doc_idx] = true;
            continue;
        }

        let (vp_x, vp_y) = match placement {
            None => (content_x - scroll_x, content_y - scroll_y),
            Some(parent) => (
                parent.origin_x + (content_x - scroll_x),
                parent.origin_y + (content_y - scroll_y),
            ),
        };
        let child_placement = match placement {
            None => Some(FramePlacement {
                origin_x: vp_x,
                origin_y: vp_y,
                clip_x: vp_x,
                clip_y: vp_y,
                clip_width: content_w,
                clip_height: content_h,
            }),
            Some(parent) => parent.intersect_child(vp_x, vp_y, content_w, content_h),
        };
        if let Some(child_placement) = child_placement {
            visited[child_doc_idx] = true;
            queue.push_back((child_doc_idx, false, Some(child_placement)));
        } else {
            hidden_subframes[child_doc_idx] = true;
        }
    }
    Ok(())
}

/// Fail closed if any unvisited, non-hidden subframe document contains
/// sensitive nodes with positive layout bounds (cannot prove its pixels are
/// offscreen or blanked).
fn reject_unplaced_sensitive_subframes(
    snapshot: &dom_snapshot::CaptureSnapshotReturns,
    visited: &[bool],
    hidden_subframes: &[bool],
    secret_node_ids: &BTreeSet<i64>,
    include_typed_input: bool,
) -> Result<(), &'static str> {
    for (doc_idx, doc) in snapshot.documents.iter().enumerate().skip(1) {
        if visited[doc_idx] || hidden_subframes[doc_idx] {
            continue;
        }
        let sensitive =
            classify_sensitive_nodes(doc, &snapshot.strings, secret_node_ids, include_typed_input);
        if sensitive.is_empty() {
            continue;
        }
        let has_positive_box =
            doc.layout
                .node_index
                .iter()
                .enumerate()
                .any(|(layout_idx, &node_idx_i64)| {
                    usize::try_from(node_idx_i64).is_ok_and(|ni| sensitive.contains(&ni))
                        && doc
                            .layout
                            .bounds
                            .get(layout_idx)
                            .is_some_and(|r| r.len() >= 4 && r[2] > 0.0 && r[3] > 0.0)
                });
        if has_positive_box {
            return Err("unplaced subframe document with sensitive fields in DOMSnapshot");
        }
    }
    Ok(())
}

fn emit_doc_rect(
    rect: &[f64],
    scroll_x: f64,
    scroll_y: f64,
    placement: Option<FramePlacement>,
    viewport: &ViewportGeometry,
    out: &mut Vec<ViewportBox>,
) -> Result<(), &'static str> {
    if rect.len() < 4 {
        return Ok(());
    }
    let (rx, ry, rw, rh) = (rect[0], rect[1], rect[2], rect[3]);
    if !rx.is_finite() || !ry.is_finite() || !rw.is_finite() || !rh.is_finite() {
        return Err("non-finite sensitive element rect in DOMSnapshot");
    }
    if rw <= 0.0 || rh <= 0.0 {
        return Ok(());
    }
    let (vp_x, vp_y, vp_w, vp_h) = match placement {
        None => (rx - scroll_x, ry - scroll_y, rw, rh),
        Some(frame) => {
            let x = frame.origin_x + (rx - scroll_x);
            let y = frame.origin_y + (ry - scroll_y);
            let Some(clipped) = frame.clip_rect(x, y, rw, rh) else {
                return Ok(());
            };
            clipped
        }
    };
    if let Some(vbox) = viewport.project_viewport_rect(vp_x, vp_y, vp_w, vp_h) {
        out.push(vbox);
    }
    Ok(())
}

fn str_at(strings: &[String], idx: i64) -> Option<&str> {
    usize::try_from(idx)
        .ok()
        .and_then(|i| strings.get(i))
        .map(String::as_str)
}

fn style_px_at(
    doc: &dom_snapshot::DocumentSnapshot,
    strings: &[String],
    layout_idx: usize,
    style_pos: usize,
) -> f64 {
    let Some(style_indices) = doc.layout.styles.get(layout_idx) else {
        return 0.0;
    };
    let Some(&str_idx) = style_indices.get(style_pos) else {
        return 0.0;
    };
    let Some(raw) = str_at(strings, str_idx) else {
        return 0.0;
    };
    let num = raw.trim().strip_suffix("px").unwrap_or(raw.trim());
    match num.parse::<f64>() {
        Ok(px) if px.is_finite() && px > 0.0 => px,
        _ => 0.0,
    }
}

/// Identifies every DOM node index in `doc` whose layout and text boxes must
/// be blanked (`Password`, tracked `Secret` subtrees, and when
/// `include_typed_input` is true, non-empty editable `<input>`, `<textarea>`,
/// `[contenteditable]`, and `document.designMode = "on"`).
#[expect(
    clippy::too_many_lines,
    reason = "single pass over DOMSnapshot nodes classifying passwords, tracked secrets, text inputs, contenteditable, and designMode"
)]
fn classify_sensitive_nodes(
    doc: &dom_snapshot::DocumentSnapshot,
    strings: &[String],
    secret_node_ids: &BTreeSet<i64>,
    include_typed_input: bool,
) -> BTreeSet<usize> {
    let node_names = doc.nodes.node_name.as_deref().unwrap_or(&[]);
    let node_count = node_names
        .len()
        .max(doc.nodes.parent_index.as_ref().map_or(0, Vec::len))
        .max(doc.nodes.backend_node_id.as_ref().map_or(0, Vec::len));
    if node_count == 0 {
        return BTreeSet::new();
    }
    let attrs_list = doc.nodes.attributes.as_deref().unwrap_or(&[]);
    let parent_indices = doc.nodes.parent_index.as_deref().unwrap_or(&[]);
    let node_values = doc.nodes.node_value.as_deref().unwrap_or(&[]);
    let backend_ids = doc.nodes.backend_node_id.as_deref().unwrap_or(&[]);

    // Rare string data maps: `node_idx -> non-empty value`.
    let non_empty_input_values: HashSet<usize> = doc
        .nodes
        .input_value
        .as_ref()
        .map(|rare| {
            rare.index
                .iter()
                .zip(rare.value.iter())
                .filter_map(|(&ni, &vi)| {
                    let ni = usize::try_from(ni).ok()?;
                    let val = str_at(strings, vi)?;
                    (!val.is_empty()).then_some(ni)
                })
                .collect()
        })
        .unwrap_or_default();
    let non_empty_text_values: HashSet<usize> = doc
        .nodes
        .text_value
        .as_ref()
        .map(|rare| {
            rare.index
                .iter()
                .zip(rare.value.iter())
                .filter_map(|(&ni, &vi)| {
                    let ni = usize::try_from(ni).ok()?;
                    let val = str_at(strings, vi)?;
                    (!val.is_empty()).then_some(ni)
                })
                .collect()
        })
        .unwrap_or_default();

    // User-agent shadow roots (`shadowRootType == "user-agent"`) host `<input>`
    // placeholder text; exclude them from generic `-webkit-user-modify` checks
    // so empty inputs with `placeholder="..."` are never mistaken for typed
    // input.
    let ua_shadow_roots: HashSet<usize> = doc
        .nodes
        .shadow_root_type
        .as_ref()
        .map(|rare| {
            rare.index
                .iter()
                .zip(rare.value.iter())
                .filter_map(|(&ni, &vi)| {
                    let ni = usize::try_from(ni).ok()?;
                    let kind = str_at(strings, vi)?;
                    kind.eq_ignore_ascii_case("user-agent").then_some(ni)
                })
                .collect()
        })
        .unwrap_or_default();

    // Map `node_idx -> computed -webkit-user-modify` (`styles[layout_idx][0]`).
    let mut computed_user_modify: BTreeMap<usize, bool> = BTreeMap::new();
    if include_typed_input {
        for (layout_idx, &node_idx_i64) in doc.layout.node_index.iter().enumerate() {
            let Ok(node_idx) = usize::try_from(node_idx_i64) else {
                continue;
            };
            if let Some(style_list) = doc.layout.styles.get(layout_idx)
                && let Some(&str_idx) = style_list.first()
                && let Some(val) = str_at(strings, str_idx)
            {
                let editable = val.eq_ignore_ascii_case("read-write")
                    || val.eq_ignore_ascii_case("read-write-plaintext-only");
                computed_user_modify.insert(node_idx, editable);
            }
        }
    }

    let mut sensitive = BTreeSet::new();
    let mut secret_roots = HashSet::new();
    let mut explicit_ce_roots: HashSet<usize> = HashSet::new();
    let mut ce_disabled: HashSet<usize> = HashSet::new();
    let mut textarea_nodes: HashSet<usize> = HashSet::new();

    for node_idx in 0..node_count {
        if let Some(&backend_id) = backend_ids.get(node_idx)
            && secret_node_ids.contains(&backend_id)
        {
            secret_roots.insert(node_idx);
            sensitive.insert(node_idx);
        }

        let name = node_names
            .get(node_idx)
            .copied()
            .and_then(|idx| str_at(strings, idx))
            .unwrap_or("");
        let attrs = attrs_list.get(node_idx).map_or(&[][..], Vec::as_slice);

        if name.eq_ignore_ascii_case("input") {
            let mut input_type = "";
            let mut has_non_empty_value_attr = false;
            let mut k = 0;
            while k + 1 < attrs.len() {
                if let Some(attr_name) = str_at(strings, attrs[k]) {
                    if attr_name.eq_ignore_ascii_case("type") {
                        input_type = str_at(strings, attrs[k + 1]).unwrap_or("");
                    } else if attr_name.eq_ignore_ascii_case("value")
                        && str_at(strings, attrs[k + 1]).is_some_and(|v| !v.is_empty())
                    {
                        has_non_empty_value_attr = true;
                    }
                }
                k += 2;
            }
            if input_type.eq_ignore_ascii_case("password")
                || (include_typed_input
                    && is_text_like_input_type(input_type)
                    && (non_empty_input_values.contains(&node_idx) || has_non_empty_value_attr))
            {
                sensitive.insert(node_idx);
            }
        } else if include_typed_input && name.eq_ignore_ascii_case("textarea") {
            textarea_nodes.insert(node_idx);
            if non_empty_input_values.contains(&node_idx)
                || non_empty_text_values.contains(&node_idx)
            {
                sensitive.insert(node_idx);
            }
        } else if include_typed_input {
            let mut k = 0;
            while k + 1 < attrs.len() {
                if let Some(attr_name) = str_at(strings, attrs[k])
                    && attr_name.eq_ignore_ascii_case("contenteditable")
                {
                    let val = str_at(strings, attrs[k + 1]).unwrap_or("");
                    if val.eq_ignore_ascii_case("false") {
                        ce_disabled.insert(node_idx);
                    } else {
                        explicit_ce_roots.insert(node_idx);
                    }
                }
                k += 2;
            }
        }
    }

    // Helper: walk up `parent_index` for each node.
    let parent_of = |idx: usize| -> Option<usize> {
        let p = *parent_indices.get(idx)?;
        (p >= 0).then(|| usize::try_from(p).ok()).flatten()
    };

    // Propagate tracked `Secret` roots downward to all descendant nodes
    // (covers Secret filled into `[contenteditable]` with child spans/#text).
    if !secret_roots.is_empty() {
        for node_idx in 0..node_count {
            if sensitive.contains(&node_idx) {
                continue;
            }
            let mut cur = parent_of(node_idx);
            let mut depth = 0usize;
            while let Some(p) = cur {
                if secret_roots.contains(&p) {
                    sensitive.insert(node_idx);
                    break;
                }
                depth += 1;
                if depth > 512 {
                    break;
                }
                cur = parent_of(p);
            }
        }
    }

    if !include_typed_input {
        return sensitive;
    }

    // Identify nodes inside a user-agent shadow root (e.g., `<input>` placeholder).
    let in_ua_shadow = |start: usize| -> bool {
        let mut cur = Some(start);
        let mut depth = 0usize;
        while let Some(n) = cur {
            if ua_shadow_roots.contains(&n) {
                return true;
            }
            depth += 1;
            if depth > 512 {
                break;
            }
            cur = parent_of(n);
        }
        false
    };

    // Check which nodes are inside an active explicit `[contenteditable]`
    // subtree (respecting inner `contenteditable="false"`), and which active
    // `[contenteditable]` / `<textarea>` subtrees have non-empty text.
    let mut active_ce_ancestor: Vec<Option<usize>> = vec![None; node_count];
    let mut ce_roots_with_text: HashSet<usize> = HashSet::new();

    for (node_idx, slot) in active_ce_ancestor.iter_mut().enumerate().take(node_count) {
        if in_ua_shadow(node_idx) {
            continue;
        }
        let mut cur = Some(node_idx);
        let mut depth = 0usize;
        let mut found_ce: Option<usize> = None;
        while let Some(n) = cur {
            if ce_disabled.contains(&n) {
                break;
            }
            if explicit_ce_roots.contains(&n) {
                found_ce = Some(n);
                break;
            }
            depth += 1;
            if depth > 512 {
                break;
            }
            cur = parent_of(n);
        }
        *slot = found_ce;

        let text_non_empty = node_values
            .get(node_idx)
            .copied()
            .and_then(|vi| str_at(strings, vi))
            .is_some_and(|text| !text.is_empty());
        let text_non_ws = node_values
            .get(node_idx)
            .copied()
            .and_then(|vi| str_at(strings, vi))
            .is_some_and(|text| !text.trim().is_empty());

        if text_non_empty {
            if let Some(root) = found_ce {
                ce_roots_with_text.insert(root);
            }
            // Non-empty text inside `<textarea>` (even if `textValue` omitted).
            if let Some(p) = parent_of(node_idx)
                && textarea_nodes.contains(&p)
            {
                sensitive.insert(p);
            }
        }
        // `document.designMode = "on"` (or CSS `-webkit-user-modify: read-write`
        // without an explicit `contenteditable` attribute): mark any non-empty
        // text node and its direct parent element when `-webkit-user-modify` is
        // editable.
        if text_non_ws && found_ce.is_none() {
            let parent = parent_of(node_idx);
            let editable = computed_user_modify
                .get(&node_idx)
                .copied()
                .or_else(|| parent.and_then(|p| computed_user_modify.get(&p).copied()))
                .unwrap_or(false);
            if editable {
                sensitive.insert(node_idx);
                if let Some(p) = parent {
                    sensitive.insert(p);
                }
            }
        }
    }

    // Mark every node belonging to a non-empty explicit `[contenteditable]`
    // subtree so both container `layout.bounds` and all child `#text` /
    // `textBoxes` (multi-line wrapped inline lines 1..N) are blanked.
    if !ce_roots_with_text.is_empty() {
        for (node_idx, ancestor) in active_ce_ancestor.into_iter().enumerate() {
            if let Some(root) = ancestor
                && ce_roots_with_text.contains(&root)
            {
                sensitive.insert(node_idx);
            }
        }
    }

    sensitive
}

fn is_text_like_input_type(input_type: &str) -> bool {
    !matches!(
        input_type.to_ascii_lowercase().as_str(),
        "hidden"
            | "button"
            | "submit"
            | "reset"
            | "image"
            | "checkbox"
            | "radio"
            | "range"
            | "color"
            | "file"
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use goodfetch_cdp::generated::dom_snapshot::{
        CaptureSnapshotReturns, DocumentSnapshot, LayoutTreeSnapshot, NodeTreeSnapshot,
        RareBooleanData, RareIntegerData, RareStringData, TextBoxSnapshot,
    };

    use super::{ViewportGeometry, extract_snapshot_boxes, snapshot_has_sensitive_nodes};

    fn empty_doc(nodes: NodeTreeSnapshot, layout: LayoutTreeSnapshot) -> DocumentSnapshot {
        DocumentSnapshot {
            document_url: 0,
            title: 0,
            base_url: 0,
            content_language: 0,
            encoding_name: 0,
            public_id: 0,
            system_id: 0,
            frame_id: 0,
            nodes,
            layout,
            text_boxes: TextBoxSnapshot {
                layout_index: Vec::new(),
                bounds: Vec::new(),
                start: Vec::new(),
                length: Vec::new(),
            },
            scroll_offset_x: Some(0.0),
            scroll_offset_y: Some(0.0),
            content_width: Some(1280.0),
            content_height: Some(3000.0),
        }
    }

    fn base_layout() -> LayoutTreeSnapshot {
        LayoutTreeSnapshot {
            node_index: Vec::new(),
            styles: Vec::new(),
            bounds: Vec::new(),
            text: Vec::new(),
            stacking_contexts: RareBooleanData { index: Vec::new() },
            paint_orders: None,
            offset_rects: None,
            scroll_rects: None,
            client_rects: None,
            blended_background_colors: None,
            text_color_opacities: None,
        }
    }

    #[test]
    fn scrollable_page_uses_visual_viewport_not_content_height_and_scans_iframe() {
        let strings = vec![
            String::new(),
            "INPUT".to_owned(),
            "type".to_owned(),
            "password".to_owned(),
            "IFRAME".to_owned(),
            "10px".to_owned(),
            "read-only".to_owned(),
        ];
        // Main doc: tall 3000px page scrolled to y=1000, with an iframe at y=1100
        // (border 4px + padding 10px -> content starts at y=1114).
        let mut main_layout = base_layout();
        main_layout.node_index = vec![0];
        main_layout.bounds = vec![vec![50.0, 1100.0, 428.0, 228.0]];
        main_layout.styles = vec![vec![6, 5, 5]];
        main_layout.client_rects = Some(vec![vec![4.0, 4.0, 420.0, 220.0]]);
        let main_doc = DocumentSnapshot {
            scroll_offset_y: Some(1000.0),
            content_height: Some(3000.0),
            ..empty_doc(
                NodeTreeSnapshot {
                    node_name: Some(vec![4]),
                    attributes: Some(vec![vec![]]),
                    content_document_index: Some(RareIntegerData {
                        index: vec![0],
                        value: vec![1],
                    }),
                    ..NodeTreeSnapshot::default()
                },
                main_layout,
            )
        };

        // Child iframe doc: scrolled 200px internally, password input at y=250.
        let mut child_layout = base_layout();
        child_layout.node_index = vec![0];
        child_layout.bounds = vec![vec![20.0, 250.0, 180.0, 32.0]];
        let child_doc = DocumentSnapshot {
            scroll_offset_y: Some(200.0),
            ..empty_doc(
                NodeTreeSnapshot {
                    node_name: Some(vec![1]),
                    attributes: Some(vec![vec![2, 3]]),
                    ..NodeTreeSnapshot::default()
                },
                child_layout,
            )
        };

        let snapshot = CaptureSnapshotReturns {
            documents: vec![main_doc, child_doc],
            strings,
        };
        let viewport = ViewportGeometry::for_screenshot(1280.0, 720.0, 0.0, 1000.0);
        let boxes =
            extract_snapshot_boxes(&snapshot, viewport, None, &BTreeSet::new(), false).unwrap();
        assert_eq!(boxes.len(), 1);
        // Main iframe content starts at (50+4+10 = 64, 1100+4+10 - 1000 = 114).
        // Child password box at (20, 250-200 = 50) -> (84, 164), viewport 1280x720 (NOT 3000!).
        assert!((boxes[0].x - 84.0).abs() < 0.01, "{:?}", boxes[0]);
        assert!((boxes[0].y - 164.0).abs() < 0.01, "{:?}", boxes[0]);
        assert!((boxes[0].width - 180.0).abs() < 0.01);
        assert!((boxes[0].height - 32.0).abs() < 0.01);
        assert!((boxes[0].viewport_width - 1280.0).abs() < 0.01);
        assert!((boxes[0].viewport_height - 720.0).abs() < 0.01);
    }

    #[test]
    fn multiline_wrapped_inline_contenteditable_emits_all_text_box_lines() {
        let strings = vec![
            String::new(),
            "SPAN".to_owned(),
            "contenteditable".to_owned(),
            "true".to_owned(),
            "#text".to_owned(),
            "line one line two line three".to_owned(),
        ];
        let mut layout = base_layout();
        layout.node_index = vec![0, 1];
        layout.bounds = vec![vec![10.0, 20.0, 100.0, 60.0], vec![10.0, 20.0, 100.0, 60.0]];
        let mut doc = empty_doc(
            NodeTreeSnapshot {
                parent_index: Some(vec![-1, 0]),
                node_name: Some(vec![1, 4]),
                node_value: Some(vec![0, 5]),
                attributes: Some(vec![vec![2, 3], vec![]]),
                ..NodeTreeSnapshot::default()
            },
            layout,
        );
        doc.text_boxes = TextBoxSnapshot {
            layout_index: vec![1, 1, 1],
            bounds: vec![
                vec![10.0, 20.0, 90.0, 18.0],
                vec![10.0, 40.0, 85.0, 18.0],
                vec![10.0, 60.0, 95.0, 18.0],
            ],
            start: vec![0, 9, 18],
            length: vec![8, 8, 10],
        };
        let snapshot = CaptureSnapshotReturns {
            documents: vec![doc],
            strings,
        };
        let viewport = ViewportGeometry::for_screenshot(800.0, 600.0, 0.0, 0.0);
        let boxes =
            extract_snapshot_boxes(&snapshot, viewport, None, &BTreeSet::new(), true).unwrap();
        // Includes all 3 individual text lines (y=20, 40, 60).
        assert!(
            boxes
                .iter()
                .any(|b| (b.y - 20.0).abs() < 0.01 && (b.height - 18.0).abs() < 0.01)
        );
        assert!(
            boxes
                .iter()
                .any(|b| (b.y - 40.0).abs() < 0.01 && (b.height - 18.0).abs() < 0.01)
        );
        assert!(
            boxes
                .iter()
                .any(|b| (b.y - 60.0).abs() < 0.01 && (b.height - 18.0).abs() < 0.01)
        );
    }

    #[test]
    fn unplaced_subframe_with_password_fails_closed() {
        let strings = vec![
            String::new(),
            "BODY".to_owned(),
            "INPUT".to_owned(),
            "type".to_owned(),
            "password".to_owned(),
        ];
        let main_doc = empty_doc(
            NodeTreeSnapshot {
                node_name: Some(vec![1]),
                ..NodeTreeSnapshot::default()
            },
            base_layout(),
        );
        let mut child_layout = base_layout();
        child_layout.node_index = vec![0];
        child_layout.bounds = vec![vec![10.0, 10.0, 100.0, 30.0]];
        let orphan_child = empty_doc(
            NodeTreeSnapshot {
                node_name: Some(vec![2]),
                attributes: Some(vec![vec![3, 4]]),
                ..NodeTreeSnapshot::default()
            },
            child_layout,
        );
        let snapshot = CaptureSnapshotReturns {
            documents: vec![main_doc, orphan_child],
            strings,
        };
        let viewport = ViewportGeometry::for_screenshot(800.0, 600.0, 0.0, 0.0);
        let err =
            extract_snapshot_boxes(&snapshot, viewport, None, &BTreeSet::new(), false).unwrap_err();
        assert!(err.contains("unplaced subframe"), "{err}");
    }

    #[test]
    fn design_mode_computed_user_modify_and_tracked_secret_node_are_detected() {
        let strings = vec![
            String::new(),
            "P".to_owned(),
            "#text".to_owned(),
            "typed in design mode".to_owned(),
            "read-write".to_owned(),
            "INPUT".to_owned(),
            "type".to_owned(),
            "text".to_owned(),
        ];
        let mut layout = base_layout();
        layout.node_index = vec![0, 1, 2];
        layout.bounds = vec![
            vec![10.0, 10.0, 200.0, 24.0],
            vec![10.0, 10.0, 200.0, 24.0],
            vec![10.0, 80.0, 220.0, 32.0],
        ];
        layout.styles = vec![vec![4], vec![4], vec![0]];
        let doc = empty_doc(
            NodeTreeSnapshot {
                parent_index: Some(vec![-1, 0, -1]),
                node_name: Some(vec![1, 2, 5]),
                node_value: Some(vec![0, 3, 0]),
                backend_node_id: Some(vec![10, 11, 77]),
                attributes: Some(vec![vec![], vec![], vec![6, 7]]),
                ..NodeTreeSnapshot::default()
            },
            layout,
        );
        let snapshot = CaptureSnapshotReturns {
            documents: vec![doc],
            strings,
        };
        let secrets = BTreeSet::from([77]);
        let viewport = ViewportGeometry::for_screenshot(800.0, 600.0, 0.0, 0.0);

        // Live view mode (`include_typed_input = false`): blanks ONLY tracked secret node 77!
        assert!(snapshot_has_sensitive_nodes(&snapshot, &secrets, false));
        let live_boxes =
            extract_snapshot_boxes(&snapshot, viewport, None, &secrets, false).unwrap();
        assert_eq!(live_boxes.len(), 1);
        assert!((live_boxes[0].y - 80.0).abs() < 0.01);

        // Trace mode (`include_typed_input = true`): blanks BOTH tracked secret AND designMode text!
        let trace_boxes =
            extract_snapshot_boxes(&snapshot, viewport, None, &secrets, true).unwrap();
        assert!(trace_boxes.iter().any(|b| (b.y - 10.0).abs() < 0.01));
        assert!(trace_boxes.iter().any(|b| (b.y - 80.0).abs() < 0.01));
    }

    #[test]
    fn empty_input_with_ua_shadow_placeholder_is_not_masked_as_typed_input() {
        let strings = vec![
            String::new(),
            "INPUT".to_owned(),
            "#document-fragment".to_owned(),
            "#text".to_owned(),
            "Enter email".to_owned(),
            "user-agent".to_owned(),
            "read-write-plaintext-only".to_owned(),
        ];
        let mut layout = base_layout();
        layout.node_index = vec![0, 2];
        layout.bounds = vec![vec![10.0, 10.0, 200.0, 30.0], vec![12.0, 12.0, 100.0, 20.0]];
        layout.styles = vec![vec![6], vec![6]];
        let doc = empty_doc(
            NodeTreeSnapshot {
                parent_index: Some(vec![-1, 0, 1]),
                node_name: Some(vec![1, 2, 3]),
                node_value: Some(vec![0, 0, 4]),
                shadow_root_type: Some(RareStringData {
                    index: vec![1],
                    value: vec![5],
                }),
                input_value: Some(RareStringData {
                    index: vec![0],
                    value: vec![0],
                }),
                ..NodeTreeSnapshot::default()
            },
            layout,
        );
        let snapshot = CaptureSnapshotReturns {
            documents: vec![doc],
            strings,
        };
        assert!(!snapshot_has_sensitive_nodes(
            &snapshot,
            &BTreeSet::new(),
            true
        ));
    }
}
