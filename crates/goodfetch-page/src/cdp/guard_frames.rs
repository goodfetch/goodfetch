//! Guard support for closed author shadow roots and cross-origin out-of-process
//! iframes (OOPIFs) over CDP (spec `#4190`, `#4227` / `#726`).
//!
//! Invoked strictly on fallback when the main frame's light DOM and open shadow
//! roots find no match, so normal `C3` guard actions add zero extra CDP commands.
//! Closed author shadow roots are resolved into the guard's isolated world via
//! `DOM.getDocument(depth: -1, pierce: true)` and `DOM.resolveNode`, never
//! touching the page's main world (`element.shadowRoot` remains `null` and
//! `attachShadow` remains native), and user-agent shadow roots are skipped.

use std::collections::BTreeMap;

use goodfetch_cdp::generated::{dom, input, page, runtime};
use goodfetch_engine::CallError;
use goodfetch_protocol::jsonrpc::ProtocolFailure;

use super::{CdpPage, TargetSession};

/// Registers a resolved closed shadow root on its host element inside the
/// guard's isolated world `WeakMap`.
const REGISTER_CLOSED_ROOT: &str = "function(root) { \
    const key = Symbol.for('goodfetch.guard.closedRoots'); \
    globalThis[key] ??= new WeakMap(); \
    globalThis[key].set(this, root); \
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
    /// Discovers author closed shadow roots in the document of `session` via
    /// `DOM.getDocument(depth: -1, pierce: true)` and registers them in the
    /// guard's isolated world `context` via `DOM.resolveNode`. Never modifies
    /// the page's main world and skips user-agent shadow roots.
    ///
    /// Returns `true` if at least one closed author shadow root was registered.
    pub(crate) async fn sync_closed_shadow_roots(
        &self,
        session: &TargetSession,
        context: i64,
    ) -> bool {
        let Ok(doc) = self
            .page
            .command_on(
                session,
                &dom::GetDocumentParams {
                    depth: Some(-1),
                    pierce: Some(true),
                },
            )
            .await
        else {
            return false;
        };

        let mut pairs = Vec::new();
        collect_closed_shadow_roots(&doc.root, &mut pairs);
        if pairs.is_empty() {
            return false;
        }

        let mut registered = false;
        for (host_backend_id, root_backend_id) in pairs {
            let host_obj = self
                .page
                .command_on(
                    session,
                    &dom::ResolveNodeParams {
                        node_id: None,
                        backend_node_id: Some(host_backend_id),
                        object_group: None,
                        execution_context_id: Some(context),
                    },
                )
                .await
                .ok()
                .and_then(|resolved| resolved.object.object_id);
            let root_obj = self
                .page
                .command_on(
                    session,
                    &dom::ResolveNodeParams {
                        node_id: None,
                        backend_node_id: Some(root_backend_id),
                        object_group: None,
                        execution_context_id: Some(context),
                    },
                )
                .await
                .ok()
                .and_then(|resolved| resolved.object.object_id);

            if let (Some(host_id), Some(root_id)) = (host_obj.as_ref(), root_obj.as_ref()) {
                let called = self
                    .page
                    .command_on(
                        session,
                        &runtime::CallFunctionOnParams {
                            function_declaration: REGISTER_CLOSED_ROOT.to_owned(),
                            object_id: Some(host_id.clone()),
                            arguments: Some(vec![runtime::CallArgument {
                                value: None,
                                unserializable_value: None,
                                object_id: Some(root_id.clone()),
                            }]),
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
                if called.is_ok() {
                    registered = true;
                }
            }
            if let Some(id) = host_obj {
                let _ = self
                    .page
                    .command_on(session, &runtime::ReleaseObjectParams { object_id: id })
                    .await;
            }
            if let Some(id) = root_obj {
                let _ = self
                    .page
                    .command_on(session, &runtime::ReleaseObjectParams { object_id: id })
                    .await;
            }
        }
        registered
    }

    /// Lists all child frames currently attached to the page: both same-origin
    /// subframes in the main session's frame tree and cross-origin OOPIFs
    /// tracked in [`PageWorlds`].
    pub(crate) async fn child_frames(&self) -> Vec<ChildFrameTarget> {
        let main_session = self.page.session().clone();
        let oopifs = self.page.worlds().oopifs();
        let mut oopif_map: BTreeMap<String, (TargetSession, TargetSession, String)> =
            BTreeMap::new();
        for entry in &oopifs {
            let child_session = TargetSession(entry.session.clone());
            let parent_session = TargetSession(entry.parent.clone());
            // Query the OOPIF's root frame ID; fall back to its target ID.
            let frame_id = self
                .page
                .command_on(&child_session, &page::GetFrameTreeParams {})
                .await
                .map_or_else(|_| entry.target.clone(), |tree| tree.frame_tree.frame.id);
            oopif_map.insert(
                entry.session.clone(),
                (child_session, parent_session, frame_id),
            );
        }

        let mut targets = Vec::new();
        let oopif_frame_ids: std::collections::BTreeSet<&str> = oopif_map
            .values()
            .map(|(_, _, frame_id)| frame_id.as_str())
            .collect();

        // 1. Same-origin child frames in the main session's frame tree.
        if let Ok(tree) = self
            .page
            .command_on(&main_session, &page::GetFrameTreeParams {})
            .await
            && let Some(children) = &tree.frame_tree.child_frames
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
        for (session_key, (child_session, _, root_frame_id)) in &oopif_map {
            let owner_chain = build_oopif_owner_chain(session_key, &oopif_map);
            targets.push(ChildFrameTarget {
                session: child_session.clone(),
                frame_id: root_frame_id.clone(),
                owner_chain: owner_chain.clone(),
            });
            if let Ok(tree) = self
                .page
                .command_on(child_session, &page::GetFrameTreeParams {})
                .await
                && let Some(children) = &tree.frame_tree.child_frames
            {
                for child in children {
                    collect_same_origin_children(
                        child_session,
                        child,
                        &owner_chain,
                        &oopif_frame_ids,
                        &mut targets,
                    );
                }
            }
        }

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
    /// session).
    pub(crate) async fn insert_text_on(
        &self,
        session: &TargetSession,
        text: &str,
    ) -> Result<(), CallError> {
        self.page
            .command_on(
                session,
                &input::InsertTextParams {
                    text: text.to_owned(),
                },
            )
            .await
            .map(drop)
            .map_err(|failure| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("inserting text into frame failed: {failure}"),
                )
            })
    }

    /// Calls `function` with `argument` in the isolated world `context` on
    /// `session`, decoding `result.value` into `R`.
    pub(crate) async fn call_in_typed_on<
        A: serde::Serialize + Sync,
        R: serde::de::DeserializeOwned,
    >(
        &self,
        session: &TargetSession,
        context: i64,
        function: &str,
        argument: &A,
    ) -> Result<Option<R>, crate::errors::Unanswered> {
        self.page
            .call_in_typed(session, context, function, argument)
            .await
    }
}

fn collect_closed_shadow_roots(node: &dom::Node, out: &mut Vec<(i64, i64)>) {
    if let Some(roots) = &node.shadow_roots {
        for root in roots {
            if matches!(root.shadow_root_type, Some(dom::ShadowRootType::UserAgent)) {
                continue;
            }
            if matches!(root.shadow_root_type, Some(dom::ShadowRootType::Closed)) {
                out.push((node.backend_node_id, root.backend_node_id));
            }
            collect_closed_shadow_roots(root, out);
        }
    }
    if let Some(children) = &node.children {
        for child in children {
            collect_closed_shadow_roots(child, out);
        }
    }
    if let Some(template) = &node.template_content {
        collect_closed_shadow_roots(template, out);
    }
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

fn build_oopif_owner_chain(
    session_key: &str,
    oopifs: &BTreeMap<String, (TargetSession, TargetSession, String)>,
) -> Vec<(TargetSession, String)> {
    let mut chain = Vec::new();
    let mut current = session_key;
    let mut guard = 0;
    while let Some((_, parent_session, frame_id)) = oopifs.get(current) {
        chain.push((parent_session.clone(), frame_id.clone()));
        guard += 1;
        if guard > 16 || !oopifs.contains_key(&parent_session.0) {
            break;
        }
        current = parent_session.0.as_str();
    }
    chain.reverse();
    chain
}
