//! CDP snapshot primitive for Step 4 Challenge handover verification
//! (ADR 0033; ticket #4400).
//!
//! Captures the full frame tree (main target plus every attached out-of-process
//! iframe target) alongside `DOM.getDocument(depth: -1, pierce: true)` on the
//! main target and every attached OOPIF target (ordered by root `frame_id`),
//! covering light DOM, open and closed author shadow roots, `<template>`
//! contents, and same-origin `<iframe>`/`<frame>`/`<object>`/`<embed>`
//! `contentDocument` trees across process boundaries.
//!
//! Never enables `DOM`, never calls `DOM.resolveNode`, never mutates
//! `ClosedShadowCache`, and runs exclusively inside Step 4 (zero counted work
//! on Shared paths `C2` and `C4` when `challenge.solver` is unset or on
//! non-challenged navigations).

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_cdp::generated::{dom, page};
use goodfetch_cdp::{Failure, Refusal};
use goodfetch_engine::CallError;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use sha2::{Digest as _, Sha256};

use super::{CdpPage, TargetSession};
use crate::errors::Call;

/// DOM `Node.ELEMENT_NODE`.
const ELEMENT_NODE: i64 = 1;
/// DOM `Node.TEXT_NODE`.
const TEXT_NODE: i64 = 3;
/// DOM `Node.CDATA_SECTION_NODE`.
const CDATA_SECTION_NODE: i64 = 4;

/// Full browser-side snapshot of a challenged page: main frame, every
/// descendant frame (same-origin, opaque-origin `data:`, and OOPIF), live
/// non-main descendant frame targets ordered by `frame_id` for per-frame guard
/// reads, and a pierced DOM digest and reload structure covering both the main
/// target and every attached OOPIF target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChallengePageSnapshot {
    /// Main-frame URL (`unreachable_url`, else `url + url_fragment` when
    /// non-empty, else `url`).
    pub(crate) url: String,
    /// Main-frame `loaderId` when non-empty.
    pub(crate) loader: Option<String>,
    /// Every descendant frame across the main target and attached OOPIFs,
    /// keyed by `frame_id`.
    pub(crate) child_frames: BTreeMap<String, ChildFrameSnapshot>,
    /// Every non-main descendant frame target (in-process child frames from
    /// `main_tree.child_frames`, including opaque-origin `data:` iframes, plus
    /// every attached OOPIF root and its in-process descendants), ordered by
    /// `frame_id`, used for per-frame guard-world CSSOM, WAAPI, and visual
    /// reads.
    pub(crate) guard_frames: Vec<FrameSnapshotTarget>,
    /// Pierced DOM exact digest and reload-invariant structural summary across
    /// the main target and every attached OOPIF target.
    pub(crate) pierced_dom: PiercedDomSnapshot,
}

/// One live non-main descendant frame target captured during
/// [`CdpPage::challenge_page_snapshot`] paired with its owning CDP target
/// session (main session for in-process frames, or the OOPIF session for
/// out-of-process frames).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrameSnapshotTarget {
    pub(crate) session: TargetSession,
    pub(crate) frame_id: String,
    pub(crate) base_url: String,
}

/// One descendant frame (same-origin or OOPIF) captured from `Page.getFrameTree`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChildFrameSnapshot {
    pub(crate) frame_id: String,
    pub(crate) parent_id: Option<String>,
    pub(crate) url: String,
    pub(crate) loader: Option<String>,
}

/// Pierced DOM snapshot computed across `DOM.getDocument(depth: -1, pierce: true)`
/// on the main target and every attached OOPIF target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PiercedDomSnapshot {
    /// Deterministic SHA-256 over the full pierced DOM (excluding volatile
    /// `nodeId`/`backendNodeId`/`frameId` values and User-Agent shadow roots).
    pub(crate) exact_digest: [u8; 32],
    /// Structural and token-normalized text summary used across an engine
    /// reload of the fixed pre-Step-4 URL.
    pub(crate) reload_structure: PiercedReloadStructure,
}

/// Reload-invariant pierced DOM summary compared under
/// `RecheckMode::AfterEngineReload`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PiercedReloadStructure {
    pub(crate) closed_shadow_roots: u32,
    pub(crate) open_shadow_roots: u32,
    pub(crate) password_inputs: u32,
    pub(crate) forms: Vec<String>,
    pub(crate) editable_inputs: Vec<String>,
    pub(crate) embed_owners: Vec<String>,
    pub(crate) headings: Vec<String>,
    pub(crate) links: Vec<String>,
    pub(crate) body_landmarks: Vec<String>,
    pub(crate) normalized_text_digest: [u8; 32],
}

impl CdpPage {
    /// Captures the full frame tree (main target plus every attached OOPIF)
    /// and a pierced DOM snapshot via `DOM.getDocument(depth: -1, pierce: true)`
    /// on the main target and every attached OOPIF session (ordered by root
    /// `frame_id`) for Step 4 Challenge handover verification (ADR 0033).
    ///
    /// # Errors
    ///
    /// Returns the browser failure under `call`, or an internal protocol error
    /// if any attached OOPIF detaches mid-snapshot so Step 4 fails closed
    /// (`page_identity_unavailable`).
    pub(crate) async fn challenge_page_snapshot(
        &self,
        call: &Call,
    ) -> Result<ChallengePageSnapshot, CallError> {
        let (main_session, _) = self.page.main_document_key();
        let main_tree = self
            .page
            .command_for(&page::GetFrameTreeParams {}, call)
            .await?
            .frame_tree;
        let url = frame_url(&main_tree.frame);
        let loader = frame_loader(&main_tree.frame);

        let mut child_frames = BTreeMap::new();
        if let Some(children) = &main_tree.child_frames {
            for child in children {
                collect_frame_tree(child, &mut child_frames);
            }
        }

        let mut live_oopifs: Vec<(String, String, TargetSession, page::FrameTree)> = Vec::new();
        for entry in self.page.worlds().oopifs() {
            let session = TargetSession(entry.session);
            match self
                .page
                .command_on(&session, &page::GetFrameTreeParams {})
                .await
            {
                Ok(tree) => {
                    let root_frame_id = tree.frame_tree.frame.id.clone();
                    let root_url = frame_url(&tree.frame_tree.frame);
                    collect_frame_tree(&tree.frame_tree, &mut child_frames);
                    live_oopifs.push((root_frame_id, root_url, session, tree.frame_tree));
                }
                Err(Failure::Refused {
                    refusal: Refusal::TargetGone,
                    ..
                }) => return Err(oopif_detached_error()),
                Err(failure) => return Err(self.page.raised(call, &failure).await),
            }
        }
        live_oopifs.sort_by(|left, right| left.0.cmp(&right.0));
        live_oopifs.dedup_by(|left, right| left.0 == right.0);

        let doc = self
            .page
            .command_for(
                &dom::GetDocumentParams {
                    depth: Some(-1),
                    pierce: Some(true),
                },
                call,
            )
            .await?;

        let mut oopif_docs: Vec<(String, String, dom::Node)> =
            Vec::with_capacity(live_oopifs.len());
        for (frame_id, oopif_url, session, _) in &live_oopifs {
            match self
                .page
                .command_on(
                    session,
                    &dom::GetDocumentParams {
                        depth: Some(-1),
                        pierce: Some(true),
                    },
                )
                .await
            {
                Ok(oopif_doc) => {
                    oopif_docs.push((frame_id.clone(), oopif_url.clone(), oopif_doc.root));
                }
                Err(Failure::Refused {
                    refusal: Refusal::TargetGone,
                    ..
                }) => return Err(oopif_detached_error()),
                Err(failure) => return Err(self.page.raised(call, &failure).await),
            }
        }
        let oopif_inputs: Vec<(&str, &str, &dom::Node)> = oopif_docs
            .iter()
            .map(|(frame_id, oopif_url, root)| (frame_id.as_str(), oopif_url.as_str(), root))
            .collect();
        let pierced_dom = snapshot_pierced_dom_with_oopifs(&doc.root, &oopif_inputs);
        let guard_frames = collect_guard_frame_targets(&main_session, &main_tree, &live_oopifs);

        Ok(ChallengePageSnapshot {
            url,
            loader,
            child_frames,
            guard_frames,
            pierced_dom,
        })
    }
}

/// Collects every non-main descendant frame target paired with its owning CDP
/// target session: in-process child frames from `main_tree.child_frames`
/// (including opaque-origin `data:` iframes) under `main_session`, plus every
/// attached OOPIF root and its in-process descendants under that OOPIF's own
/// session. Ordered deterministically by `frame_id`.
fn collect_guard_frame_targets(
    main_session: &TargetSession,
    main_tree: &page::FrameTree,
    live_oopifs: &[(String, String, TargetSession, page::FrameTree)],
) -> Vec<FrameSnapshotTarget> {
    let oopif_roots: BTreeSet<&str> = live_oopifs
        .iter()
        .map(|(root_frame_id, _, _, _)| root_frame_id.as_str())
        .collect();
    let mut targets = BTreeMap::new();
    if let Some(children) = &main_tree.child_frames {
        for child in children {
            collect_descendant_targets(child, main_session, &oopif_roots, &mut targets);
        }
    }
    for (root_frame_id, root_url, session, tree) in live_oopifs {
        targets.insert(
            root_frame_id.clone(),
            FrameSnapshotTarget {
                session: session.clone(),
                frame_id: root_frame_id.clone(),
                base_url: strip_query_and_fragment(root_url).to_owned(),
            },
        );
        if let Some(children) = &tree.child_frames {
            for child in children {
                collect_descendant_targets(child, session, &oopif_roots, &mut targets);
            }
        }
    }
    targets.into_values().collect()
}

fn collect_descendant_targets(
    tree: &page::FrameTree,
    session: &TargetSession,
    oopif_roots: &BTreeSet<&str>,
    out: &mut BTreeMap<String, FrameSnapshotTarget>,
) {
    if oopif_roots.contains(tree.frame.id.as_str()) {
        return;
    }
    let url = frame_url(&tree.frame);
    out.insert(
        tree.frame.id.clone(),
        FrameSnapshotTarget {
            session: session.clone(),
            frame_id: tree.frame.id.clone(),
            base_url: strip_query_and_fragment(&url).to_owned(),
        },
    );
    if let Some(children) = &tree.child_frames {
        for child in children {
            collect_descendant_targets(child, session, oopif_roots, out);
        }
    }
}

fn oopif_detached_error() -> CallError {
    CallError::protocol(
        ProtocolFailure::InternalError,
        "an attached out-of-process child frame detached during challenge snapshot",
    )
}

fn frame_url(frame: &page::Frame) -> String {
    match &frame.unreachable_url {
        Some(unreachable) => unreachable.clone(),
        None => match &frame.url_fragment {
            Some(fragment) if !fragment.is_empty() => format!("{}{}", frame.url, fragment),
            _ => frame.url.clone(),
        },
    }
}

fn frame_loader(frame: &page::Frame) -> Option<String> {
    (!frame.loader_id.is_empty()).then(|| frame.loader_id.clone())
}

fn collect_frame_tree(tree: &page::FrameTree, out: &mut BTreeMap<String, ChildFrameSnapshot>) {
    let existing_parent = out
        .get(&tree.frame.id)
        .and_then(|existing| existing.parent_id.clone());
    let snapshot = ChildFrameSnapshot {
        frame_id: tree.frame.id.clone(),
        parent_id: tree.frame.parent_id.clone().or(existing_parent),
        url: frame_url(&tree.frame),
        loader: frame_loader(&tree.frame),
    };
    out.insert(tree.frame.id.clone(), snapshot);
    if let Some(children) = &tree.child_frames {
        for child in children {
            collect_frame_tree(child, out);
        }
    }
}

struct WalkState {
    exact: Sha256,
    text: Sha256,
    has_text_token: bool,
    structure: PiercedReloadStructure,
}

#[derive(Clone, Copy)]
struct WalkContext {
    in_main_document: bool,
    parent_is_main_body: bool,
    suppress_text: bool,
}

struct OopifPierced<'a> {
    frame_id: &'a str,
    url: &'a str,
    base_url: &'a str,
    exact_digest: [u8; 32],
    reload_structure: PiercedReloadStructure,
}

fn snapshot_pierced_dom_node(root: &dom::Node, in_main_document: bool) -> WalkState {
    let mut state = WalkState {
        exact: Sha256::new(),
        text: Sha256::new(),
        has_text_token: false,
        structure: PiercedReloadStructure::default(),
    };
    walk_node(
        root,
        WalkContext {
            in_main_document,
            parent_is_main_body: false,
            suppress_text: false,
        },
        &mut state,
    );
    state
}

fn snapshot_pierced_dom_with_oopifs(
    main_root: &dom::Node,
    oopifs: &[(&str, &str, &dom::Node)],
) -> PiercedDomSnapshot {
    let mut state = snapshot_pierced_dom_node(main_root, true);

    if !oopifs.is_empty() {
        let mut per_oopif: Vec<OopifPierced<'_>> = oopifs
            .iter()
            .map(|&(frame_id, url, root)| {
                let mut sub = snapshot_pierced_dom_node(root, false);
                sub.structure.normalized_text_digest = sub.text.finalize().into();
                OopifPierced {
                    frame_id,
                    url,
                    base_url: strip_query_and_fragment(url),
                    exact_digest: sub.exact.finalize().into(),
                    reload_structure: sub.structure,
                }
            })
            .collect();

        // `oopifs` is already ordered deterministically by root `frame_id`.
        for entry in &per_oopif {
            state.exact.update(b"OF");
            hash_str(&mut state.exact, entry.frame_id);
            hash_str(&mut state.exact, entry.url);
            state.exact.update(entry.exact_digest);
        }

        // Fold reload-invariant structure in `frame_id`-independent order so
        // an engine reload with freshly minted OOPIF frame IDs stays stable.
        per_oopif.sort_by(|left, right| {
            left.base_url.cmp(right.base_url).then_with(|| {
                left.reload_structure
                    .normalized_text_digest
                    .cmp(&right.reload_structure.normalized_text_digest)
            })
        });
        for entry in per_oopif {
            let sub = entry.reload_structure;
            state.structure.closed_shadow_roots = state
                .structure
                .closed_shadow_roots
                .saturating_add(sub.closed_shadow_roots);
            state.structure.open_shadow_roots = state
                .structure
                .open_shadow_roots
                .saturating_add(sub.open_shadow_roots);
            state.structure.password_inputs = state
                .structure
                .password_inputs
                .saturating_add(sub.password_inputs);
            state.structure.forms.extend(sub.forms);
            state.structure.editable_inputs.extend(sub.editable_inputs);
            state.structure.embed_owners.extend(sub.embed_owners);
            state.structure.headings.extend(sub.headings);
            state.structure.links.extend(sub.links);
            state.text.update(b"\x1fOF\x1f");
            hash_str(&mut state.text, entry.base_url);
            state.text.update(sub.normalized_text_digest);
        }
    }

    state.structure.normalized_text_digest = state.text.finalize().into();
    PiercedDomSnapshot {
        exact_digest: state.exact.finalize().into(),
        reload_structure: state.structure,
    }
}

fn walk_node(node: &dom::Node, ctx: WalkContext, state: &mut WalkState) {
    let tag = node.local_name.to_ascii_lowercase();
    hash_node_header(node, &tag, &mut state.exact);

    let is_element = node.node_type == ELEMENT_NODE;
    if is_element {
        record_element(node, &tag, ctx.parent_is_main_body, &mut state.structure);
    } else if (node.node_type == TEXT_NODE || node.node_type == CDATA_SECTION_NODE)
        && !ctx.suppress_text
    {
        feed_normalized_text(&node.node_value, &mut state.text, &mut state.has_text_token);
    }

    let child_suppress = ctx.suppress_text
        || (is_element && matches!(tag.as_str(), "script" | "style" | "noscript"));
    let is_main_body = ctx.in_main_document && is_element && tag == "body";

    state.exact.update(b"SR");
    if let Some(roots) = &node.shadow_roots {
        for root in roots {
            if matches!(root.shadow_root_type, Some(dom::ShadowRootType::UserAgent)) {
                continue;
            }
            match root.shadow_root_type {
                Some(dom::ShadowRootType::Closed) => {
                    state.structure.closed_shadow_roots =
                        state.structure.closed_shadow_roots.saturating_add(1);
                }
                Some(dom::ShadowRootType::Open) => {
                    state.structure.open_shadow_roots =
                        state.structure.open_shadow_roots.saturating_add(1);
                }
                _ => {}
            }
            walk_node(
                root,
                WalkContext {
                    in_main_document: false,
                    parent_is_main_body: false,
                    suppress_text: child_suppress,
                },
                state,
            );
        }
    }

    state.exact.update(b"CH");
    if let Some(children) = &node.children {
        for child in children {
            walk_node(
                child,
                WalkContext {
                    in_main_document: ctx.in_main_document,
                    parent_is_main_body: is_main_body,
                    suppress_text: child_suppress,
                },
                state,
            );
        }
    }

    state.exact.update(b"TC");
    if let Some(template) = &node.template_content {
        walk_node(
            template,
            WalkContext {
                in_main_document: false,
                parent_is_main_body: false,
                suppress_text: true,
            },
            state,
        );
    }

    state.exact.update(b"CD");
    if let Some(content_doc) = &node.content_document {
        walk_node(
            content_doc,
            WalkContext {
                in_main_document: false,
                parent_is_main_body: false,
                suppress_text: false,
            },
            state,
        );
    }

    state.exact.update(b"PE");
    if let Some(pseudos) = &node.pseudo_elements {
        for pseudo in pseudos {
            walk_node(
                pseudo,
                WalkContext {
                    in_main_document: false,
                    parent_is_main_body: false,
                    suppress_text: child_suppress,
                },
                state,
            );
        }
    }

    state.exact.update(b"E");
}

fn hash_node_header(node: &dom::Node, tag: &str, hasher: &mut Sha256) {
    hasher.update(b"N");
    hasher.update(node.node_type.to_le_bytes());
    hash_str(hasher, tag);
    let shadow_tag: u8 = match node.shadow_root_type {
        None => 0,
        Some(dom::ShadowRootType::Open) => 1,
        Some(dom::ShadowRootType::Closed) => 2,
        Some(dom::ShadowRootType::UserAgent) => 3,
        Some(dom::ShadowRootType::Unlisted) => 4,
    };
    hasher.update([shadow_tag, u8::from(node.frame_id.is_some())]);
    let attrs = node.attributes.as_deref().unwrap_or(&[]);
    let pair_count = u64::try_from(attrs.len() / 2).unwrap_or(u64::MAX);
    hasher.update(pair_count.to_le_bytes());
    for pair in attrs.as_chunks::<2>().0 {
        hash_str(hasher, &pair[0].to_ascii_lowercase());
        hash_str(hasher, &pair[1]);
    }
    hash_str(hasher, &node.node_value);
}

fn hash_str(hasher: &mut Sha256, value: &str) {
    let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(len.to_le_bytes());
    hasher.update(value.as_bytes());
}

fn record_element(
    node: &dom::Node,
    tag: &str,
    parent_is_main_body: bool,
    structure: &mut PiercedReloadStructure,
) {
    let attrs = node.attributes.as_deref().unwrap_or(&[]);
    if parent_is_main_body {
        let mut landmark = tag.to_owned();
        if let Some(id) = attr(attrs, "id").filter(|id| !id.is_empty()) {
            landmark.push('#');
            landmark.push_str(id);
        }
        if let Some(src) = attr(attrs, "src").filter(|src| !src.is_empty()) {
            landmark.push_str("[src=");
            landmark.push_str(strip_query_and_fragment(src));
            landmark.push(']');
        }
        if let Some(data) = attr(attrs, "data").filter(|data| !data.is_empty()) {
            landmark.push_str("[data=");
            landmark.push_str(strip_query_and_fragment(data));
            landmark.push(']');
        }
        structure.body_landmarks.push(landmark);
    }

    match tag {
        "input" => {
            let ty = attr(attrs, "type").map_or_else(|| "text".to_owned(), str::to_ascii_lowercase);
            if ty == "password" {
                structure.password_inputs = structure.password_inputs.saturating_add(1);
            }
            if ty != "hidden" {
                let name = attr(attrs, "name").unwrap_or("");
                let id = attr(attrs, "id").unwrap_or("");
                structure
                    .editable_inputs
                    .push(format!("input|{ty}|{name}|{id}"));
            }
        }
        "textarea" | "select" => {
            let name = attr(attrs, "name").unwrap_or("");
            let id = attr(attrs, "id").unwrap_or("");
            structure
                .editable_inputs
                .push(format!("{tag}||{name}|{id}"));
        }
        "form" => {
            let method =
                attr(attrs, "method").map_or_else(|| "get".to_owned(), str::to_ascii_lowercase);
            let action = strip_query_and_fragment(attr(attrs, "action").unwrap_or(""));
            structure.forms.push(format!("{method}|{action}"));
        }
        "iframe" | "frame" | "object" | "embed" | "portal" => {
            let raw_target = if tag == "object" {
                attr(attrs, "data").or_else(|| attr(attrs, "src"))
            } else {
                attr(attrs, "src").or_else(|| attr(attrs, "data"))
            };
            let base = strip_query_and_fragment(raw_target.unwrap_or(""));
            let srcdoc_tag = attr(attrs, "srcdoc").map_or_else(String::new, srcdoc_prefix);
            structure
                .embed_owners
                .push(format!("{tag}|{base}|{srcdoc_tag}"));
        }
        "h1" | "h2" | "h3" => {
            let mut text = String::new();
            collect_heading_text(node, &mut text);
            structure.headings.push(collapse_whitespace(&text));
        }
        "a" => {
            if let Some(href) = attr(attrs, "href") {
                structure
                    .links
                    .push(strip_query_and_fragment(href).to_owned());
            }
        }
        _ => {}
    }

    if !matches!(tag, "input" | "textarea" | "select")
        && let Some(val) = attr(attrs, "contenteditable")
        && !val.eq_ignore_ascii_case("false")
    {
        let id = attr(attrs, "id").unwrap_or("");
        structure
            .editable_inputs
            .push(format!("{tag}|contenteditable||{id}"));
    }
}

fn attr<'a>(attrs: &'a [String], name: &str) -> Option<&'a str> {
    attrs
        .as_chunks::<2>()
        .0
        .iter()
        .find(|pair| pair[0].eq_ignore_ascii_case(name))
        .map(|pair| pair[1].as_str())
}

fn strip_query_and_fragment(raw: &str) -> &str {
    raw.split(['?', '#']).next().unwrap_or(raw)
}

fn srcdoc_prefix(srcdoc: &str) -> String {
    let digest = Sha256::digest(srcdoc.as_bytes());
    let mut hex = String::with_capacity(7 + 16);
    hex.push_str("srcdoc:");
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn collect_heading_text(node: &dom::Node, out: &mut String) {
    if node.node_type == ELEMENT_NODE {
        let tag = node.local_name.to_ascii_lowercase();
        if matches!(tag.as_str(), "script" | "style" | "noscript") {
            return;
        }
    } else if node.node_type == TEXT_NODE || node.node_type == CDATA_SECTION_NODE {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&node.node_value);
        return;
    }
    if let Some(roots) = &node.shadow_roots {
        for root in roots {
            if !matches!(root.shadow_root_type, Some(dom::ShadowRootType::UserAgent)) {
                collect_heading_text(root, out);
            }
        }
    }
    if let Some(children) = &node.children {
        for child in children {
            collect_heading_text(child, out);
        }
    }
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn feed_normalized_text(text: &str, hasher: &mut Sha256, has_token: &mut bool) {
    for token in text.split_whitespace() {
        if *has_token {
            hasher.update(b" ");
        }
        *has_token = true;
        if is_dynamic_token(token) {
            hasher.update(b"<tok>");
        } else {
            hasher.update(token.as_bytes());
        }
    }
}

fn is_dynamic_token(token: &str) -> bool {
    token.len() >= 6
        && token.bytes().any(|b| b.is_ascii_digit())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[cfg(test)]
mod tests {
    use goodfetch_cdp::generated::dom;

    use super::{
        ELEMENT_NODE, PiercedDomSnapshot, TEXT_NODE, is_dynamic_token,
        snapshot_pierced_dom_with_oopifs,
    };

    fn snapshot_pierced_dom(root: &dom::Node) -> PiercedDomSnapshot {
        snapshot_pierced_dom_with_oopifs(root, &[])
    }

    fn normalize_dynamic_tokens(text: &str) -> String {
        let mut out = String::new();
        for token in text.split_whitespace() {
            if !out.is_empty() {
                out.push(' ');
            }
            if is_dynamic_token(token) {
                out.push_str("<tok>");
            } else {
                out.push_str(token);
            }
        }
        out
    }

    fn base_node(node_id: i64, node_type: i64, local_name: &str, node_value: &str) -> dom::Node {
        dom::Node {
            node_id,
            parent_id: None,
            backend_node_id: node_id,
            node_type,
            node_name: local_name.to_ascii_uppercase(),
            local_name: local_name.to_owned(),
            node_value: node_value.to_owned(),
            child_node_count: None,
            children: None,
            attributes: None,
            document_url: None,
            base_url: None,
            public_id: None,
            system_id: None,
            internal_subset: None,
            xml_version: None,
            name: None,
            value: None,
            pseudo_type: None,
            pseudo_identifier: None,
            shadow_root_type: None,
            frame_id: None,
            content_document: None,
            shadow_roots: None,
            template_content: None,
            pseudo_elements: None,
            imported_document: None,
            distributed_nodes: None,
            is_svg: None,
            compatibility_mode: None,
            assigned_slot: None,
            is_scrollable: None,
            affected_by_starting_styles: None,
            adopted_style_sheets: None,
            ad_provenance: None,
        }
    }

    fn elem(id: i64, tag: &str, attrs: &[(&str, &str)], children: Vec<dom::Node>) -> dom::Node {
        let mut node = base_node(id, ELEMENT_NODE, tag, "");
        if !attrs.is_empty() {
            node.attributes = Some(
                attrs
                    .iter()
                    .flat_map(|(k, v)| [(*k).to_owned(), (*v).to_owned()])
                    .collect(),
            );
        }
        if !children.is_empty() {
            node.children = Some(children);
        }
        node
    }

    fn text(id: i64, value: &str) -> dom::Node {
        base_node(id, TEXT_NODE, "", value)
    }

    fn doc_with_body(body_children: Vec<dom::Node>) -> dom::Node {
        let body = elem(3, "body", &[], body_children);
        let html = elem(2, "html", &[], vec![body]);
        let mut doc = base_node(1, 9, "#document", "");
        doc.children = Some(vec![html]);
        doc
    }

    #[test]
    fn closed_shadow_root_changes_exact_digest_and_counts_password_and_text() {
        let plain = doc_with_body(vec![elem(
            4,
            "main",
            &[("id", "challenge-body")],
            vec![elem(5, "h1", &[], vec![text(6, "Checking connection")])],
        )]);
        let mut with_closed = plain.clone();
        let mut closed_root = base_node(10, 11, "#document-fragment", "");
        closed_root.shadow_root_type = Some(dom::ShadowRootType::Closed);
        closed_root.children = Some(vec![elem(
            11,
            "form",
            &[
                ("method", "POST"),
                ("action", "https://evil.test/steal?x=1"),
            ],
            vec![
                elem(12, "input", &[("type", "password"), ("name", "pw")], vec![]),
                text(13, "Sign in now"),
            ],
        )]);
        let body = &mut with_closed.children.as_mut().unwrap()[0]
            .children
            .as_mut()
            .unwrap()[0];
        body.shadow_roots = Some(vec![closed_root]);

        let snap_plain = snapshot_pierced_dom(&plain);
        let snap_closed = snapshot_pierced_dom(&with_closed);

        assert_ne!(snap_plain.exact_digest, snap_closed.exact_digest);
        assert_eq!(snap_plain.reload_structure.closed_shadow_roots, 0);
        assert_eq!(snap_closed.reload_structure.closed_shadow_roots, 1);
        assert_eq!(snap_closed.reload_structure.password_inputs, 1);
        assert_eq!(
            snap_closed.reload_structure.forms,
            vec!["post|https://evil.test/steal"]
        );
        assert_ne!(
            snap_plain.reload_structure.normalized_text_digest,
            snap_closed.reload_structure.normalized_text_digest
        );
    }

    #[test]
    fn nested_object_and_in_place_content_document_mutation_are_detected() {
        let inner_clean = doc_with_body(vec![elem(20, "p", &[], vec![text(21, "DataDome")])]);
        let mut iframe_clean = elem(4, "iframe", &[("src", "/dd-frame?tok=1")], vec![]);
        iframe_clean.frame_id = Some("F1".to_owned());
        iframe_clean.content_document = Some(Box::new(inner_clean));

        let clean_doc = doc_with_body(vec![iframe_clean.clone()]);

        let inner_phish = doc_with_body(vec![elem(
            22,
            "input",
            &[("type", "password"), ("name", "pass")],
            vec![],
        )]);
        let mut iframe_mutated = iframe_clean;
        iframe_mutated.content_document = Some(Box::new(inner_phish));
        let mutated_doc = doc_with_body(vec![iframe_mutated]);

        let snap_clean = snapshot_pierced_dom(&clean_doc);
        let snap_mutated = snapshot_pierced_dom(&mutated_doc);
        assert_ne!(snap_clean.exact_digest, snap_mutated.exact_digest);
        assert_eq!(snap_clean.reload_structure.password_inputs, 0);
        assert_eq!(snap_mutated.reload_structure.password_inputs, 1);
        assert_eq!(
            snap_clean.reload_structure.embed_owners,
            vec!["iframe|/dd-frame|"]
        );

        let with_object = doc_with_body(vec![elem(
            4,
            "main",
            &[("id", "challenge-body")],
            vec![elem(
                5,
                "object",
                &[("type", "text/html"), ("data", "/lookalike?a=1")],
                vec![],
            )],
        )]);
        let snap_obj = snapshot_pierced_dom(&with_object);
        assert_eq!(
            snap_obj.reload_structure.embed_owners,
            vec!["object|/lookalike|"]
        );
    }

    #[test]
    fn user_agent_shadow_roots_are_skipped() {
        let input_clean = elem(4, "input", &[("type", "text")], vec![]);
        let mut input_with_ua = input_clean.clone();
        let mut ua = base_node(10, 11, "#document-fragment", "");
        ua.shadow_root_type = Some(dom::ShadowRootType::UserAgent);
        ua.children = Some(vec![elem(11, "div", &[], vec![text(12, "ua-internal")])]);
        input_with_ua.shadow_roots = Some(vec![ua]);

        let snap_a = snapshot_pierced_dom(&doc_with_body(vec![input_clean]));
        let snap_b = snapshot_pierced_dom(&doc_with_body(vec![input_with_ua]));
        assert_eq!(snap_a.exact_digest, snap_b.exact_digest);
        assert_eq!(snap_a.reload_structure, snap_b.reload_structure);
    }

    #[test]
    fn normalize_dynamic_tokens_normalizes_ray_ids_but_preserves_prose_and_urls() {
        assert_eq!(
            normalize_dynamic_tokens("Checking connection Ray ID: 8a1b2c3d4e5f6789"),
            normalize_dynamic_tokens("Checking   connection Ray ID: 9f0e1d2c3b4a5678")
        );
        assert_eq!(
            normalize_dynamic_tokens("Visit https://evil.test/login123 or user123@evil.test"),
            "Visit https://evil.test/login123 or user123@evil.test"
        );
        assert_ne!(
            normalize_dynamic_tokens("Checking if the site connection is secure"),
            normalize_dynamic_tokens("Enter your password to continue")
        );
    }

    #[test]
    fn oopif_in_place_dom_and_closed_shadow_mutations_change_digest_and_reload_structure() {
        let mut host_iframe = elem(
            4,
            "iframe",
            &[("src", "http://challenge-oopif.test/dd-frame?t=1")],
            vec![],
        );
        host_iframe.frame_id = Some("OOPIF-1".to_owned());
        // Cross-origin OOPIF has `content_document: None` on the main target.
        let main_doc = doc_with_body(vec![host_iframe]);

        let oopif_clean = doc_with_body(vec![elem(20, "p", &[], vec![text(21, "DataDome")])]);
        let mut oopif_tampered = doc_with_body(vec![elem(
            22,
            "form",
            &[("method", "post"), ("action", "https://evil.test/steal")],
            vec![
                elem(23, "input", &[("type", "password"), ("name", "pw")], vec![]),
                text(24, "Sign in now"),
            ],
        )]);
        let mut closed = base_node(30, 11, "#document-fragment", "");
        closed.shadow_root_type = Some(dom::ShadowRootType::Closed);
        closed.children = Some(vec![elem(31, "p", &[], vec![text(32, "Phish")])]);
        oopif_tampered.children.as_mut().unwrap()[0]
            .children
            .as_mut()
            .unwrap()[0]
            .shadow_roots = Some(vec![closed]);

        let snap_clean = snapshot_pierced_dom_with_oopifs(
            &main_doc,
            &[(
                "OOPIF-1",
                "http://challenge-oopif.test/dd-frame?t=1",
                &oopif_clean,
            )],
        );
        let snap_tampered = snapshot_pierced_dom_with_oopifs(
            &main_doc,
            &[(
                "OOPIF-1",
                "http://challenge-oopif.test/dd-frame?t=1",
                &oopif_tampered,
            )],
        );

        assert_ne!(snap_clean.exact_digest, snap_tampered.exact_digest);
        assert_eq!(snap_clean.reload_structure.closed_shadow_roots, 0);
        assert_eq!(snap_tampered.reload_structure.closed_shadow_roots, 1);
        assert_eq!(snap_clean.reload_structure.password_inputs, 0);
        assert_eq!(snap_tampered.reload_structure.password_inputs, 1);
        assert_eq!(
            snap_tampered.reload_structure.forms,
            vec!["post|https://evil.test/steal"]
        );
        assert_ne!(
            snap_clean.reload_structure.normalized_text_digest,
            snap_tampered.reload_structure.normalized_text_digest
        );

        // Two OOPIFs that swap random frame_ids across an engine reload keep
        // identical `reload_structure`, while mutating either breaks it.
        let oopif_a = doc_with_body(vec![elem(40, "h1", &[], vec![text(41, "Widget A")])]);
        let oopif_b = doc_with_body(vec![elem(50, "h1", &[], vec![text(51, "Widget B")])]);
        let reload_1 = snapshot_pierced_dom_with_oopifs(
            &main_doc,
            &[
                ("F-1", "http://challenge-oopif.test/a?tok=111111", &oopif_a),
                ("F-2", "http://challenge-oopif.test/b?tok=222222", &oopif_b),
            ],
        );
        let reload_2 = snapshot_pierced_dom_with_oopifs(
            &main_doc,
            &[
                ("F-1", "http://challenge-oopif.test/b?tok=999999", &oopif_b),
                ("F-2", "http://challenge-oopif.test/a?tok=888888", &oopif_a),
            ],
        );
        assert_eq!(reload_1.reload_structure, reload_2.reload_structure);
        assert_ne!(reload_1.exact_digest, reload_2.exact_digest);
    }

    #[test]
    fn guard_frame_targets_cover_data_iframes_and_nested_oopifs_with_true_owning_sessions() {
        use goodfetch_cdp::generated::page;

        use super::{FrameSnapshotTarget, TargetSession, collect_guard_frame_targets};

        let frame = |id: &str, parent: Option<&str>, url: &str| page::Frame {
            id: id.to_owned(),
            parent_id: parent.map(str::to_owned),
            loader_id: format!("L-{id}"),
            name: None,
            url: url.to_owned(),
            url_fragment: None,
            domain_and_registry: String::new(),
            security_origin: String::new(),
            security_origin_details: None,
            mime_type: "text/html".to_owned(),
            unreachable_url: None,
            ad_frame_status: None,
            secure_context_type: page::SecureContextType::Secure,
            cross_origin_isolated_context_type: page::CrossOriginIsolatedContextType::NotIsolated,
            gated_api_features: Vec::new(),
        };

        let main_session = TargetSession("S-MAIN".to_owned());
        let outer_oopif_session = TargetSession("S-OOPIF-A".to_owned());
        let inner_oopif_session = TargetSession("S-OOPIF-B".to_owned());

        let main_tree = page::FrameTree {
            frame: frame("MAIN", None, "http://main.test/challenge"),
            child_frames: Some(vec![
                page::FrameTree {
                    frame: frame("F-DATA", Some("MAIN"), "data:text/html,<h1>Data</h1>"),
                    child_frames: None,
                },
                page::FrameTree {
                    frame: frame("F-SAME", Some("MAIN"), "http://main.test/same?x=1"),
                    child_frames: None,
                },
                // Stub for OOPIF A inside main tree — must be assigned to S-OOPIF-A, not S-MAIN.
                page::FrameTree {
                    frame: frame("F-OOPIF-A", Some("MAIN"), "http://a.test/frame?t=1"),
                    child_frames: None,
                },
            ]),
        };

        let outer_oopif_tree = page::FrameTree {
            frame: frame("F-OOPIF-A", Some("MAIN"), "http://a.test/frame?t=1"),
            child_frames: Some(vec![
                page::FrameTree {
                    frame: frame(
                        "F-OOPIF-A-DATA",
                        Some("F-OOPIF-A"),
                        "data:text/html,<p>Nested</p>",
                    ),
                    child_frames: None,
                },
                // Stub for nested OOPIF B inside OOPIF A — must keep S-OOPIF-B regardless of order.
                page::FrameTree {
                    frame: frame("F-OOPIF-B", Some("F-OOPIF-A"), "http://b.test/inner?k=2"),
                    child_frames: None,
                },
            ]),
        };
        let inner_oopif_tree = page::FrameTree {
            frame: frame("F-OOPIF-B", Some("F-OOPIF-A"), "http://b.test/inner?k=2"),
            child_frames: None,
        };

        let targets = collect_guard_frame_targets(
            &main_session,
            &main_tree,
            &[
                (
                    "F-OOPIF-A".to_owned(),
                    "http://a.test/frame?t=1".to_owned(),
                    outer_oopif_session.clone(),
                    outer_oopif_tree,
                ),
                (
                    "F-OOPIF-B".to_owned(),
                    "http://b.test/inner?k=2".to_owned(),
                    inner_oopif_session.clone(),
                    inner_oopif_tree,
                ),
            ],
        );

        assert_eq!(
            targets,
            vec![
                FrameSnapshotTarget {
                    session: main_session.clone(),
                    frame_id: "F-DATA".to_owned(),
                    base_url: "data:text/html,<h1>Data</h1>".to_owned(),
                },
                FrameSnapshotTarget {
                    session: outer_oopif_session.clone(),
                    frame_id: "F-OOPIF-A".to_owned(),
                    base_url: "http://a.test/frame".to_owned(),
                },
                FrameSnapshotTarget {
                    session: outer_oopif_session,
                    frame_id: "F-OOPIF-A-DATA".to_owned(),
                    base_url: "data:text/html,<p>Nested</p>".to_owned(),
                },
                FrameSnapshotTarget {
                    session: inner_oopif_session,
                    frame_id: "F-OOPIF-B".to_owned(),
                    base_url: "http://b.test/inner".to_owned(),
                },
                FrameSnapshotTarget {
                    session: main_session,
                    frame_id: "F-SAME".to_owned(),
                    base_url: "http://main.test/same".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn loop1_oopif_target_gone_fails_closed_even_when_missing_from_main_child_frames() {
        use goodfetch_test_support::runtime;
        use serde_json::json;

        use crate::cdp::CdpPage;
        use crate::cdp::driver::replay;
        use crate::errors::Call;
        use crate::live_run::played_page;

        runtime().block_on(async {
            let (driver, mut played, mut connection) = played_page();
            // Register a nested OOPIF whose target ID does NOT appear in `main_tree.child_frames`.
            driver.worlds().register_oopif(
                "S-OOPIF-NESTED".to_owned(),
                "S-OOPIF-PARENT".to_owned(),
                "T-OOPIF-NESTED".to_owned(),
                tokio_util::sync::CancellationToken::new(),
            );
            let cdp = CdpPage::of(&driver);
            let outcome = {
                let snapshot_fut = cdp.challenge_page_snapshot(&Call::Document);
                tokio::pin!(snapshot_fut);

                loop {
                    tokio::select! {
                        biased;
                        res = &mut snapshot_fut => break res,
                        () = &mut connection => panic!("played CDP connection ended early"),
                        cmd = played.command() => match (cmd["method"].as_str(), cmd["sessionId"].as_str()) {
                            (Some("Page.getFrameTree"), Some("S-OOPIF-NESTED")) => {
                                let _ = played
                                    .send(&[json!({
                                        "id": cmd["id"],
                                        "sessionId": "S-OOPIF-NESTED",
                                        "error": {
                                            "code": -32001,
                                            "message": "Session with given id not found",
                                        },
                                    })])
                                    .await;
                            }
                            (Some("Page.getFrameTree"), _) => {
                                let _ = played
                                    .send(&[replay::answer(
                                        &cmd,
                                        json!({
                                            "frameTree": {
                                                "frame": {
                                                    "id": replay::FRAME,
                                                    "loaderId": "L-MAIN",
                                                    "url": "http://127.0.0.1:18080/challenge",
                                                    "domainAndRegistry": "127.0.0.1",
                                                    "securityOrigin": "http://127.0.0.1:18080",
                                                    "mimeType": "text/html",
                                                    "secureContextType": "Secure",
                                                    "crossOriginIsolatedContextType": "NotIsolated",
                                                    "gatedAPIFeatures": [],
                                                },
                                                "childFrames": [],
                                            }
                                        }),
                                    )])
                                    .await;
                            }
                            (Some("DOM.getDocument"), _) => {
                                let _ = played
                                    .send(&[replay::answer(
                                        &cmd,
                                        json!({
                                            "root": {
                                                "nodeId": 1,
                                                "backendNodeId": 1,
                                                "nodeType": 9,
                                                "nodeName": "#document",
                                                "localName": "",
                                                "nodeValue": "",
                                                "children": [],
                                            }
                                        }),
                                    )])
                                    .await;
                            }
                            other => panic!("unexpected CDP command: {other:?} {cmd}"),
                        },
                    }
                }
            };

            drop((cdp, driver, played));
            connection.await;

            let err = outcome.expect_err(
                "Loop 1 Page.getFrameTree Refusal::TargetGone must fail closed unconditionally",
            );
            assert!(
                err.message()
                    .contains("out-of-process child frame detached"),
                "expected oopif_detached_error, got: {err}"
            );
        });
    }

    /// After a parent OOPIF detaches (cascading nested child/grandchild OOPIFs)
    /// or a mid-attach OOPIF's `gone` token cancels, `challenge_page_snapshot`
    /// sends zero commands to those detached sessions and succeeds cleanly
    /// (ADR 0033; #4400).
    #[test]
    fn challenge_page_snapshot_succeeds_after_nested_and_mid_attach_oopif_detach() {
        use goodfetch_test_support::runtime;
        use serde_json::json;
        use tokio_util::sync::CancellationToken;

        use crate::cdp::CdpPage;
        use crate::cdp::driver::replay;
        use crate::errors::Call;
        use crate::live_run::played_page;

        runtime().block_on(async {
            let (driver, mut played, mut connection) = played_page();
            let parent_tok = CancellationToken::new();
            let child_tok = parent_tok.child_token();
            let grandchild_tok = child_tok.child_token();
            let mid_attach_tok = CancellationToken::new();
            let pre_cancelled_tok = CancellationToken::new();
            pre_cancelled_tok.cancel();

            driver.worlds().register_oopif(
                "S-PARENT".to_owned(),
                replay::SESSION.to_owned(),
                "T-PARENT".to_owned(),
                parent_tok,
            );
            driver.worlds().register_oopif(
                "S-CHILD".to_owned(),
                "S-PARENT".to_owned(),
                "T-CHILD".to_owned(),
                child_tok,
            );
            driver.worlds().register_oopif(
                "S-GRANDCHILD".to_owned(),
                "S-CHILD".to_owned(),
                "T-GRANDCHILD".to_owned(),
                grandchild_tok,
            );
            driver.worlds().register_oopif(
                "S-MID-CANCEL".to_owned(),
                replay::SESSION.to_owned(),
                "T-MID-CANCEL".to_owned(),
                mid_attach_tok.clone(),
            );
            driver.worlds().register_oopif(
                "S-PRE-CANCEL".to_owned(),
                replay::SESSION.to_owned(),
                "T-PRE-CANCEL".to_owned(),
                pre_cancelled_tok,
            );

            // Detach parent (cascading child + grandchild) and cancel mid-attach token.
            driver.worlds().session_detached("S-PARENT");
            mid_attach_tok.cancel();

            let cdp = CdpPage::of(&driver);
            let outcome = {
                let snapshot_fut = cdp.challenge_page_snapshot(&Call::Document);
                tokio::pin!(snapshot_fut);

                loop {
                    tokio::select! {
                        biased;
                        res = &mut snapshot_fut => break res,
                        () = &mut connection => panic!("played CDP connection ended early"),
                        cmd = played.command() => match (cmd["method"].as_str(), cmd["sessionId"].as_str()) {
                            (Some("Page.getFrameTree"), Some(sid)) if sid == replay::SESSION => {
                                let _ = played
                                    .send(&[replay::answer(
                                        &cmd,
                                        json!({
                                            "frameTree": {
                                                "frame": {
                                                    "id": replay::FRAME,
                                                    "loaderId": "L-MAIN",
                                                    "url": "http://127.0.0.1:18080/challenge",
                                                    "domainAndRegistry": "127.0.0.1",
                                                    "securityOrigin": "http://127.0.0.1:18080",
                                                    "mimeType": "text/html",
                                                    "secureContextType": "Secure",
                                                    "crossOriginIsolatedContextType": "NotIsolated",
                                                    "gatedAPIFeatures": [],
                                                },
                                                "childFrames": [],
                                            }
                                        }),
                                    )])
                                    .await;
                            }
                            (Some("DOM.getDocument"), Some(sid)) if sid == replay::SESSION => {
                                let _ = played
                                    .send(&[replay::answer(
                                        &cmd,
                                        json!({
                                            "root": {
                                                "nodeId": 1,
                                                "backendNodeId": 1,
                                                "nodeType": 9,
                                                "nodeName": "#document",
                                                "localName": "",
                                                "nodeValue": "",
                                                "children": [],
                                            }
                                        }),
                                    )])
                                    .await;
                            }
                            other => panic!("unexpected CDP command to stale OOPIF session: {other:?} {cmd}"),
                        },
                    }
                }
            };

            drop((cdp, driver, played));
            connection.await;

            let snap = outcome.expect("challenge_page_snapshot must succeed after nested/mid-attach OOPIF detach");
            assert_eq!(snap.url, "http://127.0.0.1:18080/challenge");
            assert_eq!(snap.child_frames.len(), 0);
            assert_eq!(snap.guard_frames, Vec::new());
        });
    }
}
