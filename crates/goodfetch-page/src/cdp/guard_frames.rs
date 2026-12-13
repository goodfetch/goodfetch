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
//! Results are cached per `(target, execution_context_id)` — which tracks
//! navigation generation because [`crate::page_worlds::PageWorlds`] allocates
//! a fresh isolated world per document and drops stale contexts on navigation
//! or detach — with immediate invalidation on CDP `DOM.documentUpdated`,
//! `DOM.shadowRootPushed`, and `Page.frameNavigated` events plus bounded
//! exponential backoff for post-miss re-syncs.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use goodfetch_cdp::generated::{dom, input, page, runtime};
use goodfetch_cdp::{Subscription, TryNext};
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use tokio::time::Instant;

use super::{CdpPage, TargetSession};
use crate::errors::Call;
use crate::sync::Mutex;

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

/// Initial exponential backoff before a post-miss re-sync when no invalidating
/// CDP DOM event arrived.
const INITIAL_MISS_BACKOFF: Duration = Duration::from_millis(150);

/// Maximum exponential backoff between post-miss re-syncs.
const MAX_MISS_BACKOFF: Duration = Duration::from_millis(2_400);

/// Maximum number of `(target, context)` entries retained in the process-wide
/// closed-shadow cache.
const MAX_CACHE_ENTRIES: usize = 256;

/// Whether a closed-shadow sync is a normal cached check or a retry after a
/// locator probe missed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncMode {
    /// Reuse cached discovery for the same `(target, context)` unless a CDP
    /// invalidation event arrived.
    Cached,
    /// Caller missed after probing the DOM: immediately re-sync if a CDP
    /// invalidation event arrived, else respect exponential backoff.
    AfterMiss,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CacheKey {
    target: String,
    context: i64,
}

struct CacheEntry {
    found_roots: bool,
    miss_resyncs: u32,
    next_resync_at: Instant,
    last_used: Instant,
    subscription: Option<Subscription>,
}

#[derive(Default)]
struct ClosedShadowCache {
    entries: BTreeMap<CacheKey, CacheEntry>,
}

enum CacheDecision {
    Hit(bool),
    Resync {
        /// Prior post-miss re-sync count (0 when invalidated or first sync).
        prior_miss_resyncs: u32,
    },
}

impl ClosedShadowCache {
    fn check(&mut self, key: &CacheKey, mode: SyncMode, now: Instant) -> CacheDecision {
        let Some(entry) = self.entries.get_mut(key) else {
            return CacheDecision::Resync {
                prior_miss_resyncs: 0,
            };
        };
        entry.last_used = now;

        let invalidated = entry.subscription.as_mut().is_some_and(drain_invalidated);
        if invalidated {
            self.entries.remove(key);
            return CacheDecision::Resync {
                prior_miss_resyncs: 0,
            };
        }

        match mode {
            SyncMode::Cached => CacheDecision::Hit(entry.found_roots),
            SyncMode::AfterMiss => {
                if now < entry.next_resync_at {
                    CacheDecision::Hit(entry.found_roots)
                } else {
                    let prior = entry.miss_resyncs;
                    CacheDecision::Resync {
                        prior_miss_resyncs: prior.saturating_add(1),
                    }
                }
            }
        }
    }

    fn record(
        &mut self,
        key: CacheKey,
        found_roots: bool,
        miss_resyncs: u32,
        now: Instant,
        subscription: Option<Subscription>,
    ) {
        // Evict stale navigation generations for the same target.
        self.entries
            .retain(|existing, _| existing.target != key.target || existing.context == key.context);

        if self.entries.len() >= MAX_CACHE_ENTRIES
            && !self.entries.contains_key(&key)
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest_key);
        }

        let delay = backoff_delay(miss_resyncs);
        self.entries.insert(
            key,
            CacheEntry {
                found_roots,
                miss_resyncs,
                next_resync_at: now + delay,
                last_used: now,
                subscription,
            },
        );
    }
}

fn backoff_delay(miss_resyncs: u32) -> Duration {
    let shift = miss_resyncs.min(4);
    let factor = 1u32 << shift;
    INITIAL_MISS_BACKOFF
        .saturating_mul(factor)
        .min(MAX_MISS_BACKOFF)
}

/// Drains buffered events from `subscription`, returning `true` when any
/// document-mutation or shadow-root event invalidates cached closed-shadow
/// discovery or the subscription ended.
fn drain_invalidated(subscription: &mut Subscription) -> bool {
    let mut invalidated = false;
    loop {
        match subscription.try_next() {
            TryNext::Event(event) => {
                if event.read::<dom::DocumentUpdatedEvent>().is_some()
                    || event.read::<dom::ShadowRootPushedEvent>().is_some()
                    || event.read::<page::FrameNavigatedEvent>().is_some()
                {
                    invalidated = true;
                }
            }
            TryNext::Empty => break,
            TryNext::Ended => {
                invalidated = true;
                break;
            }
        }
    }
    invalidated
}

static CLOSED_SHADOW_CACHE: LazyLock<Mutex<ClosedShadowCache>> =
    LazyLock::new(|| Mutex::new(ClosedShadowCache::default()));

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
    /// registers them in the guard's isolated world `context`, reusing cached
    /// results for the same `(target, context)` unless invalidated.
    ///
    /// Returns `true` if at least one closed author shadow root is registered.
    pub(crate) async fn sync_main_closed_shadow_roots(&self, context: i64) -> bool {
        self.sync_closed_shadow_roots_in(None, context, SyncMode::Cached)
            .await
    }

    /// Post-miss variant of [`Self::sync_main_closed_shadow_roots`] used inside
    /// polling loops: re-syncs immediately on CDP invalidation events and
    /// otherwise respects bounded exponential backoff.
    pub(crate) async fn sync_main_closed_shadow_roots_after_miss(&self, context: i64) -> bool {
        self.sync_closed_shadow_roots_in(None, context, SyncMode::AfterMiss)
            .await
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
    ) -> bool {
        self.sync_closed_shadow_roots_in(Some(session), context, SyncMode::Cached)
            .await
    }

    /// Post-miss variant of [`Self::sync_closed_shadow_roots`] used inside
    /// polling loops.
    pub(crate) async fn sync_closed_shadow_roots_after_miss(
        &self,
        session: &TargetSession,
        context: i64,
    ) -> bool {
        self.sync_closed_shadow_roots_in(Some(session), context, SyncMode::AfterMiss)
            .await
    }

    fn closed_shadow_key(&self, target: Option<&TargetSession>, context: i64) -> CacheKey {
        let target_key = match target {
            Some(session) => format!("child:{}", session.0),
            None => format!("main:{}", self.page.main_frame()),
        };
        CacheKey {
            target: target_key,
            context,
        }
    }

    fn subscribe_target_events(&self, target: Option<&TargetSession>) -> Subscription {
        match target {
            Some(session) => self.page.on_child(session.clone()).events(),
            None => self.page.events(),
        }
    }

    fn now(&self) -> Instant {
        self.page.clock().unwrap_or_else(Clock::system).now()
    }

    async fn sync_closed_shadow_roots_in(
        &self,
        target: Option<&TargetSession>,
        context: i64,
        mode: SyncMode,
    ) -> bool {
        let key = self.closed_shadow_key(target, context);
        let now = self.now();
        let prior_miss_resyncs = match CLOSED_SHADOW_CACHE.lock().check(&key, mode, now) {
            CacheDecision::Hit(found_roots) => return found_roots,
            CacheDecision::Resync { prior_miss_resyncs } => prior_miss_resyncs,
        };

        // Subscribe before `DOM.getDocument` so no DOM mutation or shadow-root
        // event arriving during or immediately after discovery can be missed.
        let subscription = self.subscribe_target_events(target);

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
        let registered = if pairs.is_empty() {
            false
        } else {
            self.register_closed_shadow_pairs(target, context, pairs)
                .await
        };

        let miss_resyncs = if registered { 0 } else { prior_miss_resyncs };
        CLOSED_SHADOW_CACHE.lock().record(
            key,
            registered,
            miss_resyncs,
            self.now(),
            Some(subscription),
        );
        registered
    }

    async fn register_closed_shadow_pairs(
        &self,
        target: Option<&TargetSession>,
        context: i64,
        pairs: Vec<(i64, i64)>,
    ) -> bool {
        let mut registered = false;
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
                    registered = true;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_shadow_cache_hits_within_same_generation_and_evicts_on_navigation() {
        let mut cache = ClosedShadowCache::default();
        let now = Clock::system().now();
        let key_gen1 = CacheKey {
            target: "main:F1".to_owned(),
            context: 10,
        };
        let key_gen2 = CacheKey {
            target: "main:F1".to_owned(),
            context: 11,
        };

        assert!(matches!(
            cache.check(&key_gen1, SyncMode::Cached, now),
            CacheDecision::Resync {
                prior_miss_resyncs: 0
            }
        ));
        cache.record(key_gen1.clone(), true, 0, now, None);

        // Same generation hits cache without re-syncing.
        assert!(matches!(
            cache.check(&key_gen1, SyncMode::Cached, now + Duration::from_millis(50)),
            CacheDecision::Hit(true)
        ));

        // New navigation generation (new context ID) misses and evicts gen1.
        assert!(matches!(
            cache.check(&key_gen2, SyncMode::Cached, now + Duration::from_millis(60)),
            CacheDecision::Resync {
                prior_miss_resyncs: 0
            }
        ));
        cache.record(key_gen2, false, 0, now + Duration::from_millis(60), None);
        assert_eq!(cache.entries.len(), 1);
        assert!(!cache.entries.contains_key(&key_gen1));
    }

    #[test]
    fn closed_shadow_cache_bounds_post_miss_resyncs_with_exponential_backoff() {
        let mut cache = ClosedShadowCache::default();
        let t0 = Clock::system().now();
        let key = CacheKey {
            target: "main:F2".to_owned(),
            context: 20,
        };

        cache.record(key.clone(), false, 0, t0, None);

        // 50 ms and 100 ms ARIA rechecks stay inside initial 150 ms backoff.
        assert!(matches!(
            cache.check(&key, SyncMode::AfterMiss, t0 + Duration::from_millis(50)),
            CacheDecision::Hit(false)
        ));
        assert!(matches!(
            cache.check(&key, SyncMode::AfterMiss, t0 + Duration::from_millis(100)),
            CacheDecision::Hit(false)
        ));

        // At 150 ms, first bounded re-sync is allowed; next backoff doubles to 300 ms.
        assert!(matches!(
            cache.check(&key, SyncMode::AfterMiss, t0 + Duration::from_millis(150)),
            CacheDecision::Resync {
                prior_miss_resyncs: 1
            }
        ));
        let t1 = t0 + Duration::from_millis(150);
        cache.record(key.clone(), false, 1, t1, None);

        assert!(matches!(
            cache.check(&key, SyncMode::AfterMiss, t1 + Duration::from_millis(250)),
            CacheDecision::Hit(false)
        ));
        assert!(matches!(
            cache.check(&key, SyncMode::AfterMiss, t1 + Duration::from_millis(300)),
            CacheDecision::Resync {
                prior_miss_resyncs: 2
            }
        ));
    }

    #[test]
    fn closed_shadow_cache_invalidates_immediately_on_dom_document_updated_and_shadow_root_pushed()
    {
        use goodfetch_cdp::Connection;
        use tokio::io::{AsyncWriteExt as _, duplex};

        let runtime = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("invariant: test runtime builds");
        runtime.block_on(async {
            let (client_read, mut browser_write) = duplex(16 * 1024);
            let (_browser_read, client_write) = duplex(16 * 1024);
            let (connection, driver) = Connection::new(
                client_read,
                client_write,
                goodfetch_counted_work::CountedWork::default(),
                None,
            );

            let session = TargetSession("S1".to_owned());
            let sub_doc = connection.subscribe(Some(&session));
            let sub_shadow = connection.subscribe(Some(&session));

            let mut cache = ClosedShadowCache::default();
            let t0 = Clock::system().now();
            let key_doc = CacheKey {
                target: "main:DOC".to_owned(),
                context: 1,
            };
            let key_shadow = CacheKey {
                target: "main:SHADOW".to_owned(),
                context: 2,
            };
            cache.record(key_doc.clone(), true, 0, t0, Some(sub_doc));
            cache.record(key_shadow.clone(), false, 0, t0, Some(sub_shadow));

            let work = async {
                let doc_event = r#"{"method":"DOM.documentUpdated","params":{},"sessionId":"S1"}"#;
                let shadow_event = r##"{"method":"DOM.shadowRootPushed","params":{"hostId":1,"root":{"nodeId":2,"backendNodeId":3,"nodeType":11,"nodeName":"#document-fragment","localName":"","nodeValue":"","shadowRootType":"closed"}},"sessionId":"S1"}"##;
                browser_write
                    .write_all(format!("{doc_event}\0{shadow_event}\0").as_bytes())
                    .await
                    .unwrap();
                browser_write.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;

                assert!(matches!(
                    cache.check(&key_doc, SyncMode::Cached, t0 + Duration::from_millis(10)),
                    CacheDecision::Resync {
                        prior_miss_resyncs: 0
                    }
                ));
                assert!(matches!(
                    cache.check(
                        &key_shadow,
                        SyncMode::AfterMiss,
                        t0 + Duration::from_millis(10)
                    ),
                    CacheDecision::Resync {
                        prior_miss_resyncs: 0
                    }
                ));

                drop(browser_write);
                drop(connection);
            };
            let _ = tokio::join!(driver.run(), work);
        });
    }
}
