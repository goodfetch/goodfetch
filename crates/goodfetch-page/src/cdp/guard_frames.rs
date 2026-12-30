//! Guard support for closed author shadow roots and cross-origin out-of-process
//! iframes (OOPIFs) over CDP (spec `#4190`, `#4227` / `#726`, spec `#4662`).
//!
//! Invoked strictly on fallback when the main frame's light DOM and open shadow
//! roots find no match, so normal `C3` guard actions add zero extra CDP commands.
//! Closed author shadow roots are resolved into the guard's isolated world via
//! `DOM.getDocument(depth: -1, pierce: true)` and `DOM.resolveNode`, never
//! touching the page's main world (`element.shadowRoot` remains `null` and
//! `attachShadow` remains native), and user-agent shadow roots are skipped.
//!
//! Results are cached per `(session, execution_context_id)` inside the page's
//! `PageReader` — which tracks navigation generation because
//! [`crate::page_worlds::PageWorlds`] allocates a fresh isolated world per
//! document and drops stale contexts on navigation or detach — with immediate
//! invalidation directly in `PageReader::read` on CDP `DOM.documentUpdated`, `DOM.shadowRootPushed`, `Page.frameNavigated`,
//! `Page.frameDetached`, and `Target.detachedFromTarget` events plus bounded
//! exponential backoff for post-miss re-syncs.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use goodfetch_cdp::generated::{dom, input, page, runtime};
use goodfetch_cdp::{Failure, Refusal};
use goodfetch_engine::CallError;

use super::{CdpPage, ClosedShadowDecision, SyncMode, TargetSession};
use crate::errors::Call;

/// Registers a resolved closed shadow root on its host element inside the
/// guard's isolated world `WeakMap`.
const REGISTER_CLOSED_ROOT: &str = "function(root) { \
    const key = Symbol.for('goodfetch.guard.closedRoots'); \
    globalThis[key] ??= new WeakMap(); \
    globalThis[key].set(this, root); \
}";

/// Object group used for `DOM.resolveNode` during closed-shadow registration
/// so all resolved remote objects are released in one `Runtime.releaseObjectGroup`.
const CLOSED_ROOT_OBJECT_GROUP: &str = "goodfetch-closed-roots";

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
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChildFrameTarget {
    /// CDP target session owning this frame (main session for same-origin
    /// iframes; the OOPIF's own flat session for cross-origin iframes).
    pub(crate) session: TargetSession,
    /// CDP frame ID inside `session`.
    pub(crate) frame_id: String,
    /// Ancestor chain from outermost to innermost `(parent_session, child_frame_id)`
    /// for summing `DOM.getFrameOwner` + `DOM.getBoxModel` offsets. At most one
    /// entry per distinct `parent_session`, because `DOM.getBoxModel` returns
    /// coordinates relative to its local root frame's viewport.
    pub(crate) owner_chain: Vec<(TargetSession, String)>,
}

/// What `DOM.describeNode` observed on a matched frame owner element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DescribedOwner {
    /// The child frame's CDP frame ID (`Node.frameId`), when the element owns a
    /// frame (`<iframe>` / `<frame>` / `<object>`).
    pub(crate) frame_id: Option<String>,
    /// The element's lowercase tag name (for error messages when it owns no frame).
    pub(crate) local_name: String,
}

impl CdpPage {
    /// Discovers author closed shadow roots in the page's main document and
    /// registers them in the guard's isolated world `context`, reusing cached
    /// results for the same `(session, context)` unless invalidated.
    ///
    /// Returns `true` if at least one closed author shadow root is registered.
    pub(crate) async fn sync_main_closed_shadow_roots(&self, context: i64, mode: SyncMode) -> bool {
        self.sync_closed_shadow_roots_in(None, context, mode).await
    }

    /// Discovers author closed shadow roots in the document of `session` via
    /// `DOM.getDocument(depth: -1, pierce: true)` and registers them in the
    /// guard's isolated world `context` via `DOM.resolveNode`. Never modifies
    /// the page's main world and skips user-agent shadow roots.
    ///
    /// Returns `true` if at least one closed author shadow root is registered.
    pub(crate) async fn sync_closed_shadow_roots(
        &self,
        session: &TargetSession,
        context: i64,
        mode: SyncMode,
    ) -> bool {
        self.sync_closed_shadow_roots_in(Some(session), context, mode)
            .await
    }

    async fn sync_closed_shadow_roots_in(
        &self,
        target: Option<&TargetSession>,
        context: i64,
        mode: SyncMode,
    ) -> bool {
        let resync = match self.page.check_closed_shadow(target, context, mode) {
            ClosedShadowDecision::Hit(found_roots) => return found_roots,
            ClosedShadowDecision::Resync(resync) => resync,
        };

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
        let registered_pairs = if pairs.is_empty() {
            BTreeSet::new()
        } else {
            self.register_closed_shadow_pairs(target, context, pairs)
                .await
        };
        let registered = !registered_pairs.is_empty();

        self.page
            .record_closed_shadow(target, context, registered_pairs, &resync);
        registered
    }

    async fn register_closed_shadow_pairs(
        &self,
        target: Option<&TargetSession>,
        context: i64,
        pairs: Vec<(i64, i64)>,
    ) -> BTreeSet<(i64, i64)> {
        let mut registered = BTreeSet::new();
        let mut resolved_any = false;
        for (host_backend_id, root_backend_id) in pairs {
            let host_obj = self
                .page
                .command_target(
                    target,
                    &dom::ResolveNodeParams {
                        node_id: None,
                        backend_node_id: Some(host_backend_id),
                        object_group: Some(CLOSED_ROOT_OBJECT_GROUP.to_owned()),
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
                        object_group: Some(CLOSED_ROOT_OBJECT_GROUP.to_owned()),
                        execution_context_id: Some(context),
                    },
                )
                .await
                .ok()
                .and_then(|resolved| resolved.object.object_id);
            if host_obj.is_some() || root_obj.is_some() {
                resolved_any = true;
            }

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
                    registered.insert((host_backend_id, root_backend_id));
                }
            }
        }
        if resolved_any {
            let _ = self
                .page
                .command_target(
                    target,
                    &runtime::ReleaseObjectGroupParams {
                        object_group: CLOSED_ROOT_OBJECT_GROUP.to_owned(),
                    },
                )
                .await;
        }
        registered
    }

    /// Returns the page's main frame as a [`ChildFrameTarget`] with an empty
    /// owner chain.
    pub(crate) fn main_frame_target(&self) -> ChildFrameTarget {
        let (session, frame_id) = self.page.main_document_key();
        ChildFrameTarget {
            session,
            frame_id,
            owner_chain: Vec::new(),
        }
    }

    /// Describes the DOM element handle `object_id` on `session` via
    /// `DOM.describeNode(depth: 0)` to read its `frameId` and `localName`,
    /// always releasing `object_id` afterwards.
    pub(crate) async fn describe_frame_owner_element(
        &self,
        session: &TargetSession,
        object_id: String,
    ) -> Option<DescribedOwner> {
        let described = self
            .page
            .command_on(
                session,
                &dom::DescribeNodeParams {
                    node_id: None,
                    backend_node_id: None,
                    object_id: Some(object_id.clone()),
                    depth: Some(0),
                    pierce: None,
                },
            )
            .await;
        let _ = self
            .page
            .command_on(session, &runtime::ReleaseObjectParams { object_id })
            .await;
        let node = described.ok()?.node;
        Some(DescribedOwner {
            frame_id: node.frame_id,
            local_name: node.local_name,
        })
    }

    /// Maps `child_frame_id` owned by an element in `parent` to its
    /// [`ChildFrameTarget`] (same-origin on `parent.session`, or cross-origin
    /// OOPIF on its own flat CDP session tracked in [`PageWorlds`]).
    pub(crate) async fn child_frame_for_id(
        &self,
        parent: &ChildFrameTarget,
        child_frame_id: String,
    ) -> ChildFrameTarget {
        let oopifs = self.page.worlds().oopifs();
        let mut child_session = None;
        for entry in &oopifs {
            if entry.target == child_frame_id {
                child_session = Some(TargetSession(entry.session.clone()));
                break;
            }
        }
        if child_session.is_none() {
            for entry in &oopifs {
                if entry.parent == parent.session.0 {
                    let candidate = TargetSession(entry.session.clone());
                    if self
                        .page
                        .command_on(&candidate, &page::GetFrameTreeParams {})
                        .await
                        .is_ok_and(|tree| tree.frame_tree.frame.id == child_frame_id)
                    {
                        child_session = Some(candidate);
                        break;
                    }
                }
            }
        }
        let owner_chain =
            push_owner_hop(&parent.owner_chain, &parent.session, child_frame_id.clone());
        ChildFrameTarget {
            session: child_session.unwrap_or_else(|| parent.session.clone()),
            frame_id: child_frame_id,
            owner_chain,
        }
    }

    /// Builds a map of currently attached out-of-process iframe sessions
    /// keyed by their CDP session ID, querying each live OOPIF's frame tree
    /// once and skipping any session that already detached (`TargetGone`).
    async fn oopif_map(&self) -> BTreeMap<String, OopifInfo> {
        let oopifs = self.page.worlds().oopifs();
        let mut map: BTreeMap<String, OopifInfo> = BTreeMap::new();
        for entry in &oopifs {
            let child_session = TargetSession(entry.session.clone());
            let parent_session = TargetSession(entry.parent.clone());
            let (frame_id, parent_frame_id, child_frames) = match self
                .page
                .command_on(&child_session, &page::GetFrameTreeParams {})
                .await
            {
                Ok(tree) => (
                    tree.frame_tree.frame.id,
                    tree.frame_tree.frame.parent_id,
                    tree.frame_tree.child_frames,
                ),
                Err(Failure::Refused {
                    refusal: Refusal::TargetGone,
                    ..
                }) => continue,
                Err(_) => (entry.target.clone(), None, None),
            };
            map.insert(
                entry.session.clone(),
                OopifInfo {
                    child_session,
                    parent_session,
                    frame_id,
                    parent_frame_id,
                    child_frames,
                },
            );
        }
        map
    }

    /// Lists all descendant frames (same-origin subframes and cross-origin
    /// OOPIFs, recursively) under `root`.
    #[expect(
        clippy::too_many_lines,
        reason = "resolves same-origin subtrees, parent-frame OOPIF ownership, and nested OOPIF BFS in one pass"
    )]
    pub(crate) async fn descendant_frames(&self, root: &ChildFrameTarget) -> Vec<ChildFrameTarget> {
        if self.page.is_main_frame(&root.session, &root.frame_id) {
            return self.child_frames().await;
        }
        let oopif_map = self.oopif_map().await;
        let oopif_by_frame: BTreeMap<&str, &str> = oopif_map
            .iter()
            .map(|(session_key, info)| (info.frame_id.as_str(), session_key.as_str()))
            .collect();
        let oopif_frame_ids: BTreeSet<&str> = oopif_by_frame.keys().copied().collect();

        let mut targets = Vec::new();
        let mut matched_oopif_sessions: BTreeSet<String> = BTreeSet::new();
        let mut subtree_frame_ids: BTreeSet<String> = BTreeSet::new();
        subtree_frame_ids.insert(root.frame_id.clone());
        let mut session_root_frame_id: Option<String> = None;

        if let Ok(tree) = self
            .page
            .command_on(&root.session, &page::GetFrameTreeParams {})
            .await
        {
            session_root_frame_id = Some(tree.frame_tree.frame.id.clone());
            if let Some(subtree) = find_frame_subtree(&tree.frame_tree, &root.frame_id)
                && let Some(children) = &subtree.child_frames
            {
                for child in children {
                    collect_descendant_subtree(
                        &root.session,
                        child,
                        &root.owner_chain,
                        &oopif_frame_ids,
                        &oopif_by_frame,
                        &mut targets,
                        &mut matched_oopif_sessions,
                        &mut subtree_frame_ids,
                    );
                }
            }
        }
        // Collect OOPIFs attached directly under `root.session` whose owning
        // frame belongs to `root` or its same-origin descendant subtree (for
        // `Main -> same-origin -> OOPIF` and `OOPIF -> same-origin -> OOPIF`),
        // plus any OOPIFs nested inside already-matched OOPIF sessions.
        let root_is_session_root = session_root_frame_id
            .as_deref()
            .is_some_and(|id| id == root.frame_id)
            || oopif_map
                .get(&root.session.0)
                .is_some_and(|info| info.frame_id == root.frame_id);
        let needs_dom_owner_lookup = !root_is_session_root
            && oopif_map
                .values()
                .any(|info| info.parent_session == root.session && info.parent_frame_id.is_none());
        let dom_frame_parents = if needs_dom_owner_lookup
            && let Some(session_root) = session_root_frame_id.as_deref()
            && let Ok(doc) = self
                .page
                .command_on(
                    &root.session,
                    &dom::GetDocumentParams {
                        depth: Some(-1),
                        pierce: Some(true),
                    },
                )
                .await
        {
            let mut parents = BTreeMap::new();
            collect_dom_frame_parents(&doc.root, session_root, &mut parents);
            parents
        } else {
            BTreeMap::new()
        };

        let mut queue: VecDeque<String> = matched_oopif_sessions.iter().cloned().collect();
        for (session_key, info) in &oopif_map {
            if info.parent_session != root.session {
                continue;
            }
            let owned_by_subtree = if root_is_session_root {
                true
            } else {
                let parent_id = info
                    .parent_frame_id
                    .as_deref()
                    .or_else(|| dom_frame_parents.get(&info.frame_id).map(String::as_str));
                parent_id.is_some_and(|pid| subtree_frame_ids.contains(pid))
            };
            if owned_by_subtree && matched_oopif_sessions.insert(session_key.clone()) {
                queue.push_back(session_key.clone());
            }
        }
        while let Some(session_key) = queue.pop_front() {
            let Some(info) = oopif_map.get(&session_key) else {
                continue;
            };
            let owner_chain = build_oopif_owner_chain(&session_key, &oopif_map);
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
            for (nested_key, nested_info) in &oopif_map {
                if nested_info.parent_session == info.child_session
                    && matched_oopif_sessions.insert(nested_key.clone())
                {
                    queue.push_back(nested_key.clone());
                }
            }
        }
        targets
    }

    /// Lists all child frames currently attached to the page: both same-origin
    /// subframes in the main session's frame tree and cross-origin OOPIFs
    /// tracked in [`PageWorlds`].
    pub(crate) async fn child_frames(&self) -> Vec<ChildFrameTarget> {
        let oopif_map = self.oopif_map().await;

        let mut targets = Vec::new();
        let oopif_frame_ids: BTreeSet<&str> = oopif_map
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

    /// Lists cross-origin OOPIF child frames currently attached to the page
    /// (excluding same-origin frames in the main session's frame tree, which
    /// `DOMSnapshot.captureSnapshot` on the main session already includes).
    pub(crate) async fn oopif_targets(&self) -> Vec<ChildFrameTarget> {
        let oopif_map = self.oopif_map().await;
        if oopif_map.is_empty() {
            return Vec::new();
        }
        let mut targets = Vec::with_capacity(oopif_map.len());
        for (session_key, info) in &oopif_map {
            let owner_chain = build_oopif_owner_chain(session_key, &oopif_map);
            targets.push(ChildFrameTarget {
                session: info.child_session.clone(),
                frame_id: info.frame_id.clone(),
                owner_chain,
            });
        }
        targets
    }

    /// Reads the main page's CSS visual viewport `(client_width, client_height,
    /// page_x, page_y)` in CSS pixels via `Page.getLayoutMetrics`.
    pub(crate) async fn visual_viewport_metrics(&self) -> Option<(f64, f64, f64, f64)> {
        let metrics = self
            .page
            .command(&page::GetLayoutMetricsParams {})
            .await
            .ok()?;
        let vv = metrics.css_visual_viewport;
        if vv.client_width.is_finite()
            && vv.client_height.is_finite()
            && vv.page_x.is_finite()
            && vv.page_y.is_finite()
            && vv.client_width > 0.0
            && vv.client_height > 0.0
        {
            Some((vv.client_width, vv.client_height, vv.page_x, vv.page_y))
        } else {
            None
        }
    }

    /// Reads the main page's visible CSS viewport `(width, height)` in CSS
    /// pixels via `Page.getLayoutMetrics` (accounting for `pageScaleFactor`).
    pub(crate) async fn main_viewport_size(&self) -> Option<(f64, f64)> {
        let (width, height, _, _) = self.visual_viewport_metrics().await?;
        Some((width, height))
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

/// Appends a `(parent_session, child_frame_id)` hop to `owner_chain` without
/// duplicating `parent_session`: `DOM.getBoxModel` returns coordinates relative
/// to its local root frame's viewport, so a nested same-origin frame on the
/// same session replaces the earlier hop for that session.
fn push_owner_hop(
    prefix: &[(TargetSession, String)],
    parent_session: &TargetSession,
    child_frame_id: String,
) -> Vec<(TargetSession, String)> {
    let mut chain = prefix.to_vec();
    if let Some((last_session, last_frame)) = chain.last_mut()
        && last_session == parent_session
    {
        *last_frame = child_frame_id;
    } else {
        chain.push((parent_session.clone(), child_frame_id));
    }
    chain
}

fn find_frame_subtree<'a>(
    tree: &'a page::FrameTree,
    frame_id: &str,
) -> Option<&'a page::FrameTree> {
    if tree.frame.id == frame_id {
        return Some(tree);
    }
    for child in tree.child_frames.as_deref().unwrap_or(&[]) {
        if let Some(found) = find_frame_subtree(child, frame_id) {
            return Some(found);
        }
    }
    None
}

#[expect(
    clippy::too_many_arguments,
    reason = "recursive tree walk accumulating descendant targets, matched OOPIFs, and subtree frame IDs"
)]
fn collect_descendant_subtree(
    session: &TargetSession,
    tree: &page::FrameTree,
    prefix: &[(TargetSession, String)],
    oopif_frame_ids: &BTreeSet<&str>,
    oopif_by_frame: &BTreeMap<&str, &str>,
    out: &mut Vec<ChildFrameTarget>,
    matched_oopif_sessions: &mut BTreeSet<String>,
    subtree_frame_ids: &mut BTreeSet<String>,
) {
    let frame_id = tree.frame.id.clone();
    if let Some(&oopif_session) = oopif_by_frame.get(frame_id.as_str()) {
        matched_oopif_sessions.insert(oopif_session.to_owned());
        return;
    }
    if oopif_frame_ids.contains(frame_id.as_str()) {
        return;
    }
    subtree_frame_ids.insert(frame_id.clone());
    let chain = push_owner_hop(prefix, session, frame_id.clone());
    out.push(ChildFrameTarget {
        session: session.clone(),
        frame_id,
        owner_chain: chain.clone(),
    });
    if let Some(children) = &tree.child_frames {
        for child in children {
            collect_descendant_subtree(
                session,
                child,
                &chain,
                oopif_frame_ids,
                oopif_by_frame,
                out,
                matched_oopif_sessions,
                subtree_frame_ids,
            );
        }
    }
}

/// Maps each child `frameId` encountered in a pierced DOM document tree to its
/// enclosing local frame ID (fallback when `Page.getFrameTree` omits an OOPIF
/// root frame's `parentId`).
fn collect_dom_frame_parents(
    node: &dom::Node,
    current_frame: &str,
    out: &mut BTreeMap<String, String>,
) {
    if let Some(child_frame) = node.frame_id.as_deref()
        && child_frame != current_frame
    {
        out.insert(child_frame.to_owned(), current_frame.to_owned());
        if let Some(content_doc) = node.content_document.as_deref() {
            collect_dom_frame_parents(content_doc, child_frame, out);
        }
    }
    if let Some(roots) = &node.shadow_roots {
        for root in roots {
            collect_dom_frame_parents(root, current_frame, out);
        }
    }
    if let Some(children) = &node.children {
        for child in children {
            collect_dom_frame_parents(child, current_frame, out);
        }
    }
    if let Some(template) = &node.template_content {
        collect_dom_frame_parents(template, current_frame, out);
    }
}

fn collect_same_origin_children(
    session: &TargetSession,
    tree: &page::FrameTree,
    prefix: &[(TargetSession, String)],
    oopif_frame_ids: &BTreeSet<&str>,
    out: &mut Vec<ChildFrameTarget>,
) {
    let frame_id = tree.frame.id.clone();
    if oopif_frame_ids.contains(frame_id.as_str()) {
        return;
    }
    let chain = push_owner_hop(prefix, session, frame_id.clone());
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
    parent_frame_id: Option<String>,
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
    use std::collections::BTreeMap;

    use goodfetch_cdp::generated::dom;

    use super::{TargetSession, collect_dom_frame_parents, push_owner_hop};

    fn test_node(
        node_id: i64,
        frame_id: Option<&str>,
        content_document: Option<dom::Node>,
        children: Vec<dom::Node>,
    ) -> dom::Node {
        dom::Node {
            node_id,
            parent_id: None,
            backend_node_id: node_id,
            node_type: 1,
            node_name: "IFRAME".to_owned(),
            local_name: "iframe".to_owned(),
            node_value: String::new(),
            child_node_count: None,
            children: (!children.is_empty()).then_some(children),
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
            frame_id: frame_id.map(str::to_owned),
            content_document: content_document.map(Box::new),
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

    #[test]
    fn collect_dom_frame_parents_maps_nested_oopif_to_enclosing_same_origin_frame() {
        let nested_oopif = test_node(4, Some("O_NESTED"), None, Vec::new());
        let same_doc = test_node(3, None, None, vec![nested_oopif]);
        let same_iframe = test_node(2, Some("S1"), Some(same_doc), Vec::new());
        let sibling_oopif = test_node(5, Some("O_SIBLING"), None, Vec::new());
        let main_doc = test_node(1, None, None, vec![same_iframe, sibling_oopif]);

        let mut parents = BTreeMap::new();
        collect_dom_frame_parents(&main_doc, "MAIN", &mut parents);
        assert_eq!(parents.get("S1").map(String::as_str), Some("MAIN"));
        assert_eq!(parents.get("O_NESTED").map(String::as_str), Some("S1"));
        assert_eq!(parents.get("O_SIBLING").map(String::as_str), Some("MAIN"));
    }

    #[test]
    fn push_owner_hop_avoids_double_counting_same_origin_ancestors() {
        let main = TargetSession("main".to_owned());
        let oopif1 = TargetSession("oopif-1".to_owned());

        // Main -> same-origin F1 -> same-origin F2: single main-session hop.
        let f1 = push_owner_hop(&[], &main, "F1".to_owned());
        assert_eq!(f1, vec![(main.clone(), "F1".to_owned())]);
        let f2 = push_owner_hop(&f1, &main, "F2".to_owned());
        assert_eq!(f2, vec![(main.clone(), "F2".to_owned())]);

        // Main -> same-origin F1 -> OOPIF O1: single main-session hop to O1.
        let o1 = push_owner_hop(&f1, &main, "O1".to_owned());
        assert_eq!(o1, vec![(main.clone(), "O1".to_owned())]);

        // Main -> OOPIF O1 -> same-origin F3 inside O1 -> same-origin F4 inside O1: two hops.
        let f3 = push_owner_hop(&o1, &oopif1, "F3".to_owned());
        assert_eq!(
            f3,
            vec![
                (main.clone(), "O1".to_owned()),
                (oopif1.clone(), "F3".to_owned())
            ]
        );
        let f4 = push_owner_hop(&f3, &oopif1, "F4".to_owned());
        assert_eq!(f4, vec![(main, "O1".to_owned()), (oopif1, "F4".to_owned())]);
    }
}
