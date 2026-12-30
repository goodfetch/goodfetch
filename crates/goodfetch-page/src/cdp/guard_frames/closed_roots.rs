//! Closed author shadow root discovery, registration, probing, and per-slot
//! caching over CDP (`#4227` / `#726`, spec `#4662`, `#3286`).
//!
//! Strict/collection readers and subframe checks sync per document generation
//! via [`SyncMode::Cached`] (0 extra CDP commands in steady state), while main-
//! frame `C2`/`C3` hot paths keep `#4662`'s lazy fallback when no closed roots
//! have been observed on the document yet (`C2.closed_root_commands == 0` on
//! normal documents). User-agent shadow roots, inert `<template>` contents,
//! and child-frame `contentDocument`s are skipped.

use std::collections::BTreeSet;

use goodfetch_cdp::generated::{dom, runtime};

use super::super::driver::ClosedShadowSlot;
use super::super::{CdpPage, ClosedShadowDecision, SyncMode, TargetSession};
use crate::sync::{Ordering, StaticAtomicU64};

/// Monotonic counter minting a unique per-call CDP `objectGroup` suffix so
/// concurrent `PageEvent::read` calls on the same session never invalidate
/// each other's live `objectId`s via `Runtime.releaseObjectGroup`.
static NEXT_OBJECT_GROUP: StaticAtomicU64 = StaticAtomicU64::new(1);

/// Mints a unique CDP `objectGroup` name with the given `prefix`.
pub(crate) fn next_object_group(prefix: &str) -> String {
    let id = NEXT_OBJECT_GROUP.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{id}")
}

/// Short invocation stub resetting the guard world's shadow-aware
/// `MutationObserver` state (`obs.reset()`) immediately before
/// `DOM.getDocument(pierce: true)` on a `SyncMode::Cached` resync, so prior
/// mutations do not cause false resyncs while mutations after `DOM.getDocument`
/// still set `dom_mutated`.
const CALL_CLEAR_MUTATED: &str = "function(){this.clearMutated()}";

/// Short invocation stub resetting the guard world's singleton shadow-aware
/// `MutationObserver` (`obs.reset()`) directly on `globalThis`, working even
/// when `GUARD_BUNDLE` was never installed in that guard world.
const CALL_RESET_SHADOW_OBSERVER: &str =
    "function(){globalThis[Symbol.for('goodfetch.guard.shadowObserver')]?.reset();}";

/// Short invocation stub peeking whether the main guard bundle's shadow-aware
/// `MutationObserver` has observed a DOM/shadow mutation since its last drain.
const CALL_PEEK_MUTATED: &str = "function(){const p=globalThis[Symbol.for('goodfetch.guard.peekMutated')];return Boolean(p&&p());}";

/// Which observer reset, if any, runs right before `DOM.getDocument(pierce: true)`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClearObserver {
    None,
    GuardBundle,
    ShadowObserver,
}

/// Result state of synchronizing closed author shadow roots in a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyncOutcome {
    /// Discovery succeeded or answered from cache.
    Synced {
        /// Whether at least one closed author shadow root is present.
        present: bool,
        /// Whether `DOM.getDocument(pierce: true)` ran on this call (false when
        /// answered from cache without sending a CDP command).
        probed: bool,
    },
    /// `DOM.getDocument`, target-document resolution, `DOM.resolveNode`, or
    /// `REGISTER_CLOSED_ROOTS` failed, leaving closed-root presence unverified.
    Failed {
        /// Whether the failure indicated the target execution context vanished.
        context_gone: bool,
    },
}

/// Outcome of synchronizing closed author shadow roots in a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SyncResult {
    /// Whether synchronization succeeded, answered from cache, or failed.
    pub(crate) outcome: SyncOutcome,
    /// Session invalidation epoch observed when this sync started (or answered
    /// from cache).
    pub(crate) epoch: (u64, u64),
}

impl SyncResult {
    /// Outcome when closed-shadow probing was skipped (e.g. pure XPath or lazy
    /// unprobed `Step::Attached`).
    pub(crate) const fn unprobed(epoch: (u64, u64)) -> Self {
        Self::synced(false, false, epoch)
    }

    /// Outcome when closed-shadow sync succeeded or answered from cache.
    pub(crate) const fn synced(present: bool, probed: bool, epoch: (u64, u64)) -> Self {
        Self {
            outcome: SyncOutcome::Synced { present, probed },
            epoch,
        }
    }

    /// Outcome when closed-shadow sync failed and left closed-root presence
    /// unverified.
    pub(crate) const fn failed(epoch: (u64, u64), context_gone: bool) -> Self {
        Self {
            outcome: SyncOutcome::Failed { context_gone },
            epoch,
        }
    }

    /// Whether at least one closed author shadow root is present.
    pub(crate) const fn present(&self) -> bool {
        matches!(self.outcome, SyncOutcome::Synced { present: true, .. })
    }

    /// Whether `DOM.getDocument(pierce: true)` ran on this call.
    pub(crate) const fn probed(&self) -> bool {
        matches!(self.outcome, SyncOutcome::Synced { probed: true, .. })
    }

    /// Whether closed-root synchronization failed.
    pub(crate) const fn failed_sync(&self) -> bool {
        matches!(self.outcome, SyncOutcome::Failed { .. })
    }

    /// Whether closed-root synchronization failed because the target execution
    /// context vanished.
    pub(crate) const fn context_gone(&self) -> bool {
        matches!(self.outcome, SyncOutcome::Failed { context_gone: true })
    }
}

fn failure_context_gone(failure: &goodfetch_cdp::Failure) -> bool {
    matches!(
        failure,
        goodfetch_cdp::Failure::Refused {
            refusal: goodfetch_cdp::Refusal::ContextGone,
            ..
        }
    )
}

/// Registers one or more resolved closed `ShadowRoot`s (`this` plus any
/// trailing `arguments`) on their respective `.host` elements inside an
/// isolated world's `WeakMap`, and notifies `GUARD_BUNDLE`'s `MutationObserver`
/// when installed so nested mutations inside closed shadow roots set `dom_mutated`.
const REGISTER_CLOSED_ROOTS: &str = "function() { \
    const key = Symbol.for('goodfetch.guard.closedRoots'); \
    const obs = globalThis[Symbol.for('goodfetch.guard.observeRoot')]; \
    const map = (globalThis[key] ??= new WeakMap()); \
    if (this && this.host) { map.set(this.host, this); if (obs) obs(this); } \
    for (let i = 0; i < arguments.length; i += 1) { \
        const root = arguments[i]; \
        if (root && root.host) { map.set(root.host, root); if (obs) obs(root); } \
    } \
}";

impl CdpPage {
    /// Discovers author closed shadow roots in the page's main document and
    /// registers them in the guard's isolated world `context`, reusing cached
    /// results for the same `(session, context)` unless invalidated.
    ///
    /// Does not clear the guard bundle's `MutationObserver` flag (used by
    /// `page.aria_snapshot`, which does not run `GUARD_BUNDLE.check`, keeping
    /// `C2.closed_root_commands` free of an unused command; `locator.aria_snapshot`
    /// uses [`Self::sync_main_closed_shadow_roots_result`]).
    pub(crate) async fn sync_main_closed_shadow_roots(
        &self,
        context: i64,
        mode: SyncMode,
    ) -> SyncResult {
        self.sync_closed_shadow_roots_in(
            None,
            None,
            ClosedShadowSlot::Guard,
            context,
            mode,
            ClearObserver::None,
        )
        .await
    }

    /// As [`Self::sync_main_closed_shadow_roots`], resetting the guard world's
    /// singleton shadow observer (`obs.reset()`) right before
    /// `DOM.getDocument(pierce: true)` when a resync runs (working even when
    /// `GUARD_BUNDLE` was not installed) and failing closed if resetting fails.
    pub(crate) async fn sync_main_closed_shadow_roots_reset_observer(
        &self,
        context: i64,
        mode: SyncMode,
    ) -> SyncResult {
        self.sync_closed_shadow_roots_in(
            None,
            None,
            ClosedShadowSlot::Guard,
            context,
            mode,
            ClearObserver::ShadowObserver,
        )
        .await
    }

    /// As [`Self::sync_main_closed_shadow_roots`], also reporting whether
    /// `DOM.getDocument(pierce: true)` actually ran on this call and clearing
    /// stale guard `MutationObserver` state before `DOM.getDocument` on
    /// `SyncMode::Cached` resyncs.
    pub(crate) async fn sync_main_closed_shadow_roots_result(
        &self,
        context: i64,
        mode: SyncMode,
    ) -> SyncResult {
        let clear = if mode == SyncMode::Cached {
            ClearObserver::GuardBundle
        } else {
            ClearObserver::None
        };
        self.sync_closed_shadow_roots_in(None, None, ClosedShadowSlot::Guard, context, mode, clear)
            .await
    }

    /// Discovers author closed shadow roots in the document of
    /// `(session, frame_id)` (handling same-origin subframes via
    /// `find_frame_document` without falling back to the main document) and
    /// registers them in that frame's guard isolated world `context`.
    pub(crate) async fn sync_frame_closed_shadow_roots(
        &self,
        session: &TargetSession,
        frame_id: &str,
        context: i64,
        mode: SyncMode,
    ) -> SyncResult {
        let clear = if mode == SyncMode::Cached {
            ClearObserver::GuardBundle
        } else {
            ClearObserver::None
        };
        self.sync_closed_shadow_roots_in(
            Some(session),
            Some(frame_id),
            ClosedShadowSlot::FrameGuard(frame_id.to_owned()),
            context,
            mode,
            clear,
        )
        .await
    }

    /// Discovers author closed shadow roots in `(target, frame_id)` and
    /// registers them in that frame's page-functions isolated world `context`.
    pub(crate) async fn sync_page_function_closed_shadow_roots(
        &self,
        target: Option<&TargetSession>,
        frame_id: &str,
        context: i64,
        mode: SyncMode,
    ) -> SyncResult {
        self.sync_closed_shadow_roots_in(
            target,
            Some(frame_id),
            ClosedShadowSlot::PageFunction(frame_id.to_owned()),
            context,
            mode,
            ClearObserver::None,
        )
        .await
    }

    /// Probes the main document to learn whether it holds any closed author
    /// shadow roots without resolving them into an isolated world.
    pub(crate) async fn probe_main_closed_shadow_roots(&self, mode: SyncMode) -> SyncResult {
        if mode == SyncMode::Cached
            && !self.page.session_dirty_from_main_script(None)
            && let Some(present) = self.page.session_closed_shadow_presence(None)
        {
            return SyncResult::synced(present, false, self.page.closed_shadow_epoch(None));
        }
        let resync = match self.page.check_closed_shadow(None, 0, mode) {
            ClosedShadowDecision::Hit(present, epoch) => {
                return SyncResult::synced(present, false, epoch);
            }
            ClosedShadowDecision::Resync(resync) => resync,
        };
        let epoch = resync.start_epoch();
        Box::pin(async {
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
                self.page
                    .fail_closed_shadow_sync(None, 0, &ClosedShadowSlot::DocumentProbe, true);
                return SyncResult::failed(epoch, false);
            };
            let mut pairs = Vec::new();
            collect_closed_shadow_roots(&doc.root, &mut pairs);
            let present = !pairs.is_empty();
            let pair_set: BTreeSet<(i64, i64)> = pairs.into_iter().collect();
            self.page.record_closed_shadow_in_slot(
                None,
                0,
                ClosedShadowSlot::DocumentProbe,
                true,
                pair_set,
                &resync,
            );
            SyncResult::synced(present, true, epoch)
        })
        .await
    }

    /// Peeks the main guard bundle's shadow-aware `MutationObserver` when a
    /// guard bundle is already warm, resetting `AfterMiss` backoff if a DOM or
    /// shadow mutation occurred since its last drain (0 CDP commands when cold).
    pub(crate) async fn note_main_guard_mutation_if_warm(&self) {
        let (_, bundle, _) = self.page.worlds().main_guard_bundle(self.main_frame());
        let Some(bundle) = bundle else {
            return;
        };
        if let Ok(Ok(Some(true))) = self
            .call_on_handle_no_args::<bool>(&bundle, CALL_PEEK_MUTATED, true)
            .await
        {
            self.note_dom_mutation(None);
        }
    }

    /// Current closed-shadow invalidation epoch for `target`'s session (main
    /// session when `None`).
    pub(crate) fn closed_shadow_epoch(&self, target: Option<&TargetSession>) -> (u64, u64) {
        self.page.closed_shadow_epoch(target)
    }

    /// Invalidates `target`'s closed-shadow cache after a `World::Main` script
    /// ran so lazy readers re-probe for dynamically attached closed roots.
    pub(crate) fn invalidate_closed_shadow_roots(&self, target: Option<&TargetSession>) {
        self.page.invalidate_closed_shadow(target);
    }

    /// Clears `AfterMiss` backoff for `target` after an isolated
    /// `MutationObserver` reported `dom_mutated`.
    pub(crate) fn note_dom_mutation(&self, target: Option<&TargetSession>) {
        self.page.reset_closed_shadow_backoff(target);
    }

    /// Whether the main document was probed with zero closed author shadow
    /// roots and no `World::Main` script has dirtied it since.
    pub(crate) fn main_closed_roots_cached_none(&self) -> bool {
        !self.page.session_dirty_from_main_script(None)
            && self.page.session_closed_shadow_presence(None) == Some(false)
    }

    /// Whether the main document is positively cached as holding at least one
    /// closed author shadow root.
    pub(crate) fn main_closed_roots_cached_present(&self) -> bool {
        self.page.session_closed_shadow_presence(None) == Some(true)
    }

    /// Whether a `World::Main` script ran on the main session since the last
    /// closed-shadow sync or navigation.
    pub(crate) fn main_closed_roots_dirty(&self) -> bool {
        self.page.session_dirty_from_main_script(None)
    }

    async fn clear_guard_bundle_mutated(
        &self,
        target: Option<&TargetSession>,
        slot: &ClosedShadowSlot,
        context: i64,
    ) {
        let bundle = match slot {
            ClosedShadowSlot::Guard => {
                let (ctx, bundle, _) = self.page.worlds().main_guard_bundle(self.main_frame());
                (ctx == Some(context)).then_some(bundle).flatten()
            }
            ClosedShadowSlot::FrameGuard(fid) => {
                let (ctx, bundle, _) = match target {
                    Some(session) => self.page.worlds().guard_bundle(&session.0, fid),
                    None => self.page.worlds().main_guard_bundle(fid),
                };
                (ctx == Some(context)).then_some(bundle).flatten()
            }
            ClosedShadowSlot::PageFunction(_) | ClosedShadowSlot::DocumentProbe => None,
        };
        if let Some(bundle) = bundle {
            match target {
                Some(session) => {
                    let _ = self
                        .call_on_handle_no_args_on::<serde::de::IgnoredAny>(
                            session,
                            &bundle,
                            CALL_CLEAR_MUTATED,
                            false,
                        )
                        .await;
                }
                None => {
                    let _ = self
                        .call_on_handle_no_args::<serde::de::IgnoredAny>(
                            &bundle,
                            CALL_CLEAR_MUTATED,
                            false,
                        )
                        .await;
                }
            }
        }
    }

    async fn reset_guard_shadow_observer(
        &self,
        target: Option<&TargetSession>,
        context: i64,
    ) -> Result<(), bool> {
        let called = match target {
            Some(session) => {
                self.call_in_world_on::<_, serde::de::IgnoredAny>(
                    session,
                    context,
                    CALL_RESET_SHADOW_OBSERVER,
                    &(),
                )
                .await
            }
            None => {
                self.call_in_world::<_, serde::de::IgnoredAny>(
                    context,
                    CALL_RESET_SHADOW_OBSERVER,
                    &(),
                )
                .await
            }
        };
        match called {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(_)) => Err(false),
            Err(not_taken) => Err(not_taken.context_gone()),
        }
    }

    async fn sync_closed_shadow_roots_in(
        &self,
        target: Option<&TargetSession>,
        frame_id: Option<&str>,
        slot: ClosedShadowSlot,
        context: i64,
        mode: SyncMode,
        clear_observer: ClearObserver,
    ) -> SyncResult {
        let is_known_session_root = match (target, frame_id) {
            (None, _) | (Some(_), None) => true,
            (Some(session), Some(fid)) if self.page.is_main_session(session) => {
                fid == self.main_frame()
            }
            (Some(_), Some(_)) => false,
        };
        if is_known_session_root
            && mode == SyncMode::Cached
            && !self.page.session_dirty_from_main_script(target)
            && self.page.session_closed_shadow_presence(target) == Some(false)
        {
            return SyncResult::synced(false, false, self.page.closed_shadow_epoch(target));
        }

        let resync = match self.page.check_closed_shadow(target, context, mode) {
            ClosedShadowDecision::Hit(found_roots, epoch) => {
                return SyncResult::synced(found_roots, false, epoch);
            }
            ClosedShadowDecision::Resync(resync) => resync,
        };
        let epoch = resync.start_epoch();

        Box::pin(async {
            let fail_sync = |context_gone: bool| {
                self.page
                    .fail_closed_shadow_sync(target, context, &slot, is_known_session_root);
                SyncResult::failed(epoch, context_gone)
            };

            match clear_observer {
                ClearObserver::None => {}
                ClearObserver::GuardBundle => {
                    self.clear_guard_bundle_mutated(target, &slot, context)
                        .await;
                }
                ClearObserver::ShadowObserver => {
                    if let Err(context_gone) =
                        self.reset_guard_shadow_observer(target, context).await
                    {
                        return fail_sync(context_gone);
                    }
                }
            }

            let doc = match self
                .page
                .command_target(
                    target,
                    &dom::GetDocumentParams {
                        depth: Some(-1),
                        pierce: Some(true),
                    },
                )
                .await
            {
                Ok(doc) => doc,
                Err(failure) => return fail_sync(failure_context_gone(&failure)),
            };

            let Some((root_node, is_session_root)) =
                self.resolve_target_document(&doc.root, target, frame_id)
            else {
                return fail_sync(false);
            };

            let mut pairs = Vec::new();
            collect_closed_shadow_roots(root_node, &mut pairs);
            let registered_pairs = if pairs.is_empty() {
                BTreeSet::new()
            } else {
                match self
                    .register_closed_shadow_pairs(target, context, &pairs, resync.prior_pairs())
                    .await
                {
                    Ok(registered_pairs) => registered_pairs,
                    Err(context_gone) => return fail_sync(context_gone),
                }
            };
            let registered = !registered_pairs.is_empty();

            self.page.record_closed_shadow_in_slot(
                target,
                context,
                slot,
                is_session_root,
                registered_pairs,
                &resync,
            );
            SyncResult::synced(registered, true, epoch)
        })
        .await
    }

    fn resolve_target_document<'a>(
        &self,
        root: &'a dom::Node,
        target: Option<&TargetSession>,
        frame_id: Option<&str>,
    ) -> Option<(&'a dom::Node, bool)> {
        match (target, frame_id) {
            (None, _) | (Some(_), None) => Some((root, true)),
            (Some(session), Some(fid)) if self.page.is_main_session(session) => {
                if fid == self.main_frame() {
                    Some((root, true))
                } else {
                    find_frame_document(root, fid).map(|found| (found, false))
                }
            }
            (Some(_), Some(fid)) => {
                if let Some(found) = find_frame_document(root, fid) {
                    Some((found, false))
                } else if root.frame_id.as_deref().is_none_or(|id| id == fid) {
                    Some((root, true))
                } else {
                    None
                }
            }
        }
    }

    async fn resolve_closed_root_objects(
        &self,
        target: Option<&TargetSession>,
        context: i64,
        missing: &[(i64, i64)],
        object_group: &str,
    ) -> Result<(Vec<(i64, i64)>, Vec<String>), bool> {
        let mut resolved_pairs = Vec::with_capacity(missing.len());
        let mut resolved_objects = Vec::with_capacity(missing.len());
        let mut resolve_error: Option<bool> = None;
        for &(host_backend_id, root_backend_id) in missing {
            match self
                .page
                .command_target(
                    target,
                    &dom::ResolveNodeParams {
                        node_id: None,
                        backend_node_id: Some(root_backend_id),
                        object_group: Some(object_group.to_owned()),
                        execution_context_id: Some(context),
                    },
                )
                .await
            {
                Ok(resolved) => {
                    if let Some(object_id) = resolved.object.object_id {
                        resolved_pairs.push((host_backend_id, root_backend_id));
                        resolved_objects.push(object_id);
                    } else {
                        resolve_error = Some(false);
                        break;
                    }
                }
                Err(failure) => {
                    resolve_error = Some(failure_context_gone(&failure));
                    break;
                }
            }
        }
        if let Some(context_gone) = resolve_error {
            if !resolved_objects.is_empty() {
                let _ = self
                    .page
                    .command_target(
                        target,
                        &runtime::ReleaseObjectGroupParams {
                            object_group: object_group.to_owned(),
                        },
                    )
                    .await;
            }
            return Err(context_gone);
        }
        Ok((resolved_pairs, resolved_objects))
    }

    async fn register_closed_shadow_pairs(
        &self,
        target: Option<&TargetSession>,
        context: i64,
        pairs: &[(i64, i64)],
        prior: Option<&BTreeSet<(i64, i64)>>,
    ) -> Result<BTreeSet<(i64, i64)>, bool> {
        let mut registered = BTreeSet::new();
        let mut missing = Vec::new();
        for &(host_backend_id, root_backend_id) in pairs {
            if prior.is_some_and(|prev| prev.contains(&(host_backend_id, root_backend_id))) {
                registered.insert((host_backend_id, root_backend_id));
            } else {
                missing.push((host_backend_id, root_backend_id));
            }
        }
        if missing.is_empty() {
            return Ok(registered);
        }

        let object_group = next_object_group("goodfetch-closed-roots");
        let (resolved_pairs, resolved_objects) = self
            .resolve_closed_root_objects(target, context, &missing, &object_group)
            .await?;

        let Some((first_object, rest_objects)) = resolved_objects.split_first() else {
            return Err(false);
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
        match called {
            Ok(returns) if returns.exception_details.is_none() => {
                registered.extend(resolved_pairs);
                Ok(registered)
            }
            Ok(_) => Err(false),
            Err(failure) => Err(failure_context_gone(&failure)),
        }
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
    // `<template>` content stays inert (ADR 0121); declarative closed shadow
    // roots (`<template shadowrootmode="closed">`) are already attached in the
    // host element's `shadow_roots` by Chromium's HTML parser.
}
