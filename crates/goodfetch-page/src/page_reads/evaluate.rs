//! Page-function evaluation and cross-world captured-element transfers on
//! [`Reads`] (ADRs 0085, 0121, and 0140).

use std::sync::Arc;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::functions::World;
use serde_json::{Value, json};

use super::{Reads, raise_for_target};
use crate::cdp::{
    CdpPage, NotTaken, SyncMode, SyncResult, TargetSession, WalkerDomMode, next_object_group,
};
use crate::errors::Call;
use crate::page_functions::{self, Prepared, Returned};
#[expect(
    unused_imports,
    reason = "referenced by module and method rustdoc links"
)]
use crate::page_worlds::PageWorlds;
use crate::page_worlds::WorldGeneration;

/// A captured single element in a frame's guard world awaiting cross-world
/// evaluation (`locator.evaluate`, ADR 0121).
pub(crate) struct CapturedTarget<'a> {
    /// Target session owning the frame (`None` for the page's main session).
    pub(crate) target: Option<&'a TargetSession>,
    /// CDP frame ID inside `target`.
    pub(crate) frame: &'a str,
    /// Guard world execution context ID owning `guard_bundle`.
    pub(crate) guard_context: i64,
    /// Kept guard bundle handle (`objectId`) that owns `eval_handle`.
    pub(crate) guard_bundle: &'a str,
    /// Handle key in `goodfetch.guard.evalTargets`.
    pub(crate) eval_handle: u64,
}

/// All matched elements captured in a frame's guard world awaiting main-world
/// transfer (`locator.evaluate_all`, `locator.wait_for_function`,
/// `locator.scroll_collect`, ADR 0121).
pub(crate) struct CapturedAll {
    /// Target session owning the frame (`None` for the page's main session).
    pub(crate) target: Option<TargetSession>,
    /// CDP frame ID inside `target` (empty when `target` is `None`).
    pub(crate) frame: String,
    /// Guard world execution context ID owning `guard_bundle`.
    pub(crate) guard_context: i64,
    /// Kept guard bundle handle (`objectId`) that owns `eval_handle`.
    pub(crate) guard_bundle: Arc<str>,
    /// Handle key in `goodfetch.guard.evalTargets` (`0` when `count == 0`).
    pub(crate) eval_handle: u64,
    /// Number of matched elements.
    pub(crate) count: u64,
}

/// Parameters for transferring a [`CapturedAll`] match array into the main
/// world and invoking a page function on it.
pub(crate) struct MainEvalAll<'a> {
    /// Guard bundle method retrieving item `i` of `eval_handle`.
    pub(crate) get_item_call: &'a str,
    /// Guard bundle method releasing `eval_handle`.
    pub(crate) drop_call: &'a str,
    /// User page function source.
    pub(crate) function: &'a str,
    /// Optional explicit JSON argument.
    pub(crate) arg: Option<&'a Value>,
    /// Protocol operation name for error reporting.
    pub(crate) operation: &'static str,
    /// Whether to wrap `function` with `collect.js` (`locator.scroll_collect`).
    pub(crate) scroll_collect: bool,
}

impl Reads {
    /// Evaluates a prepared page function `prepared` in `(session, frame_id)`:
    /// in that frame's main world (without enabling `Runtime`) or in its kept
    /// page-functions isolated world in [`PageWorlds`] (ADR 0085, ADR 0140).
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of the operation `operation`.
    pub(crate) async fn evaluate_in_frame(
        &self,
        (session, frame_id): (&TargetSession, &str),
        prepared: &Prepared,
        operation: &'static str,
    ) -> Result<Returned, CallError> {
        self.evaluate_in_frame_with_closed_roots((session, frame_id), prepared, operation, None)
            .await
    }

    /// As [`Self::evaluate_in_frame`], optionally synchronizing closed author
    /// shadow roots into the frame's page-functions isolated world before
    /// evaluating a locator-backed isolated page function (ADR 0121).
    pub(crate) async fn evaluate_in_frame_with_closed_roots(
        &self,
        (session, frame_id): (&TargetSession, &str),
        prepared: &Prepared,
        operation: &'static str,
        sync_closed: Option<SyncMode>,
    ) -> Result<Returned, CallError> {
        evaluate_in_frame(
            &self.cdp,
            (session, frame_id),
            prepared,
            operation,
            sync_closed,
        )
        .await
    }

    /// Evaluates a prepared page function `prepared` in the main frame of
    /// this page: in the main world via `Runtime.evaluate`, or in the
    /// page-functions isolated world kept per frame and document in
    /// [`PageWorlds`], with its result walker installed once per context
    /// and called by handle (`Runtime.callFunctionOn`).
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of the operation `operation`.
    pub(crate) async fn evaluate(
        &self,
        prepared: &Prepared,
        operation: &'static str,
    ) -> Result<Returned, CallError> {
        self.evaluate_with_closed_roots(prepared, operation, None)
            .await
    }

    /// As [`Self::evaluate`], optionally synchronizing closed author shadow
    /// roots into the page-functions isolated world before evaluating a
    /// locator-backed isolated page function (ADR 0121).
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of the operation `operation`.
    pub(crate) async fn evaluate_with_closed_roots(
        &self,
        prepared: &Prepared,
        operation: &'static str,
        sync_closed: Option<SyncMode>,
    ) -> Result<Returned, CallError> {
        evaluate(&self.cdp, prepared, operation, sync_closed, false).await
    }

    /// Evaluates a locator-backed isolated page function lazily without an
    /// eager `DOM.getDocument(pierce: true)` before the first read on an
    /// unprobed document where no closed roots have been observed yet
    /// (`#4662` zero-cost invariant on non-closed-shadow cells), syncing
    /// eagerly once closed roots are known or dirtied and reprobing before
    /// executing the user callback if the passive `MutationObserver` flagged
    /// prior DOM mutations (ADR 0140).
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of the operation `operation`.
    pub(crate) async fn evaluate_lazy_closed_roots(
        &self,
        prepared: &Prepared,
        operation: &'static str,
    ) -> Result<Returned, CallError> {
        let sync_closed =
            if self.cdp.main_closed_roots_cached_present() || self.cdp.main_closed_roots_dirty() {
                Some(SyncMode::Cached)
            } else {
                None
            };
        evaluate(&self.cdp, prepared, operation, sync_closed, true).await
    }

    /// Transfers a single element captured in the guard world via
    /// `DOM.describeNode` + `DOM.resolveNode` into `world` (`World::Main` or
    /// `World::Isolated`) and runs `function` with `arg` through `walk.js`
    /// (ADRs 0085 and 0121). Returns `Ok(None)` if the element or document
    /// went away before evaluation so the caller may retry within its deadline.
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of `operation`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future mid-transfer stops sending further CDP commands;
    /// any unconsumed `goodfetch.guard.evalTargets` handle expires via its
    /// bounded TTL timer in `check.js`, and resolved remote-object handles
    /// stay scoped to the document's lifecycle.
    pub(crate) async fn evaluate_captured_element(
        &self,
        captured: CapturedTarget<'_>,
        take_call: &str,
        function: &str,
        arg: Option<&Value>,
        world: World,
        operation: &'static str,
    ) -> Result<Option<Returned>, CallError> {
        let call = &Call::Action { operation };
        let target_pair = captured.target.map(|s| (s, captured.frame));
        let source_object_id = match self
            .cdp
            .call_handle_for_object(
                captured.target,
                captured.guard_bundle,
                take_call,
                vec![json!(captured.eval_handle)],
            )
            .await
        {
            Ok(Some(object_id)) => object_id,
            Ok(None) => return Ok(None),
            Err(not_taken) if self.cdp.is_frame_gone(captured.target, &not_taken) => {
                self.forget_guard_on(captured.target, captured.frame, captured.guard_context);
                return Ok(None);
            }
            Err(not_taken) => {
                return Err(raise_for_target(&self.cdp, captured.target, call, &not_taken).await);
            }
        };

        let (target_context, walker_arg) = match world {
            World::Main => (None, Vec::new()),
            World::Isolated => match self
                .ensure_page_function_on(captured.target, captured.frame, call)
                .await
            {
                Ok(Some((pf_context, pf_walker))) => {
                    (Some(pf_context), vec![pf_walker.to_string()])
                }
                Ok(None) => {
                    self.cdp
                        .release_object(captured.target, source_object_id)
                        .await;
                    return Ok(None);
                }
                Err(error) => {
                    self.cdp
                        .release_object(captured.target, source_object_id)
                        .await;
                    return Err(error);
                }
            },
        };

        let target_object_id = match self
            .cdp
            .resolve_object_to_world(captured.target, source_object_id, target_context, None)
            .await
        {
            Ok(Some(object_id)) => object_id,
            Ok(None) => return Ok(None),
            Err(not_taken) if self.cdp.is_frame_gone(captured.target, &not_taken) => {
                if let Some(pf_context) = target_context {
                    forget_page_function(&self.cdp, target_pair, pf_context);
                }
                return Ok(None);
            }
            Err(not_taken) => {
                return Err(raise_for_target(&self.cdp, captured.target, call, &not_taken).await);
            }
        };

        let declaration = page_functions::prepare_on_element(function, arg, world);
        if world == World::Isolated {
            self.cdp.work().count(Row::PageReadCommands);
        }
        let outcome = self
            .cdp
            .call_page_function_on_object(
                captured.target,
                &target_object_id,
                &declaration,
                &walker_arg,
            )
            .await;
        self.cdp
            .release_object(captured.target, target_object_id)
            .await;
        match outcome {
            Ok(returned) => {
                if world == World::Main {
                    self.cdp.invalidate_closed_shadow_roots(captured.target);
                }
                Ok(Some(returned))
            }
            Err(not_taken) if self.cdp.is_frame_gone(captured.target, &not_taken) => {
                if let Some(pf_context) = target_context {
                    forget_page_function(&self.cdp, target_pair, pf_context);
                }
                Ok(None)
            }
            Err(not_taken) => {
                Err(raise_for_target(&self.cdp, captured.target, call, &not_taken).await)
            }
        }
    }

    async fn drop_eval_handle(&self, captured: &CapturedAll, drop_call: &str) {
        let _ = match captured.target.as_ref() {
            Some(session) => {
                self.cdp
                    .call_on_handle_on::<_, serde::de::IgnoredAny>(
                        session,
                        &captured.guard_bundle,
                        drop_call,
                        &captured.eval_handle,
                        false,
                    )
                    .await
            }
            None => {
                self.cdp
                    .call_on_handle::<_, serde::de::IgnoredAny>(
                        &captured.guard_bundle,
                        drop_call,
                        &captured.eval_handle,
                        false,
                    )
                    .await
            }
        };
    }

    async fn evaluate_empty_all_main(
        &self,
        captured: &CapturedAll,
        eval: &MainEvalAll<'_>,
    ) -> Result<Returned, CallError> {
        let prepared = prepare_empty_all_main(eval);
        match captured.target.as_ref() {
            Some(session) => {
                self.evaluate_in_frame((session, &captured.frame), &prepared, eval.operation)
                    .await
            }
            None => self.evaluate(&prepared, eval.operation).await,
        }
    }

    /// Transfers all elements captured by `collect_eval` in a frame's guard
    /// world into the main world via `DOM.describeNode` + `DOM.resolveNode`
    /// and invokes `locator.evaluate_all` or `locator.scroll_collect` with
    /// them without exposing `element.shadowRoot` to page scripts (ADR 0121).
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of `eval.operation`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops transfer; any unconsumed `evalTargets` entry
    /// expires via its bounded TTL timer in `check.js`.
    pub(crate) async fn evaluate_captured_all_main(
        &self,
        captured: &CapturedAll,
        eval: MainEvalAll<'_>,
    ) -> Result<Returned, CallError> {
        let call = &Call::Action {
            operation: eval.operation,
        };
        if captured.count == 0 {
            return self.evaluate_empty_all_main(captured, &eval).await;
        }
        let target = captured.target.as_ref();
        let object_group = next_object_group("goodfetch-eval-all");
        let mut resolved = Vec::with_capacity(usize::try_from(captured.count).unwrap_or(0));
        for index in 0..captured.count {
            let src = match self
                .cdp
                .call_handle_for_object(
                    target,
                    &captured.guard_bundle,
                    eval.get_item_call,
                    vec![json!(captured.eval_handle), json!(index)],
                )
                .await
            {
                Ok(Some(object_id)) => object_id,
                Ok(None) => continue,
                Err(not_taken) => {
                    if self.cdp.is_frame_gone(target, &not_taken) {
                        self.forget_guard_on(target, &captured.frame, captured.guard_context);
                    }
                    self.cdp.release_object_group(target, &object_group).await;
                    self.drop_eval_handle(captured, eval.drop_call).await;
                    return Err(raise_for_target(&self.cdp, target, call, &not_taken).await);
                }
            };
            match self
                .cdp
                .resolve_object_to_world(target, src, None, Some(&object_group))
                .await
            {
                Ok(Some(main_id)) => resolved.push(main_id),
                Ok(None) => {}
                Err(not_taken) => {
                    self.cdp.release_object_group(target, &object_group).await;
                    self.drop_eval_handle(captured, eval.drop_call).await;
                    return Err(raise_for_target(&self.cdp, target, call, &not_taken).await);
                }
            }
        }
        self.drop_eval_handle(captured, eval.drop_call).await;

        let Some((first, rest)) = resolved.split_first() else {
            self.cdp.release_object_group(target, &object_group).await;
            return self.evaluate_empty_all_main(captured, &eval).await;
        };
        let declaration = if eval.scroll_collect {
            page_functions::prepare_scroll_collect_on_elements_main(eval.function, eval.arg)
        } else {
            page_functions::prepare_on_elements_main(eval.function, eval.arg)
        };
        let outcome = self
            .cdp
            .call_page_function_on_object(target, first, &declaration, rest)
            .await;
        self.cdp.release_object_group(target, &object_group).await;
        match outcome {
            Ok(returned) => {
                self.cdp.invalidate_closed_shadow_roots(target);
                Ok(returned)
            }
            Err(not_taken) => Err(raise_for_target(&self.cdp, target, call, &not_taken).await),
        }
    }

    /// Evaluates a single captured match (`captured.count == 1`) in `World::Main`
    /// for `locator.wait_for_function` on documents holding closed shadow roots
    /// (ADR 0121). When `captured.count != 1` or the element/context went away
    /// mid-transfer, releases any guard handle and answers `{ missing: count }`
    /// so `until_truthy` keeps polling cleanly.
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of `eval.operation`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops transfer; any unconsumed `evalTargets` entry
    /// expires via its bounded TTL timer in `check.js`.
    pub(crate) async fn evaluate_captured_single_main(
        &self,
        captured: &CapturedAll,
        eval: MainEvalAll<'_>,
    ) -> Result<Returned, CallError> {
        let call = &Call::Action {
            operation: eval.operation,
        };
        let target = captured.target.as_ref();
        if captured.count != 1 {
            if captured.count > 0 {
                self.drop_eval_handle(captured, eval.drop_call).await;
            }
            return Ok(Returned::Walked(json!({ "missing": captured.count })));
        }
        let src = match self
            .cdp
            .call_handle_for_object(
                target,
                &captured.guard_bundle,
                eval.get_item_call,
                vec![json!(captured.eval_handle), json!(0)],
            )
            .await
        {
            Ok(Some(object_id)) => {
                self.drop_eval_handle(captured, eval.drop_call).await;
                object_id
            }
            Ok(None) => {
                self.drop_eval_handle(captured, eval.drop_call).await;
                return Ok(Returned::Walked(json!({ "missing": 0 })));
            }
            Err(not_taken) if self.cdp.is_frame_gone(target, &not_taken) => {
                self.forget_guard_on(target, &captured.frame, captured.guard_context);
                return Ok(Returned::Walked(json!({ "missing": 0 })));
            }
            Err(not_taken) => {
                self.drop_eval_handle(captured, eval.drop_call).await;
                return Err(raise_for_target(&self.cdp, target, call, &not_taken).await);
            }
        };
        let main_id = match self
            .cdp
            .resolve_object_to_world(target, src, None, None)
            .await
        {
            Ok(Some(object_id)) => object_id,
            Ok(None) => return Ok(Returned::Walked(json!({ "missing": 0 }))),
            Err(not_taken) if self.cdp.is_frame_gone(target, &not_taken) => {
                return Ok(Returned::Walked(json!({ "missing": 0 })));
            }
            Err(not_taken) => {
                return Err(raise_for_target(&self.cdp, target, call, &not_taken).await);
            }
        };
        let declaration = page_functions::prepare_on_element(eval.function, eval.arg, World::Main);
        let outcome = self
            .cdp
            .call_page_function_on_object(target, &main_id, &declaration, &[])
            .await;
        self.cdp.release_object(target, main_id).await;
        match outcome {
            Ok(returned) => {
                self.cdp.invalidate_closed_shadow_roots(target);
                Ok(returned)
            }
            Err(not_taken) if self.cdp.is_frame_gone(target, &not_taken) => {
                Ok(Returned::Walked(json!({ "missing": 0 })))
            }
            Err(not_taken) => Err(raise_for_target(&self.cdp, target, call, &not_taken).await),
        }
    }

    async fn ensure_page_function_on(
        &self,
        target: Option<&TargetSession>,
        frame: &str,
        call: &Call,
    ) -> Result<Option<(i64, Arc<str>)>, CallError> {
        ensure_page_function_in(&self.cdp, target.map(|s| (s, frame)), None, call).await
    }

    fn forget_guard_on(&self, target: Option<&TargetSession>, frame: &str, context: i64) {
        match target {
            Some(session) => self.cdp.worlds().forget_guard(&session.0, frame, context),
            None => self
                .cdp
                .worlds()
                .forget_main_guard(self.cdp.main_frame(), context),
        }
    }
}

fn prepare_empty_all_main(eval: &MainEvalAll<'_>) -> Prepared {
    if eval.scroll_collect {
        page_functions::prepare_empty_scroll_collect_main(eval.function, eval.arg)
    } else {
        page_functions::prepare_empty_locator_all(eval.function, eval.arg, World::Main)
    }
}

/// Evaluates `prepared`, a prepared page function, in the main frame of the
/// page `cdp` drives: in its main world (`Runtime.evaluate`), or in the page
/// functions' isolated world kept per frame and document in [`PageWorlds`]
/// with its result walker installed once per context and invoked by
/// remote-object handle (`Runtime.callFunctionOn`), outside any gesture's
/// turn (ADR 0085), for as long as it takes, as Playwright's `evaluate` has
/// no timeout. A document replaced under it is tried once more in the next
/// one.
///
/// # Errors
///
/// The browser's failure as the code of the operation `operation`.
async fn evaluate(
    cdp: &CdpPage,
    prepared: &Prepared,
    operation: &'static str,
    sync_closed: Option<SyncMode>,
    reprobe_on_mutation: bool,
) -> Result<Returned, CallError> {
    let call = &Call::Action { operation };
    match prepared {
        Prepared::Main(expression) => {
            let mut tries = 2;
            loop {
                tries -= 1;
                match cdp.evaluate(expression).await {
                    Ok(returned) => {
                        cdp.invalidate_closed_shadow_roots(None);
                        return Ok(returned);
                    }
                    Err(not_taken) if not_taken.context_gone() && tries > 0 => {}
                    Err(not_taken) => return Err(cdp.raised(call, &not_taken).await),
                }
            }
        }
        Prepared::Isolated(call_on_handle) => {
            evaluate_isolated_in(
                cdp,
                None,
                call_on_handle,
                call,
                sync_closed,
                reprobe_on_mutation,
            )
            .await
        }
    }
}

/// Evaluates `prepared` in `(session, frame_id)`: in the frame's main world or
/// its kept page-functions isolated world in [`PageWorlds`] (ADR 0085).
async fn evaluate_in_frame(
    cdp: &CdpPage,
    (session, frame_id): (&TargetSession, &str),
    prepared: &Prepared,
    operation: &'static str,
    sync_closed: Option<SyncMode>,
) -> Result<Returned, CallError> {
    let call = &Call::Action { operation };
    match prepared {
        Prepared::Main(expression) => {
            let mut tries = 2;
            loop {
                tries -= 1;
                match cdp
                    .evaluate_in_frame_main_world((session, frame_id), expression)
                    .await
                {
                    Ok(Some(returned)) => {
                        cdp.invalidate_closed_shadow_roots(Some(session));
                        return Ok(returned);
                    }
                    Ok(None) if tries > 0 => {}
                    Ok(None) => {
                        return Err(CallError::protocol(
                            ProtocolFailure::InternalError,
                            format!(
                                "the frame's document went away while evaluating `{operation}`"
                            ),
                        ));
                    }
                    Err(not_taken)
                        if cdp.is_frame_gone(Some(session), &not_taken)
                            && !not_taken.target_gone()
                            && tries > 0 => {}
                    Err(not_taken) => {
                        return Err(raise_for_target(cdp, Some(session), call, &not_taken).await);
                    }
                }
            }
        }
        Prepared::Isolated(call_on_handle) => {
            evaluate_isolated_in(
                cdp,
                Some((session, frame_id)),
                call_on_handle,
                call,
                sync_closed,
                false,
            )
            .await
        }
    }
}

/// Installs the page-function walker bundle in `context` for `target`,
/// returning `Ok(None)` when the frame went away and the caller should retry
/// (`attempt: Some(n)` retries only on `n == 0 && !target_gone()`; `None`
/// returns `Ok(None)` on any frame-gone error for best-effort transfer setup).
async fn install_page_function_walker_in(
    cdp: &CdpPage,
    target: Option<(&TargetSession, &str)>,
    context: i64,
    generation: WorldGeneration,
    attempt: Option<usize>,
    call: &Call,
) -> Result<Option<Arc<str>>, CallError> {
    let work = cdp.work();
    let worlds = cdp.worlds();
    let target_session = target.map(|(session, _)| session);
    work.count(Row::PageReadCommands);
    let installed = match target {
        Some((session, _)) => {
            cdp.install_page_function_walker_on(
                session,
                context,
                page_functions::walker_installer(),
            )
            .await
        }
        None => {
            cdp.install_page_function_walker(context, page_functions::walker_installer())
                .await
        }
    };
    match installed {
        Ok(Ok(Some(object_id))) => {
            let handle: Arc<str> = Arc::from(object_id);
            match target {
                Some((session, frame)) => {
                    worlds.keep_page_function_walker(
                        &session.0,
                        frame,
                        context,
                        Arc::clone(&handle),
                        generation,
                    );
                }
                None => {
                    worlds.keep_main_page_function_walker(
                        cdp.main_frame(),
                        context,
                        Arc::clone(&handle),
                        generation,
                    );
                }
            }
            Ok(Some(handle))
        }
        Ok(Ok(None)) => Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "the browser returned no remote-object handle for the page-function walker",
        )),
        Ok(Err(thrown)) => Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "installing the page-function walker threw in the page: {}",
                thrown.0
            ),
        )),
        Err(not_taken) => {
            let retry = match attempt {
                Some(n) => should_retry_page_function(cdp, target, context, n, &not_taken),
                None if cdp.is_frame_gone(target_session, &not_taken) => {
                    forget_page_function(cdp, target, context);
                    true
                }
                None => false,
            };
            if retry {
                return Ok(None);
            }
            Err(raise_for_target(cdp, target_session, call, &not_taken).await)
        }
    }
}

/// Invokes `call_on_handle` on `walker` in `target` (or the main frame when
/// `None`) and counts the C2 page-read command.
async fn call_page_function_target(
    cdp: &CdpPage,
    target: Option<(&TargetSession, &str)>,
    walker: &str,
    call_on_handle: &str,
    dom_mode: WalkerDomMode,
) -> Result<Returned, NotTaken> {
    cdp.work().count(Row::PageReadCommands);
    match target {
        Some((session, _)) => {
            cdp.call_page_function_on(session, walker, call_on_handle, dom_mode)
                .await
        }
        None => {
            cdp.call_page_function(walker, call_on_handle, dom_mode)
                .await
        }
    }
}

/// Ensures the page-functions isolated world and walker handle exist in
/// `target` (or the main frame when `None`), returning `Ok(None)` when the
/// frame went away and the caller should retry.
async fn ensure_page_function_in(
    cdp: &CdpPage,
    target: Option<(&TargetSession, &str)>,
    attempt: Option<usize>,
    call: &Call,
) -> Result<Option<(i64, Arc<str>)>, CallError> {
    let work = cdp.work();
    let worlds = cdp.worlds();
    let target_session = target.map(|(session, _)| session);
    let (kept_context, kept_walker, generation) = match target {
        Some((session, frame)) => worlds.page_function(&session.0, frame),
        None => worlds.main_page_function(cdp.main_frame()),
    };
    let context = if let Some(context) = kept_context {
        context
    } else {
        work.count(Row::PageReadCommands);
        work.count(Row::PageReadDocumentWorlds);
        let made_result = match target {
            Some((session, frame)) => cdp.page_function_world_on(session, frame).await,
            None => cdp.page_function_world().await,
        };
        let made = match made_result {
            Ok(made) => made,
            Err(not_taken)
                if cdp.is_frame_gone(target_session, &not_taken)
                    && attempt.is_none_or(|n| n == 0 && !not_taken.target_gone()) =>
            {
                return Ok(None);
            }
            Err(not_taken) => {
                return Err(raise_for_target(cdp, target_session, call, &not_taken).await);
            }
        };
        let already_created = match target {
            Some((session, frame)) => {
                worlds.keep_page_function_world(&session.0, frame, made, generation)
            }
            None => worlds.keep_main_page_function_world(cdp.main_frame(), made, generation),
        };
        if already_created {
            work.count(Row::PageReadWorldCreations);
        }
        made
    };
    if let Some(walker) = kept_walker {
        return Ok(Some((context, walker)));
    }
    let Some(walker) =
        install_page_function_walker_in(cdp, target, context, generation, attempt, call).await?
    else {
        return Ok(None);
    };
    Ok(Some((context, walker)))
}

/// Runs an isolated-world page function `call_on_handle` in `target` (the main
/// frame when `None`), creating the world and installing the walker bundle at
/// most once per frame and document and counting C2's work (ADR 0140).
async fn evaluate_isolated_in(
    cdp: &CdpPage,
    target: Option<(&TargetSession, &str)>,
    call_on_handle: &str,
    call: &Call,
    mut sync_closed: Option<SyncMode>,
    reprobe_on_mutation: bool,
) -> Result<Returned, CallError> {
    let target_session = target.map(|(session, _)| session);
    let frame_id = target.map_or_else(|| cdp.main_frame(), |(_, frame)| frame);

    for attempt in 0..2 {
        let Some((context, walker)) =
            ensure_page_function_in(cdp, target, Some(attempt), call).await?
        else {
            continue;
        };
        if reprobe_on_mutation
            && target.is_none()
            && sync_closed.is_none()
            && (cdp.main_closed_roots_cached_present() || cdp.main_closed_roots_dirty())
        {
            let mode = if attempt > 0 {
                SyncMode::AfterMiss
            } else {
                SyncMode::Cached
            };
            sync_closed = Some(mode);
        }
        let sync_res = async |mode| -> Result<Option<SyncResult>, CallError> {
            let synced = cdp
                .sync_page_function_closed_shadow_roots(target_session, frame_id, context, mode)
                .await;
            if synced.failed_sync() {
                fail_closed_shadow_sync(cdp, target, context, attempt, synced, call)?;
                return Ok(None);
            }
            Ok(Some(synced))
        };
        let mut sync = match sync_closed {
            None => SyncResult::unprobed(cdp.closed_shadow_epoch(target_session)),
            Some(mode) => {
                let Some(synced) = sync_res(mode).await? else {
                    continue;
                };
                synced
            }
        };
        let check_mutation = sync_closed.is_some() || reprobe_on_mutation;
        if check_mutation && sync.epoch != cdp.closed_shadow_epoch(target_session) {
            cdp.note_dom_mutation(target_session);
            let Some(synced) = sync_res(SyncMode::AfterMiss).await? else {
                sync_closed = Some(SyncMode::AfterMiss);
                continue;
            };
            sync = synced;
        }
        let dom_mode = if !check_mutation {
            WalkerDomMode::Plain
        } else if sync.probed() {
            WalkerDomMode::AfterSync
        } else {
            WalkerDomMode::BailIfMutated
        };
        match call_page_function_target(cdp, target, &walker, call_on_handle, dom_mode).await {
            Ok(returned) if returned.is_dom_mutated_before() => {
                cdp.note_dom_mutation(target_session);
                if sync_res(SyncMode::AfterMiss).await?.is_none() {
                    sync_closed = Some(SyncMode::AfterMiss);
                    continue;
                }
                match call_page_function_target(
                    cdp,
                    target,
                    &walker,
                    call_on_handle,
                    WalkerDomMode::AfterSync,
                )
                .await
                {
                    Ok(rechecked) => return Ok(rechecked),
                    Err(not_taken)
                        if should_retry_page_function(
                            cdp, target, context, attempt, &not_taken,
                        ) =>
                    {
                        sync_closed = Some(SyncMode::AfterMiss);
                    }
                    Err(not_taken) => {
                        return Err(raise_for_target(cdp, target_session, call, &not_taken).await);
                    }
                }
            }
            Ok(returned) => return Ok(returned),
            Err(not_taken)
                if should_retry_page_function(cdp, target, context, attempt, &not_taken) => {}
            Err(not_taken) => {
                return Err(raise_for_target(cdp, target_session, call, &not_taken).await);
            }
        }
    }
    unreachable!("invariant: loop always returns within two attempts")
}

fn forget_page_function(cdp: &CdpPage, target: Option<(&TargetSession, &str)>, context: i64) {
    match target {
        Some((session, frame)) => cdp
            .worlds()
            .forget_page_function(&session.0, frame, context),
        None => cdp
            .worlds()
            .forget_main_page_function(cdp.main_frame(), context),
    }
}

fn fail_closed_shadow_sync(
    cdp: &CdpPage,
    target: Option<(&TargetSession, &str)>,
    context: i64,
    attempt: usize,
    sync: SyncResult,
    call: &Call,
) -> Result<(), CallError> {
    if sync.context_gone() && attempt == 0 {
        forget_page_function(cdp, target, context);
        return Ok(());
    }
    let op = match call {
        Call::Action { operation } => *operation,
        _ => "evaluate",
    };
    Err(CallError::protocol(
        ProtocolFailure::InternalError,
        format!("closed shadow-root synchronization failed during `{op}`"),
    ))
}

fn should_retry_page_function(
    cdp: &CdpPage,
    target: Option<(&TargetSession, &str)>,
    context: i64,
    attempt: usize,
    not_taken: &NotTaken,
) -> bool {
    let target_session = target.map(|(session, _)| session);
    if !cdp.is_frame_gone(target_session, not_taken) {
        return false;
    }
    forget_page_function(cdp, target, context);
    attempt == 0 && !not_taken.target_gone()
}
