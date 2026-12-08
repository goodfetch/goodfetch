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

use super::{CdpPage, TargetSession};
use crate::errors::Call;

/// Registers a resolved closed shadow root on its host element inside the
/// guard's isolated world `WeakMap`.
const REGISTER_CLOSED_ROOT: &str = "function(root) { \
    const key = Symbol.for('goodfetch.guard.closedRoots'); \
    globalThis[key] ??= new WeakMap(); \
    globalThis[key].set(this, root); \
}";

/// Clears an `<input type="file">` whose selection Chromium's
/// `DOM.setFileInputFiles([])` may leave intact (treating `[]` as chooser
/// cancel), firing `input` and `change` only if files were previously set.
const CLEAR_FILE_INPUT: &str = "function() { \
    const had = this.files && this.files.length > 0; \
    this.value = ''; \
    if (had) { \
        this.dispatchEvent(new Event('input', { bubbles: true, composed: true })); \
        this.dispatchEvent(new Event('change', { bubbles: true })); \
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
    /// Discovers author closed shadow roots in the page's main document and
    /// registers them in the guard's isolated world `context`.
    ///
    /// Returns `true` if at least one closed author shadow root was registered.
    pub(crate) async fn sync_main_closed_shadow_roots(&self, context: i64) -> bool {
        self.sync_closed_shadow_roots_in(None, context).await
    }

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
        self.sync_closed_shadow_roots_in(Some(session), context)
            .await
    }

    async fn sync_closed_shadow_roots_in(
        &self,
        target: Option<&TargetSession>,
        context: i64,
    ) -> bool {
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
                .command_target(
                    target,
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
                .command_target(
                    target,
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
                    .command_target(
                        target,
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
                    .command_target(target, &runtime::ReleaseObjectParams { object_id: id })
                    .await;
            }
            if let Some(id) = root_obj {
                let _ = self
                    .page
                    .command_target(target, &runtime::ReleaseObjectParams { object_id: id })
                    .await;
            }
        }
        registered
    }

    /// Lists all child frames currently attached to the page: both same-origin
    /// subframes in the main session's frame tree and cross-origin OOPIFs
    /// tracked in [`PageWorlds`].
    pub(crate) async fn child_frames(&self) -> Vec<ChildFrameTarget> {
        let oopifs = self.page.worlds().oopifs();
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

    /// Takes the `<input type="file">` element stashed by `check.js` in the
    /// guard's isolated world `context` on `session` (or the page's main
    /// session when `None`), sets its files through `DOM.setFileInputFiles`,
    /// and releases the temporary remote object handle (ADRs 0056 and 0085).
    ///
    /// Returns `Ok(true)` once `DOM.setFileInputFiles` succeeded, or
    /// `Ok(false)` when the execution context or stashed element went away so
    /// the guard loop should retry.
    pub(crate) async fn set_guard_file_input_files(
        &self,
        session: Option<&TargetSession>,
        context: i64,
        files: &[String],
        call: &Call,
    ) -> Result<bool, CallError> {
        const TAKE_FILE_INPUT: &str = "(() => { \
            const k = Symbol.for('goodfetch.guard.fileInput'); \
            const el = globalThis[k]; \
            delete globalThis[k]; \
            return el; \
        })()";
        let eval = self
            .page
            .command_target(
                session,
                &runtime::EvaluateParams {
                    expression: TAKE_FILE_INPUT.to_owned(),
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
            .await;
        let eval = match eval {
            Ok(eval) => eval,
            Err(goodfetch_cdp::Failure::Refused {
                refusal: goodfetch_cdp::Refusal::ContextGone,
                ..
            }) => return Ok(false),
            Err(failure) => return Err(self.page.raised(call, &failure).await),
        };
        let Some(object_id) = eval.result.object_id else {
            return Ok(false);
        };
        let params = dom::SetFileInputFilesParams {
            files: files.to_vec(),
            node_id: None,
            backend_node_id: None,
            object_id: Some(object_id.clone()),
        };
        let set_result = match session {
            Some(target) => self.page.command_for_on(target, &params, call).await,
            None => self.page.command_for(&params, call).await,
        };
        if set_result.is_ok() && files.is_empty() {
            self.clear_file_input_object(session, &object_id).await;
        }
        let _ = self
            .page
            .command_target(
                session,
                &runtime::ReleaseObjectParams {
                    object_id: object_id.clone(),
                },
            )
            .await;
        set_result.map(|_| true)
    }

    async fn clear_file_input_object(&self, session: Option<&TargetSession>, object_id: &str) {
        let _ = self
            .page
            .command_target(
                session,
                &runtime::CallFunctionOnParams {
                    function_declaration: CLEAR_FILE_INPUT.to_owned(),
                    object_id: Some(object_id.to_owned()),
                    arguments: None,
                    silent: Some(true),
                    return_by_value: Some(true),
                    generate_preview: None,
                    user_gesture: None,
                    await_promise: Some(false),
                    execution_context_id: None,
                    object_group: None,
                    throw_on_side_effect: None,
                    unique_context_id: None,
                    serialization_options: None,
                },
            )
            .await;
    }

    /// Sets `files` on the `<input type="file">` identified by
    /// `backend_node_id` on `session` (or the page's main session when `None`)
    /// through `DOM.setFileInputFiles`, answering a `Page.fileChooserOpened`
    /// event (ADRs 0056 and 0085).
    pub(crate) async fn set_file_input_files_by_backend_node(
        &self,
        session: Option<&TargetSession>,
        backend_node_id: i64,
        files: &[String],
        call: &Call,
    ) -> Result<(), CallError> {
        let params = dom::SetFileInputFilesParams {
            files: files.to_vec(),
            node_id: None,
            backend_node_id: Some(backend_node_id),
            object_id: None,
        };
        let set_result = match session {
            Some(target) => self.page.command_for_on(target, &params, call).await,
            None => self.page.command_for(&params, call).await,
        };
        if set_result.is_ok() && files.is_empty() {
            let resolved = self
                .page
                .command_target(
                    session,
                    &dom::ResolveNodeParams {
                        node_id: None,
                        backend_node_id: Some(backend_node_id),
                        object_group: None,
                        execution_context_id: None,
                    },
                )
                .await
                .ok()
                .and_then(|resolved| resolved.object.object_id);
            if let Some(object_id) = resolved {
                self.clear_file_input_object(session, &object_id).await;
                let _ = self
                    .page
                    .command_target(session, &runtime::ReleaseObjectParams { object_id })
                    .await;
            }
        }
        set_result.map(drop)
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
