//! Guard support for closed author shadow roots and cross-origin out-of-process
//! iframes (OOPIFs) over CDP (spec `#4190`, `#4227` / `#726`, `#3286`).
//!
//! Per-document [`ClosedRootsStatus`] caching probes each document once with
//! `DOM.getDocument(depth: -1, pierce: true)` so subsequent reads on normal
//! documents (zero closed roots) add zero extra CDP commands (`C2.commands == 1`),
//! while documents holding closed author shadow roots resolve each root once
//! per isolated world via `DOM.resolveNode` and keep steady-state reads within
//! `C2.closed_root_commands <= 3`. Dynamically attached closed roots trigger a
//! targeted re-probe, and child frames / OOPIFs are probed on fallback. The
//! page's main world is never modified (`element.shadowRoot` remains `null` and
//! `attachShadow` remains native), and user-agent shadow roots and inert
//! `<template>` content are skipped (ADR 0121).

use std::collections::BTreeMap;

use goodfetch_cdp::generated::{dom, input, page, runtime};
use goodfetch_engine::CallError;
use goodfetch_engine::sync::{AtomicU64, Ordering};

use super::{CdpPage, TargetSession};
use crate::errors::Call;
use crate::page_worlds::{ChildFramesStatus, ClosedRootWorld, ClosedRootsStatus};

/// Monotonic counter minting a unique per-call CDP `objectGroup` suffix so
/// concurrent `PageEvent::read` syncs on the same session never invalidate each
/// other's live `objectId`s via `Runtime.releaseObjectGroup`.
static NEXT_CLOSED_ROOTS_GROUP: AtomicU64 = AtomicU64::new(1);

fn next_closed_roots_object_group() -> String {
    let id = NEXT_CLOSED_ROOTS_GROUP.fetch_add(1, Ordering::Relaxed);
    format!("goodfetch-closed-roots-{id}")
}

/// Outcome of synchronizing closed author shadow roots in a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClosedRootsSync {
    /// Cached `ClosedRootsStatus::None` skipped `DOM.getDocument` (0 CDP commands).
    SkippedNone,
    /// `DOM.getDocument` ran on this call and found zero closed author shadow roots.
    ProbedNone,
    /// `DOM.getDocument` ran on this call, found at least one closed author
    /// shadow root, and ensured all discovered roots are registered in the
    /// target isolated world.
    Present,
}

impl ClosedRootsSync {
    /// Whether the frame's document holds at least one closed author shadow root.
    pub(crate) const fn is_present(self) -> bool {
        matches!(self, Self::Present)
    }

    /// Whether `DOM.getDocument` actually ran on this call (so a caller must
    /// not run a second `force: true` sync on the same check).
    pub(crate) const fn probed(self) -> bool {
        !matches!(self, Self::SkippedNone)
    }
}

/// Registers one or more resolved closed `ShadowRoot`s (`this` plus any
/// trailing `arguments`) on their respective `.host` elements inside an
/// isolated world's `WeakMap`.
const REGISTER_CLOSED_ROOTS: &str = "function() { \
    const key = Symbol.for('goodfetch.guard.closedRoots'); \
    const map = (globalThis[key] ??= new WeakMap()); \
    if (this && this.host) map.set(this.host, this); \
    for (let i = 0; i < arguments.length; i += 1) { \
        const root = arguments[i]; \
        if (root && root.host) map.set(root.host, root); \
    } \
}";

/// A child frame (same-origin iframe or cross-origin OOPIF) reachable by the
/// guard, along with the parent `(session, frame_id)` chain needed to translate
/// frame-local viewport coordinates into main-page viewport coordinates.
#[derive(Clone, Debug)]
pub(crate) struct ChildFrameTarget {
    /// CDP target session owning this frame (main session for same-origin
    /// iframes; the OOPIF's own flat session for cross-origin iframes).
    pub(crate) session: TargetSession,
    /// CDP frame ID inside `session`.
    pub(crate) frame_id: String,
    /// Ancestor chain from outermost to innermost `(parent_session, child_frame_id)`
    /// for summing `DOM.getFrameOwner` + `DOM.getBoxModel` offsets.
    pub(crate) owner_chain: Vec<(TargetSession, String)>,
}

impl CdpPage {
    /// Discovers closed author shadow roots in the page's main document and
    /// registers any unregistered ones in the guard's isolated world `context`.
    ///
    /// When `force` is `false` and the document was already probed with zero
    /// closed roots, sends zero CDP commands (`C2.commands == 1`). When closed
    /// roots are already registered in `context`, sends only one
    /// `DOM.getDocument(depth: -1, pierce: true)` (`C2.closed_root_commands <= 3`).
    pub(crate) async fn sync_main_closed_shadow_roots(
        &self,
        context: i64,
        force: bool,
    ) -> ClosedRootsSync {
        let frame_id = self.main_frame().to_owned();
        self.sync_closed_shadow_roots_in(None, &frame_id, ClosedRootWorld::Guard, context, force)
            .await
    }

    /// Discovers closed author shadow roots in the page's main document and
    /// registers any unregistered ones in the page-functions isolated world
    /// `context`.
    pub(crate) async fn sync_main_page_function_closed_shadow_roots(
        &self,
        context: i64,
        force: bool,
    ) -> ClosedRootsSync {
        let frame_id = self.main_frame().to_owned();
        self.sync_closed_shadow_roots_in(
            None,
            &frame_id,
            ClosedRootWorld::PageFunction,
            context,
            force,
        )
        .await
    }

    /// Discovers closed author shadow roots in `(session, frame_id)` via
    /// `DOM.getDocument(depth: -1, pierce: true)` and registers any
    /// unregistered ones in the guard's isolated world `context` via
    /// `DOM.resolveNode`. Never modifies the page's main world and skips
    /// user-agent shadow roots and inert `<template>` content.
    pub(crate) async fn sync_closed_shadow_roots(
        &self,
        session: &TargetSession,
        frame_id: &str,
        context: i64,
        force: bool,
    ) -> ClosedRootsSync {
        self.sync_closed_shadow_roots_in(
            Some(session),
            frame_id,
            ClosedRootWorld::Guard,
            context,
            force,
        )
        .await
    }

    /// Probes the main document once (or when `force` is `true`) to learn
    /// whether it holds any closed author shadow roots without resolving them
    /// into a world.
    pub(crate) async fn probe_main_closed_shadow_roots(&self, force: bool) -> bool {
        let frame_id = self.main_frame();
        let worlds = self.page.worlds();
        let (status, generation) = worlds.closed_roots_status(None, frame_id);
        if !force {
            match status {
                ClosedRootsStatus::None => return false,
                ClosedRootsStatus::Present => return true,
                ClosedRootsStatus::Unknown => {}
            }
        }
        let Ok(doc) = self
            .page
            .command_target(
                None,
                &dom::GetDocumentParams {
                    depth: Some(-1),
                    pierce: Some(true),
                },
            )
            .await
        else {
            return status == ClosedRootsStatus::Present;
        };
        let mut root_ids = Vec::new();
        collect_closed_shadow_roots(&doc.root, &mut root_ids);
        let present = !root_ids.is_empty();
        worlds.record_closed_roots_status(None, frame_id, generation, present);
        worlds.record_main_child_frames_status(
            frame_id,
            generation,
            has_child_frame_nodes(&doc.root),
        );
        present
    }

    /// Whether the main document's closed-shadow-root cache currently holds
    /// `ClosedRootsStatus::None` (probed and found empty).
    pub(crate) fn main_closed_roots_cached_none(&self) -> bool {
        self.page
            .worlds()
            .closed_roots_status(None, self.main_frame())
            .0
            == ClosedRootsStatus::None
    }

    /// Whether the page's current main document might hold any child frames
    /// (same-origin iframes or OOPIFs). Returns `false` with zero CDP commands
    /// once the document was probed with zero child frames and no
    /// `Page.frameAttached` or OOPIF attach has arrived since.
    pub(crate) fn may_have_child_frames(&self) -> bool {
        let worlds = self.page.worlds();
        if !worlds.oopifs().is_empty() {
            return true;
        }
        let (status, _) = worlds.main_child_frames_status(self.main_frame());
        status != ChildFramesStatus::None
    }

    /// Whether child frames (same-origin iframes or OOPIFs) are positively
    /// known to exist in the main document, used to reserve check-slice
    /// headroom before a child-frame probe without shortening slices on
    /// single-frame documents.
    pub(crate) fn has_known_child_frames(&self) -> bool {
        let worlds = self.page.worlds();
        if !worlds.oopifs().is_empty() {
            return true;
        }
        let (status, _) = worlds.main_child_frames_status(self.main_frame());
        status == ChildFramesStatus::Present
    }

    async fn sync_closed_shadow_roots_in(
        &self,
        target: Option<&TargetSession>,
        frame_id: &str,
        world: ClosedRootWorld,
        context: i64,
        force: bool,
    ) -> ClosedRootsSync {
        let session_key = target.map(|session| session.0.as_str());
        let worlds = self.page.worlds();
        let (status, generation) = worlds.closed_roots_status(session_key, frame_id);
        if !force && status == ClosedRootsStatus::None {
            return ClosedRootsSync::SkippedNone;
        }

        let Ok(doc) = self
            .page
            .command_target(
                target,
                &dom::GetDocumentParams {
                    depth: Some(-1),
                    pierce: Some(true),
                },
            )
            .await
        else {
            return ClosedRootsSync::ProbedNone;
        };

        let root_node = match target {
            None => {
                worlds.record_main_child_frames_status(
                    frame_id,
                    generation,
                    has_child_frame_nodes(&doc.root),
                );
                &doc.root
            }
            Some(session) if session.0 == worlds.main_session() => {
                if frame_id == self.main_frame() {
                    &doc.root
                } else {
                    // Same-origin child frame in the main session: if it
                    // detached before `DOM.getDocument`, never fall back to
                    // the main document's root.
                    let Some(found) = find_frame_document(&doc.root, frame_id) else {
                        return ClosedRootsSync::ProbedNone;
                    };
                    found
                }
            }
            Some(_) => {
                // Out-of-process iframe session: match a nested same-origin
                // child frame if present, or fall back to `&doc.root` only
                // when targeting the OOPIF's own root document.
                if let Some(found) = find_frame_document(&doc.root, frame_id) {
                    found
                } else if doc.root.frame_id.as_deref().is_none_or(|id| id == frame_id) {
                    &doc.root
                } else {
                    return ClosedRootsSync::ProbedNone;
                }
            }
        };

        let mut root_ids = Vec::new();
        collect_closed_shadow_roots(root_node, &mut root_ids);
        let present = !root_ids.is_empty();
        worlds.record_closed_roots_status(session_key, frame_id, generation, present);
        if !present {
            return ClosedRootsSync::ProbedNone;
        }

        let missing =
            worlds.unregistered_closed_roots(session_key, frame_id, world, context, &root_ids);
        if !missing.is_empty() {
            self.register_closed_shadow_roots(
                target, frame_id, world, context, generation, &missing,
            )
            .await;
        }

        ClosedRootsSync::Present
    }

    async fn register_closed_shadow_roots(
        &self,
        target: Option<&TargetSession>,
        frame_id: &str,
        world: ClosedRootWorld,
        context: i64,
        generation: crate::page_worlds::WorldGeneration,
        missing: &[i64],
    ) {
        let object_group = next_closed_roots_object_group();
        let mut resolved_ids = Vec::with_capacity(missing.len());
        let mut resolved_objects = Vec::with_capacity(missing.len());
        for &root_backend_id in missing {
            if let Ok(resolved) = self
                .page
                .command_target(
                    target,
                    &dom::ResolveNodeParams {
                        node_id: None,
                        backend_node_id: Some(root_backend_id),
                        object_group: Some(object_group.clone()),
                        execution_context_id: Some(context),
                    },
                )
                .await
                && let Some(object_id) = resolved.object.object_id
            {
                resolved_ids.push(root_backend_id);
                resolved_objects.push(object_id);
            }
        }

        let Some((first_object, rest_objects)) = resolved_objects.split_first() else {
            return;
        };
        let extra_args = (!rest_objects.is_empty()).then(|| {
            rest_objects
                .iter()
                .map(|object_id| runtime::CallArgument {
                    value: None,
                    unserializable_value: None,
                    object_id: Some(object_id.clone()),
                })
                .collect()
        });
        let called = self
            .page
            .command_target(
                target,
                &runtime::CallFunctionOnParams {
                    function_declaration: REGISTER_CLOSED_ROOTS.to_owned(),
                    object_id: Some(first_object.clone()),
                    arguments: extra_args,
                    silent: Some(true),
                    return_by_value: Some(true),
                    generate_preview: None,
                    user_gesture: None,
                    await_promise: None,
                    execution_context_id: None,
                    object_group: None,
                    throw_on_side_effect: None,
                    unique_context_id: None,
                    serialization_options: None,
                },
            )
            .await;
        let _ = self
            .page
            .command_target(target, &runtime::ReleaseObjectGroupParams { object_group })
            .await;
        if called.is_ok() {
            let session_key = target.map(|session| session.0.as_str());
            self.page.worlds().mark_closed_roots_registered(
                session_key,
                frame_id,
                world,
                context,
                generation,
                &resolved_ids,
            );
        }
    }

    /// Lists all child frames currently attached to the page: both same-origin
    /// subframes in the main session's frame tree and cross-origin OOPIFs
    /// tracked in [`PageWorlds`].
    pub(crate) async fn child_frames(&self) -> Vec<ChildFrameTarget> {
        if !self.may_have_child_frames() {
            return Vec::new();
        }
        let worlds = self.page.worlds();
        let (_, generation) = worlds.main_child_frames_status(self.main_frame());
        let oopifs = worlds.oopifs();
        let mut oopif_map: BTreeMap<String, OopifInfo> = BTreeMap::new();
        for entry in &oopifs {
            let child_session = TargetSession(entry.session.clone());
            let parent_session = TargetSession(entry.parent.clone());
            // Query the OOPIF's frame tree once (root frame ID + nested child
            // frames); fall back to its target ID when the query fails.
            let (frame_id, child_frames) = self
                .page
                .command_on(&child_session, &page::GetFrameTreeParams {})
                .await
                .map_or_else(
                    |_| (entry.target.clone(), None),
                    |tree| (tree.frame_tree.frame.id, tree.frame_tree.child_frames),
                );
            oopif_map.insert(
                entry.session.clone(),
                OopifInfo {
                    child_session,
                    parent_session,
                    frame_id,
                    child_frames,
                },
            );
        }

        let mut targets = Vec::new();
        let oopif_frame_ids: std::collections::BTreeSet<&str> = oopif_map
            .values()
            .map(|info| info.frame_id.as_str())
            .collect();

        // 1. Same-origin child frames in the main session's frame tree.
        if let Ok((main_session, frame_tree)) = self.page.main_frame_tree().await
            && let Some(children) = &frame_tree.child_frames
        {
            for child in children {
                collect_same_origin_children(
                    &main_session,
                    child,
                    &[],
                    &oopif_frame_ids,
                    &mut targets,
                );
            }
        }

        // 2. Cross-origin OOPIFs (and any nested same-origin frames inside them).
        for (session_key, info) in &oopif_map {
            let owner_chain = build_oopif_owner_chain(session_key, &oopif_map);
            targets.push(ChildFrameTarget {
                session: info.child_session.clone(),
                frame_id: info.frame_id.clone(),
                owner_chain: owner_chain.clone(),
            });
            if let Some(children) = &info.child_frames {
                for child in children {
                    collect_same_origin_children(
                        &info.child_session,
                        child,
                        &owner_chain,
                        &oopif_frame_ids,
                        &mut targets,
                    );
                }
            }
        }

        worlds.record_main_child_frames_status(self.main_frame(), generation, !targets.is_empty());
        targets
    }

    /// Computes the cumulative `(x, y)` viewport offset of a child frame in the
    /// main page's viewport by summing `DOM.getFrameOwner` + `DOM.getBoxModel`
    /// across its ancestor chain.
    pub(crate) async fn child_frame_offset(
        &self,
        owner_chain: &[(TargetSession, String)],
    ) -> Option<(f64, f64)> {
        let mut total_x = 0.0;
        let mut total_y = 0.0;
        for (parent_session, frame_id) in owner_chain {
            let (ox, oy) = self
                .frame_owner_origin((parent_session, frame_id))
                .await
                .ok()?;
            total_x += ox;
            total_y += oy;
        }
        Some((total_x, total_y))
    }

    /// Sends `Input.insertText` on `session` (the main page session or an OOPIF
    /// session), within `call`'s deadline and raising `call`'s codes (ADR 0127).
    pub(crate) async fn insert_text_on(
        &self,
        session: &TargetSession,
        text: &str,
        call: &Call,
    ) -> Result<(), CallError> {
        self.page
            .command_for_on(
                session,
                &input::InsertTextParams {
                    text: text.to_owned(),
                },
                call,
            )
            .await
            .map(drop)
    }
}

fn find_frame_document<'a>(node: &'a dom::Node, frame_id: &str) -> Option<&'a dom::Node> {
    if node.frame_id.as_deref() == Some(frame_id)
        && let Some(content) = node.content_document.as_deref()
    {
        return Some(content);
    }
    if let Some(roots) = &node.shadow_roots {
        for root in roots {
            if matches!(root.shadow_root_type, Some(dom::ShadowRootType::UserAgent)) {
                continue;
            }
            if let Some(found) = find_frame_document(root, frame_id) {
                return Some(found);
            }
        }
    }
    if let Some(children) = &node.children {
        for child in children {
            if let Some(found) = find_frame_document(child, frame_id) {
                return Some(found);
            }
        }
    }
    if let Some(content) = node.content_document.as_deref()
        && let Some(found) = find_frame_document(content, frame_id)
    {
        return Some(found);
    }
    None
}

fn has_child_frame_nodes(node: &dom::Node) -> bool {
    if node.content_document.is_some()
        || node.local_name.eq_ignore_ascii_case("iframe")
        || node.local_name.eq_ignore_ascii_case("frame")
    {
        return true;
    }
    if let Some(roots) = &node.shadow_roots {
        for root in roots {
            if matches!(root.shadow_root_type, Some(dom::ShadowRootType::UserAgent)) {
                continue;
            }
            if has_child_frame_nodes(root) {
                return true;
            }
        }
    }
    if let Some(children) = &node.children {
        for child in children {
            if has_child_frame_nodes(child) {
                return true;
            }
        }
    }
    false
}

fn collect_closed_shadow_roots(node: &dom::Node, out: &mut Vec<i64>) {
    if let Some(roots) = &node.shadow_roots {
        for root in roots {
            if matches!(root.shadow_root_type, Some(dom::ShadowRootType::UserAgent)) {
                continue;
            }
            if matches!(root.shadow_root_type, Some(dom::ShadowRootType::Closed)) {
                out.push(root.backend_node_id);
            }
            collect_closed_shadow_roots(root, out);
        }
    }
    if let Some(children) = &node.children {
        for child in children {
            collect_closed_shadow_roots(child, out);
        }
    }
    // `<template>` content stays inert (ADR 0121); declarative closed shadow
    // roots (`<template shadowrootmode="closed">`) are already attached in the
    // host element's `shadow_roots` by Chromium's HTML parser.
}

fn collect_same_origin_children(
    session: &TargetSession,
    tree: &page::FrameTree,
    prefix: &[(TargetSession, String)],
    oopif_frame_ids: &std::collections::BTreeSet<&str>,
    out: &mut Vec<ChildFrameTarget>,
) {
    let frame_id = tree.frame.id.clone();
    if oopif_frame_ids.contains(frame_id.as_str()) {
        return;
    }
    let mut chain = prefix.to_vec();
    chain.push((session.clone(), frame_id.clone()));
    out.push(ChildFrameTarget {
        session: session.clone(),
        frame_id,
        owner_chain: chain.clone(),
    });
    if let Some(children) = &tree.child_frames {
        for child in children {
            collect_same_origin_children(session, child, &chain, oopif_frame_ids, out);
        }
    }
}

struct OopifInfo {
    child_session: TargetSession,
    parent_session: TargetSession,
    frame_id: String,
    child_frames: Option<Vec<page::FrameTree>>,
}

fn build_oopif_owner_chain(
    session_key: &str,
    oopifs: &BTreeMap<String, OopifInfo>,
) -> Vec<(TargetSession, String)> {
    let mut chain = Vec::new();
    let mut current = session_key;
    let mut guard = 0;
    while let Some(info) = oopifs.get(current) {
        chain.push((info.parent_session.clone(), info.frame_id.clone()));
        guard += 1;
        if guard > 16 || !oopifs.contains_key(&info.parent_session.0) {
            break;
        }
        current = info.parent_session.0.as_str();
    }
    chain.reverse();
    chain
}

#[cfg(test)]
mod tests {
    use goodfetch_cdp::generated::dom;

    use super::{collect_closed_shadow_roots, find_frame_document};

    /// Collects closed author shadow roots (including those nested inside open
    /// or closed roots) while skipping user-agent shadow roots, inert
    /// `<template>` content, and child-frame `contentDocument`s (ADR 0121).
    #[test]
    fn collect_closed_shadow_roots_skips_user_agent_inert_templates_and_child_documents() {
        let doc: dom::Node = serde_json::from_str(
            r##"{
                "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document", "localName": "", "nodeValue": "",
                "children": [
                    {
                        "nodeId": 2, "backendNodeId": 2, "nodeType": 1, "nodeName": "INPUT", "localName": "input", "nodeValue": "",
                        "shadowRoots": [{
                            "nodeId": 3, "backendNodeId": 300, "nodeType": 11, "nodeName": "#document-fragment", "localName": "", "nodeValue": "",
                            "shadowRootType": "user-agent",
                            "children": [{
                                "nodeId": 4, "backendNodeId": 301, "nodeType": 1, "nodeName": "DIV", "localName": "div", "nodeValue": "",
                                "shadowRoots": [{ "nodeId": 5, "backendNodeId": 302, "nodeType": 11, "nodeName": "#document-fragment", "localName": "", "nodeValue": "", "shadowRootType": "closed" }]
                            }]
                        }]
                    },
                    {
                        "nodeId": 6, "backendNodeId": 6, "nodeType": 1, "nodeName": "DIV", "localName": "div", "nodeValue": "",
                        "shadowRoots": [{
                            "nodeId": 7, "backendNodeId": 100, "nodeType": 11, "nodeName": "#document-fragment", "localName": "", "nodeValue": "",
                            "shadowRootType": "closed",
                            "children": [{
                                "nodeId": 8, "backendNodeId": 8, "nodeType": 1, "nodeName": "DIV", "localName": "div", "nodeValue": "",
                                "shadowRoots": [{ "nodeId": 9, "backendNodeId": 101, "nodeType": 11, "nodeName": "#document-fragment", "localName": "", "nodeValue": "", "shadowRootType": "closed" }]
                            }]
                        }]
                    },
                    {
                        "nodeId": 10, "backendNodeId": 10, "nodeType": 1, "nodeName": "DIV", "localName": "div", "nodeValue": "",
                        "shadowRoots": [{
                            "nodeId": 11, "backendNodeId": 200, "nodeType": 11, "nodeName": "#document-fragment", "localName": "", "nodeValue": "",
                            "shadowRootType": "open",
                            "children": [{
                                "nodeId": 12, "backendNodeId": 12, "nodeType": 1, "nodeName": "DIV", "localName": "div", "nodeValue": "",
                                "shadowRoots": [{ "nodeId": 13, "backendNodeId": 201, "nodeType": 11, "nodeName": "#document-fragment", "localName": "", "nodeValue": "", "shadowRootType": "closed" }]
                            }]
                        }]
                    },
                    {
                        "nodeId": 14, "backendNodeId": 14, "nodeType": 1, "nodeName": "TEMPLATE", "localName": "template", "nodeValue": "",
                        "templateContent": {
                            "nodeId": 15, "backendNodeId": 15, "nodeType": 11, "nodeName": "#document-fragment", "localName": "", "nodeValue": "",
                            "children": [{
                                "nodeId": 16, "backendNodeId": 16, "nodeType": 1, "nodeName": "DIV", "localName": "div", "nodeValue": "",
                                "shadowRoots": [{ "nodeId": 17, "backendNodeId": 400, "nodeType": 11, "nodeName": "#document-fragment", "localName": "", "nodeValue": "", "shadowRootType": "closed" }]
                            }]
                        }
                    },
                    {
                        "nodeId": 18, "backendNodeId": 18, "nodeType": 1, "nodeName": "IFRAME", "localName": "iframe", "nodeValue": "",
                        "frameId": "child-frame",
                        "contentDocument": {
                            "nodeId": 19, "backendNodeId": 19, "nodeType": 9, "nodeName": "#document", "localName": "", "nodeValue": "",
                            "children": [{
                                "nodeId": 20, "backendNodeId": 20, "nodeType": 1, "nodeName": "DIV", "localName": "div", "nodeValue": "",
                                "shadowRoots": [{ "nodeId": 21, "backendNodeId": 500, "nodeType": 11, "nodeName": "#document-fragment", "localName": "", "nodeValue": "", "shadowRootType": "closed" }]
                            }]
                        }
                    }
                ]
            }"##,
        )
        .expect("valid dom::Node fixture");

        let mut main_roots = Vec::new();
        collect_closed_shadow_roots(&doc, &mut main_roots);
        assert_eq!(main_roots, vec![100, 101, 201]);

        let child_doc = find_frame_document(&doc, "child-frame").expect("child frame document");
        let mut child_roots = Vec::new();
        collect_closed_shadow_roots(child_doc, &mut child_roots);
        assert_eq!(child_roots, vec![500]);
    }
}
