//! A Page's reads (ADR 0146): the engine's reads of a frame's document, a
//! page function's evaluation, the document's serialization and its URL,
//! and a Gesture's calls into the guard's world the Page keeps
//! ([`PageWorlds`]), each sent through the CDP module's primitives. A call
//! of the Page API reads once its Page's owner granted it ([`Reads`], from
//! `PageOwner::reads`), one round trip; the Page's own work, its
//! navigations' judgements and its parts' reads, reads as the owner's own.
//!
//! Size: one concern, the single `Reads` boundary that pairs a page's
//! [`PageWorlds`] with CDP document reads, guard-world gesture calls, and
//! closed-shadow cross-world evaluation transfers.

use std::sync::Arc;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::sync::{AtomicU64, Ordering};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::cdp::{
    CdpPage, ClosedRootsSync, CurrentDocument, KeyPress, NotTaken, SerializedDocument,
    TargetSession,
};
use crate::errors::{Call, Unanswered};
use crate::gesture_order::GestureTurn;
use crate::page_functions::{self, Prepared, Returned};
use crate::page_worlds::PageWorlds;
use goodfetch_protocol::page::functions::World;
use serde_json::json;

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

/// All matched elements captured in the main frame's guard world awaiting
/// main-world transfer (`locator.evaluate_all`, `locator.wait_for_function`,
/// `locator.scroll_collect`, ADR 0121).
pub(crate) struct CapturedAll {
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

/// How an isolated page-function read synchronizes closed author shadow roots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClosedRootSync {
    /// Do not touch closed shadow roots (page-level calls and pure XPath).
    None,
    /// Honor per-document `ClosedRootsStatus::None` cache (0 extra CDP commands
    /// on normal documents; 1 `DOM.getDocument` on closed-root documents).
    Cached,
    /// Force a fresh `DOM.getDocument` probe even if `None` was cached (for
    /// polling fallbacks discovering dynamically attached closed roots).
    Force,
}

/// Monotonic counter minting a unique per-call CDP `objectGroup` suffix so
/// concurrent `PageEvent::read` calls never release each other's live
/// `objectId`s via `Runtime.releaseObjectGroup`.
static NEXT_EVAL_ALL_GROUP: AtomicU64 = AtomicU64::new(1);

fn next_eval_all_object_group() -> String {
    let id = NEXT_EVAL_ALL_GROUP.fetch_add(1, Ordering::Relaxed);
    format!("goodfetch-eval-all-{id}")
}

/// The engine's reads of one Page's frames: the locator waits' checks,
/// `page.read`'s fields and a handler page's reads, granted by its owner,
/// or its own work's.
pub(crate) struct Reads {
    cdp: CdpPage,
}

impl Reads {
    /// The reads of the page `cdp` drives: a call's once its Page's owner
    /// granted them, or the Page's own work's, which needs no grant.
    pub(crate) fn of(cdp: CdpPage) -> Self {
        Self { cdp }
    }

    /// These reads with each command they send counted on `row` as well,
    /// as a guard's check counts its own and `page.read` its own (ADR 0140).
    pub(crate) fn counting(&self, row: Row) -> Self {
        Self {
            cdp: self.cdp.counting(row),
        }
    }

    /// Calls `function`, a JavaScript function's source, with `argument` in
    /// the guard's isolated world of the frame `frame`'s document, made on
    /// the frame's first read in that document and kept in [`PageWorlds`]
    /// until `Page.frameNavigated` or detach, outside any gesture's turn:
    /// the reads engine scripts make of a frame, such as live hiding's
    /// (ADR 0047). Decodes `result.value` straight into `R` from the CDP
    /// frame's bytes with no intermediate `serde_json::Value` (ADR 0140's C1).
    /// A function that throws answers none. If Chromium dropped the kept
    /// context, the world is made again and the read still answers.
    ///
    /// The one way an engine read reaches a frame, so it counts C2's work
    /// (ADR 0140): each command it sends, each document's world creation,
    /// and any creation past a document's first.
    ///
    /// # Errors
    ///
    /// When the frame or its document went, or the answer does not decode as
    /// `R`.
    pub(crate) async fn in_frame_typed<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        frame: &str,
        function: &str,
        argument: A,
    ) -> Result<Option<R>, NotTaken> {
        let work = self.cdp.work();
        let worlds = self.cdp.worlds();

        let mut last_gone = None;
        for _ in 0..2 {
            let (context, already_created) = worlds
                .get_or_create_main_guard(frame, || async {
                    work.count(Row::PageReadCommands);
                    work.count(Row::PageReadDocumentWorlds);
                    self.cdp.guard_world(frame).await
                })
                .await?;
            if already_created {
                work.count(Row::PageReadWorldCreations);
            }
            work.count(Row::PageReadCommands);
            match self
                .cdp
                .call_in_world::<A, R>(context, function, &argument)
                .await
            {
                Ok(value) => return Ok(value.unwrap_or(None)),
                Err(not_taken) if not_taken.context_gone() => {
                    worlds.forget_main_guard(frame, context);
                    last_gone = Some(not_taken);
                }
                Err(not_taken) => return Err(not_taken),
            }
        }
        Err(last_gone.expect("invariant: loop exits only after recording ContextGone"))
    }

    /// Calls `function` with `argument` in the guard's isolated world of the
    /// page's main frame, outside any gesture's turn, as
    /// [`in_frame_typed`](Self::in_frame_typed) does: the locator waits'
    /// checks and a navigation's composed detection read. A document gone or
    /// not there yet, or a function that throws, answers none.
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of the operation `operation`.
    pub(crate) async fn in_page<A: Serialize + Sync>(
        &self,
        function: &str,
        argument: A,
        operation: &'static str,
    ) -> Result<Option<Value>, CallError> {
        self.in_page_typed(function, argument, operation).await
    }

    /// As [`in_page`](Self::in_page), decoding `result.value` straight into
    /// `R` from the CDP frame's bytes with no intermediate `serde_json::Value`
    /// (ADR 0140's C1). An answer that does not decode as `R` fails with
    /// `operation`'s error code.
    ///
    /// # Errors
    ///
    /// The browser's failure or an unreadable answer as the code of
    /// `operation`.
    pub(crate) async fn in_page_typed<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        function: &str,
        argument: A,
        operation: &'static str,
    ) -> Result<Option<R>, CallError> {
        match self
            .in_frame_typed::<A, R>(self.cdp.main_frame(), function, argument)
            .await
        {
            Ok(value) => Ok(value),
            Err(not_taken) if not_taken.context_gone() => Ok(None),
            Err(not_taken) => Err(self
                .cdp
                .raised(&Call::Action { operation }, &not_taken)
                .await),
        }
    }

    /// Calls `call` on the guard's kept helper bundle (`installer`) in the
    /// guard's isolated world of the page's main frame, outside any gesture's
    /// turn: the locator waits' checks (ADR 0140's C3). The world is made
    /// once per document and `installer` is evaluated once per context via
    /// `Runtime.evaluate` (`returnByValue: false`), keeping its remote-object
    /// handle in [`PageWorlds`] until `Page.frameNavigated` or detach. Decodes
    /// `result.value` straight into `R` from the CDP frame's bytes (ADR 0140's
    /// C1). A document gone or not there yet answers `None`.
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of the operation `operation`.
    pub(crate) async fn call_guard<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        installer: &str,
        call: &str,
        argument: &A,
        operation: &'static str,
    ) -> Result<Option<R>, CallError> {
        Ok(self
            .call_guard_with_bundle(installer, call, argument, operation)
            .await?
            .map(|(value, _, _)| value))
    }

    /// As [`Self::call_guard`], also returning the active `(context, bundle)`
    /// handle that actually executed the call (including after a `ContextGone`
    /// retry) so callers holding captured `evalTargets` handles never retain a
    /// stale pre-retry bundle.
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of the operation `operation`.
    pub(crate) async fn call_guard_with_bundle<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        installer: &str,
        call: &str,
        argument: &A,
        operation: &'static str,
    ) -> Result<Option<(R, i64, Arc<str>)>, CallError> {
        let work = self.cdp.work();
        let frame = self.cdp.main_frame();
        let worlds = self.cdp.worlds();

        for attempt in 0..2 {
            let Some((context, bundle)) = self.ensure_guard_bundle(installer, operation).await?
            else {
                if attempt == 0 {
                    continue;
                }
                return Ok(None);
            };
            work.count(Row::PageReadCommands);
            match self
                .cdp
                .call_on_handle::<A, R>(&bundle, call, argument, true)
                .await
            {
                Ok(value) => {
                    return Ok(value
                        .unwrap_or(None)
                        .map(|decoded| (decoded, context, bundle)));
                }
                Err(not_taken) if not_taken.context_gone() => {
                    worlds.forget_main_guard(frame, context);
                    if attempt == 0 {
                        continue;
                    }
                    return Ok(None);
                }
                Err(not_taken) => {
                    return Err(self
                        .cdp
                        .raised(&Call::Action { operation }, &not_taken)
                        .await);
                }
            }
        }
        Ok(None)
    }

    /// Returns the guard isolated world context and installed helper bundle
    /// handle for the main frame, creating and installing them once per
    /// document, or `Ok(None)` when the document went away.
    async fn ensure_guard_bundle(
        &self,
        installer: &str,
        operation: &'static str,
    ) -> Result<Option<(i64, Arc<str>)>, CallError> {
        let work = self.cdp.work();
        let frame = self.cdp.main_frame();
        let worlds = self.cdp.worlds();
        let (kept_context, mut kept_bundle, mut generation) = worlds.main_guard_bundle(frame);
        let context = if let Some(context) = kept_context {
            context
        } else {
            match worlds
                .get_or_create_main_guard(frame, || {
                    work.count(Row::PageReadCommands);
                    work.count(Row::PageReadDocumentWorlds);
                    self.cdp.guard_world(frame)
                })
                .await
            {
                Ok((made, already_created)) => {
                    if already_created {
                        work.count(Row::PageReadWorldCreations);
                    }
                    let (_, bundle, next_generation) = worlds.main_guard_bundle(frame);
                    kept_bundle = bundle;
                    generation = next_generation;
                    made
                }
                Err(not_taken) if not_taken.context_gone() => return Ok(None),
                Err(not_taken) => {
                    return Err(self
                        .cdp
                        .raised(&Call::Action { operation }, &not_taken)
                        .await);
                }
            }
        };
        if let Some(bundle) = kept_bundle {
            return Ok(Some((context, bundle)));
        }
        work.count(Row::PageReadCommands);
        match self.cdp.install_guard_bundle(context, installer).await {
            Ok(Ok(Some(object_id))) => {
                let handle: Arc<str> = Arc::from(object_id);
                if worlds.keep_main_guard_bundle(frame, context, Arc::clone(&handle), generation) {
                    work.count(Row::ActionScriptSends);
                }
                Ok(Some((context, handle)))
            }
            Ok(Ok(None)) => Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "the browser returned no remote-object handle for the guard bundle",
            )),
            Ok(Err(thrown)) => Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "installing the guard bundle threw in the page: {}",
                    thrown.0
                ),
            )),
            Err(not_taken) if not_taken.context_gone() => {
                worlds.forget_main_guard(frame, context);
                Ok(None)
            }
            Err(not_taken) => Err(self
                .cdp
                .raised(&Call::Action { operation }, &not_taken)
                .await),
        }
    }

    /// As [`in_page_typed`](Self::in_page_typed), answering `Ok(None)` when
    /// the document answered a shape that does not decode as `R`, for
    /// best-effort reads such as navigation detectors and live hiding.
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of `operation`.
    pub(crate) async fn in_page_if_readable<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        function: &str,
        argument: A,
        operation: &'static str,
    ) -> Result<Option<R>, CallError> {
        match self
            .in_frame_typed::<A, R>(self.cdp.main_frame(), function, argument)
            .await
        {
            Ok(value) => Ok(value),
            Err(not_taken) if not_taken.context_gone() || not_taken.is_unreadable() => Ok(None),
            Err(not_taken) => Err(self
                .cdp
                .raised(&Call::Action { operation }, &not_taken)
                .await),
        }
    }

    /// Ensures the guard isolated world and helper bundle are installed in the
    /// main frame, returning `(context, bundle_object_id)` or `Ok(None)` when
    /// the document went away.
    pub(crate) async fn ensure_main_guard_bundle(
        &self,
        installer: &str,
        operation: &'static str,
    ) -> Result<Option<(i64, Arc<str>)>, CallError> {
        self.ensure_guard_bundle(installer, operation).await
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
        self.evaluate_with_closed_roots(prepared, operation, ClosedRootSync::None)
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
        sync_closed: ClosedRootSync,
    ) -> Result<Returned, CallError> {
        evaluate(&self.cdp, prepared, operation, sync_closed).await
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
            Err(not_taken) if not_taken.context_gone() => {
                self.forget_guard_on(captured.target, captured.frame, captured.guard_context);
                return Ok(None);
            }
            Err(not_taken) => return Err(self.cdp.raised(call, &not_taken).await),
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
            Err(not_taken) if not_taken.context_gone() => {
                if let Some(pf_context) = target_context {
                    self.forget_page_function_on(captured.target, captured.frame, pf_context);
                }
                return Ok(None);
            }
            Err(not_taken) => return Err(self.cdp.raised(call, &not_taken).await),
        };

        let declaration = page_functions::prepare_on_element(function, arg, world);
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
            Ok(mut returned) => {
                strip_dom_mutated(&mut returned);
                if world == World::Main {
                    self.cdp.worlds().invalidate_closed_roots_if_none(
                        captured.target.map(|session| session.0.as_str()),
                        captured.frame,
                    );
                }
                Ok(Some(returned))
            }
            Err(not_taken) if not_taken.context_gone() => {
                if let Some(pf_context) = target_context {
                    self.forget_page_function_on(captured.target, captured.frame, pf_context);
                }
                Ok(None)
            }
            Err(not_taken) => Err(self.cdp.raised(call, &not_taken).await),
        }
    }

    /// Transfers all elements captured by `collect_eval` in the main frame's
    /// guard world into the main world via `DOM.describeNode` +
    /// `DOM.resolveNode` and invokes `locator.evaluate_all` or
    /// `locator.scroll_collect` with them without exposing `element.shadowRoot`
    /// to page scripts (ADR 0121).
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of `eval.operation`.
    pub(crate) async fn evaluate_captured_all_main(
        &self,
        captured: &CapturedAll,
        eval: MainEvalAll<'_>,
    ) -> Result<Returned, CallError> {
        let call = &Call::Action {
            operation: eval.operation,
        };
        if captured.count == 0 {
            let empty = if eval.scroll_collect {
                page_functions::prepare_empty_scroll_collect_main(eval.function, eval.arg)
            } else {
                page_functions::prepare_empty_elements_main(eval.function, eval.arg)
            };
            return self.evaluate(&empty, eval.operation).await;
        }
        let object_group = next_eval_all_object_group();
        let mut resolved = Vec::with_capacity(usize::try_from(captured.count).unwrap_or(0));
        for index in 0..captured.count {
            let src = match self
                .cdp
                .call_handle_for_object(
                    None,
                    &captured.guard_bundle,
                    eval.get_item_call,
                    vec![json!(captured.eval_handle), json!(index)],
                )
                .await
            {
                Ok(Some(object_id)) => object_id,
                Ok(None) => continue,
                Err(not_taken) => {
                    if not_taken.context_gone() {
                        self.cdp.forget_main_guard_world(captured.guard_context);
                    }
                    self.cdp.release_object_group(None, &object_group).await;
                    let _ = self
                        .cdp
                        .call_on_handle::<_, serde::de::IgnoredAny>(
                            &captured.guard_bundle,
                            eval.drop_call,
                            &captured.eval_handle,
                            false,
                        )
                        .await;
                    return Err(self.cdp.raised(call, &not_taken).await);
                }
            };
            match self
                .cdp
                .resolve_object_to_world(None, src, None, Some(&object_group))
                .await
            {
                Ok(Some(main_id)) => resolved.push(main_id),
                Ok(None) => {}
                Err(not_taken) => {
                    self.cdp.release_object_group(None, &object_group).await;
                    let _ = self
                        .cdp
                        .call_on_handle::<_, serde::de::IgnoredAny>(
                            &captured.guard_bundle,
                            eval.drop_call,
                            &captured.eval_handle,
                            false,
                        )
                        .await;
                    return Err(self.cdp.raised(call, &not_taken).await);
                }
            }
        }
        let _ = self
            .cdp
            .call_on_handle::<_, serde::de::IgnoredAny>(
                &captured.guard_bundle,
                eval.drop_call,
                &captured.eval_handle,
                false,
            )
            .await;

        let Some((first, rest)) = resolved.split_first() else {
            self.cdp.release_object_group(None, &object_group).await;
            let empty = if eval.scroll_collect {
                page_functions::prepare_empty_scroll_collect_main(eval.function, eval.arg)
            } else {
                page_functions::prepare_empty_elements_main(eval.function, eval.arg)
            };
            return self.evaluate(&empty, eval.operation).await;
        };
        let declaration = if eval.scroll_collect {
            page_functions::prepare_scroll_collect_on_elements_main(eval.function, eval.arg)
        } else {
            page_functions::prepare_on_elements_main(eval.function, eval.arg)
        };
        let outcome = self
            .cdp
            .call_page_function_on_object(None, first, &declaration, rest)
            .await;
        self.cdp.release_object_group(None, &object_group).await;
        match outcome {
            Ok(returned) => {
                self.cdp
                    .worlds()
                    .invalidate_closed_roots_if_none(None, self.cdp.main_frame());
                Ok(returned)
            }
            Err(not_taken) => Err(self.cdp.raised(call, &not_taken).await),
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
    pub(crate) async fn evaluate_captured_single_main(
        &self,
        captured: &CapturedAll,
        eval: MainEvalAll<'_>,
    ) -> Result<Returned, CallError> {
        let call = &Call::Action {
            operation: eval.operation,
        };
        if captured.count != 1 {
            if captured.count > 0 {
                let _ = self
                    .cdp
                    .call_on_handle::<_, serde::de::IgnoredAny>(
                        &captured.guard_bundle,
                        eval.drop_call,
                        &captured.eval_handle,
                        false,
                    )
                    .await;
            }
            return Ok(Returned::Walked(json!({ "missing": captured.count })));
        }
        let src = match self
            .cdp
            .call_handle_for_object(
                None,
                &captured.guard_bundle,
                eval.get_item_call,
                vec![json!(captured.eval_handle), json!(0)],
            )
            .await
        {
            Ok(Some(object_id)) => {
                let _ = self
                    .cdp
                    .call_on_handle::<_, serde::de::IgnoredAny>(
                        &captured.guard_bundle,
                        eval.drop_call,
                        &captured.eval_handle,
                        false,
                    )
                    .await;
                object_id
            }
            Ok(None) => {
                let _ = self
                    .cdp
                    .call_on_handle::<_, serde::de::IgnoredAny>(
                        &captured.guard_bundle,
                        eval.drop_call,
                        &captured.eval_handle,
                        false,
                    )
                    .await;
                return Ok(Returned::Walked(json!({ "missing": 0 })));
            }
            Err(not_taken) if not_taken.context_gone() => {
                self.cdp.forget_main_guard_world(captured.guard_context);
                return Ok(Returned::Walked(json!({ "missing": 0 })));
            }
            Err(not_taken) => {
                let _ = self
                    .cdp
                    .call_on_handle::<_, serde::de::IgnoredAny>(
                        &captured.guard_bundle,
                        eval.drop_call,
                        &captured.eval_handle,
                        false,
                    )
                    .await;
                return Err(self.cdp.raised(call, &not_taken).await);
            }
        };
        let main_id = match self
            .cdp
            .resolve_object_to_world(None, src, None, None)
            .await
        {
            Ok(Some(object_id)) => object_id,
            Ok(None) => return Ok(Returned::Walked(json!({ "missing": 0 }))),
            Err(not_taken) if not_taken.context_gone() => {
                return Ok(Returned::Walked(json!({ "missing": 0 })));
            }
            Err(not_taken) => return Err(self.cdp.raised(call, &not_taken).await),
        };
        let declaration = page_functions::prepare_on_element(eval.function, eval.arg, World::Main);
        let outcome = self
            .cdp
            .call_page_function_on_object(None, &main_id, &declaration, &[])
            .await;
        self.cdp.release_object(None, main_id).await;
        match outcome {
            Ok(returned) => {
                self.cdp
                    .worlds()
                    .invalidate_closed_roots_if_none(None, self.cdp.main_frame());
                Ok(returned)
            }
            Err(not_taken) if not_taken.context_gone() => {
                Ok(Returned::Walked(json!({ "missing": 0 })))
            }
            Err(not_taken) => Err(self.cdp.raised(call, &not_taken).await),
        }
    }

    async fn ensure_page_function_on(
        &self,
        target: Option<&TargetSession>,
        frame: &str,
        call: &Call,
    ) -> Result<Option<(i64, Arc<str>)>, CallError> {
        let work = self.cdp.work();
        let worlds = self.cdp.worlds();
        let (kept_context, kept_walker, generation) = match target {
            Some(session) => worlds.page_function(&session.0, frame),
            None => worlds.main_page_function(frame),
        };
        let context = if let Some(context) = kept_context {
            context
        } else {
            work.count(Row::PageReadCommands);
            work.count(Row::PageReadDocumentWorlds);
            let made = match self.cdp.page_function_world_on(target, frame).await {
                Ok(made) => made,
                Err(not_taken) if not_taken.context_gone() => return Ok(None),
                Err(not_taken) => return Err(self.cdp.raised(call, &not_taken).await),
            };
            let already_created = match target {
                Some(session) => {
                    worlds.keep_page_function_world(&session.0, frame, made, generation)
                }
                None => worlds.keep_main_page_function_world(frame, made, generation),
            };
            if already_created {
                work.count(Row::PageReadWorldCreations);
            }
            made
        };
        if let Some(walker) = kept_walker {
            return Ok(Some((context, walker)));
        }
        work.count(Row::PageReadCommands);
        match self
            .cdp
            .install_page_function_walker_on(target, context, page_functions::walker_installer())
            .await
        {
            Ok(Ok(Some(object_id))) => {
                let handle: Arc<str> = Arc::from(object_id);
                match target {
                    Some(session) => {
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
                            frame,
                            context,
                            Arc::clone(&handle),
                            generation,
                        );
                    }
                }
                Ok(Some((context, handle)))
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
            Err(not_taken) if not_taken.context_gone() => {
                self.forget_page_function_on(target, frame, context);
                Ok(None)
            }
            Err(not_taken) => Err(self.cdp.raised(call, &not_taken).await),
        }
    }

    fn forget_guard_on(&self, target: Option<&TargetSession>, frame: &str, context: i64) {
        match target {
            Some(session) => self.cdp.forget_guard_world_on((session, frame), context),
            None => self.cdp.forget_main_guard_world(context),
        }
    }

    fn forget_page_function_on(&self, target: Option<&TargetSession>, frame: &str, context: i64) {
        match target {
            Some(session) => self
                .cdp
                .worlds()
                .forget_page_function(&session.0, frame, context),
            None => self.cdp.worlds().forget_main_page_function(frame, context),
        }
    }
}

/// Removes the internal `dom_mutated` flag emitted by the isolated walker when
/// DOM nodes were added or removed since the last check, returning whether it
/// was set.
fn strip_dom_mutated(returned: &mut Returned) -> bool {
    match returned {
        Returned::Walked(Value::Object(map)) => map
            .remove("dom_mutated")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        _ => false,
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
    sync_closed: ClosedRootSync,
) -> Result<Returned, CallError> {
    let call = &Call::Action { operation };
    match prepared {
        Prepared::Main(expression) => {
            let mut tries = 2;
            loop {
                tries -= 1;
                match cdp.evaluate(expression).await {
                    Ok(returned) => {
                        cdp.worlds()
                            .invalidate_closed_roots_if_none(None, cdp.main_frame());
                        return Ok(returned);
                    }
                    Err(not_taken) if not_taken.context_gone() && tries > 0 => {}
                    Err(not_taken) => return Err(cdp.raised(call, &not_taken).await),
                }
            }
        }
        Prepared::Isolated(call_on_handle) => {
            evaluate_isolated(cdp, call_on_handle, call, sync_closed).await
        }
    }
}

/// Runs an isolated-world page function `call_on_handle` in the main frame's
/// kept page-functions world, creating the world and installing the walker
/// bundle at most once per frame and document and counting C2's work
/// (ADR 0140).
async fn evaluate_isolated(
    cdp: &CdpPage,
    call_on_handle: &str,
    call: &Call,
    sync_closed: ClosedRootSync,
) -> Result<Returned, CallError> {
    let work = cdp.work();
    let frame = cdp.main_frame();
    let worlds = cdp.worlds();

    for attempt in 0..2 {
        let (kept_context, kept_walker, generation) = worlds.main_page_function(frame);
        let context = if let Some(context) = kept_context {
            context
        } else {
            work.count(Row::PageReadCommands);
            work.count(Row::PageReadDocumentWorlds);
            let made = match cdp.page_function_world().await {
                Ok(made) => made,
                Err(not_taken) if not_taken.context_gone() && attempt == 0 => continue,
                Err(not_taken) => return Err(cdp.raised(call, &not_taken).await),
            };
            if worlds.keep_main_page_function_world(frame, made, generation) {
                work.count(Row::PageReadWorldCreations);
            }
            made
        };
        let walker = if let Some(walker) = kept_walker {
            walker
        } else {
            work.count(Row::PageReadCommands);
            match cdp
                .install_page_function_walker(context, page_functions::walker_installer())
                .await
            {
                Ok(Ok(Some(object_id))) => {
                    let handle: Arc<str> = Arc::from(object_id);
                    worlds.keep_main_page_function_walker(
                        frame,
                        context,
                        Arc::clone(&handle),
                        generation,
                    );
                    handle
                }
                Ok(Ok(None)) => {
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "the browser returned no remote-object handle for the page-function walker",
                    ));
                }
                Ok(Err(thrown)) => {
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!(
                            "installing the page-function walker threw in the page: {}",
                            thrown.0
                        ),
                    ));
                }
                Err(not_taken) if not_taken.context_gone() => {
                    worlds.forget_main_page_function(frame, context);
                    if attempt == 0 {
                        continue;
                    }
                    return Err(cdp.raised(call, &not_taken).await);
                }
                Err(not_taken) => return Err(cdp.raised(call, &not_taken).await),
            }
        };
        let sync = match sync_closed {
            ClosedRootSync::None => ClosedRootsSync::SkippedNone,
            ClosedRootSync::Cached => {
                cdp.sync_main_page_function_closed_shadow_roots(context, false)
                    .await
            }
            ClosedRootSync::Force => {
                cdp.sync_main_page_function_closed_shadow_roots(context, true)
                    .await
            }
        };
        work.count(Row::PageReadCommands);
        match cdp.call_page_function(&walker, call_on_handle).await {
            Ok(mut returned) => {
                let dom_mutated = strip_dom_mutated(&mut returned);
                if dom_mutated
                    && sync_closed != ClosedRootSync::None
                    && !sync.probed()
                    && cdp
                        .sync_main_page_function_closed_shadow_roots(context, true)
                        .await
                        .is_present()
                {
                    work.count(Row::PageReadCommands);
                    match cdp.call_page_function(&walker, call_on_handle).await {
                        Ok(mut rechecked) => {
                            strip_dom_mutated(&mut rechecked);
                            return Ok(rechecked);
                        }
                        Err(not_taken) if not_taken.context_gone() => {
                            worlds.forget_main_page_function(frame, context);
                            if attempt == 0 {
                                continue;
                            }
                            return Err(cdp.raised(call, &not_taken).await);
                        }
                        Err(not_taken) => return Err(cdp.raised(call, &not_taken).await),
                    }
                }
                return Ok(returned);
            }
            Err(not_taken) if not_taken.context_gone() => {
                worlds.forget_main_page_function(frame, context);
                if attempt == 0 {
                    continue;
                }
                return Err(cdp.raised(call, &not_taken).await);
            }
            Err(not_taken) => return Err(cdp.raised(call, &not_taken).await),
        }
    }
    unreachable!("invariant: loop always returns within two attempts")
}

/// The document of the page `cdp` drives as the DOM holds it now,
/// serialized once, with its URL and base URL: two commands, each counted
/// on `C2.serialization_commands` (ADR 0140). Under
/// `crawl.analysis.budget_scope: all_bodies`, judges the serialized HTML
/// against `network.max_body_size` (#3250).
///
/// # Errors
///
/// The browser's failure as reading the document's code, or
/// `response_limit_exceeded` naming `network.max_body_size` when under
/// `all_bodies` and the rendered document exceeds it.
pub(crate) async fn document(
    cdp: &CdpPage,
    settings: Option<&goodfetch_engine::settings::RunSettings>,
) -> Result<SerializedDocument, CallError> {
    let document = cdp
        .counting(Row::PageSerializationCommands)
        .serialized_document(&Call::Document)
        .await?;
    goodfetch_engine::response_limits::Limits::judge_rendered_document(
        settings.map(goodfetch_engine::settings::RunSettings::resolved),
        &document.url,
        u64::try_from(document.html.len()).unwrap_or(u64::MAX),
    )
    .map_err(|exceeded| exceeded.error())?;
    Ok(document)
}

/// The URL of the document the main frame of the page `cdp` drives holds:
/// the one it could not reach when it shows the browser's error page.
///
/// # Errors
///
/// The browser's failure as reading the document's code.
pub(crate) async fn document_url(cdp: &CdpPage) -> Result<String, CallError> {
    cdp.document_url(&Call::Document).await
}

/// The URL (including any `#fragment`) and `loaderId` of the document the main
/// frame of the page `cdp` drives currently holds, read in one
/// `Page.getFrameTree` round trip.
///
/// # Errors
///
/// The browser's failure as reading the document's code.
pub(crate) async fn current_document(cdp: &CdpPage) -> Result<CurrentDocument, CallError> {
    cdp.current_document(&Call::Document).await
}

/// A Gesture's turn on its Page, granted by the Page's owner: its commands,
/// sent while no other Gesture's are, and its calls into the guard's world
/// the Page keeps.
pub(crate) struct Turn {
    cdp: CdpPage,
    worlds: PageWorlds,
    granted: GestureTurn,
    call: Call,
    /// When the guard's target matched inside a child frame or cross-origin
    /// OOPIF, follow-up calls (`disarm`, `set_value`, `verify_fill`, `settled`,
    /// `insert_text`) route to that frame's `(session, frame_id, context)`
    /// instead of the main frame.
    target_frame: Option<(TargetSession, String, i64)>,
}

impl Turn {
    /// The turn `granted` to the Gesture `operation` on the page `cdp`
    /// drives, whose worlds are `worlds`; its failures raise the
    /// operation's codes.
    pub(crate) fn granted(
        cdp: CdpPage,
        worlds: PageWorlds,
        operation: &'static str,
        granted: GestureTurn,
    ) -> Self {
        Self {
            cdp,
            worlds,
            granted,
            call: Call::Action { operation },
            target_frame: None,
        }
    }

    /// Focuses follow-up calls on this turn onto the matched child frame
    /// `(session, frame_id, context)` until the next [`Self::check`].
    pub(crate) fn focus_child_frame(
        &mut self,
        session: TargetSession,
        frame_id: String,
        context: i64,
    ) {
        self.target_frame = Some((session, frame_id, context));
    }

    /// Returns the guard isolated world context of the page's main frame.
    pub(crate) async fn main_guard_world(&self) -> Result<i64, Unanswered> {
        self.guard_world().await
    }

    /// Calls `function`, a JavaScript function's source, with `argument` in
    /// the guard's isolated world of the active target frame (or the page's
    /// main frame), decoding its result straight into `R` from the CDP frame's
    /// bytes (ADR 0140's C1), answering `Ok(None)` when the document answered a
    /// shape that does not decode as `R`.
    pub(crate) async fn call_if_readable<A: Serialize + Sync, R: DeserializeOwned>(
        &mut self,
        function: &str,
        argument: &A,
    ) -> Result<Option<R>, Unanswered> {
        if let Some((session, frame_id, context)) = self.target_frame.clone() {
            return self
                .called_typed_in(Some(&session), &frame_id, context, function, argument, true)
                .await;
        }
        let context = self.guard_world().await?;
        self.called_typed(function, argument, context, true).await
    }

    /// Calls the guard's check on the kept guard helper bundle (`installer`)
    /// with `argument` (ADR 0140's C1 and C3): the bundle is evaluated once
    /// per guard world context via `Runtime.evaluate` (`returnByValue: false`)
    /// and invoked by `objectId` (`Runtime.callFunctionOn`), decoding its
    /// result straight into `R` with zero `C3.script_sends`.
    pub(crate) async fn check<A: Serialize + Sync, R: DeserializeOwned>(
        &mut self,
        installer: &str,
        call: &str,
        argument: &A,
    ) -> Result<Option<R>, Unanswered> {
        self.target_frame = None;
        let (context, bundle) = self.guard_bundle(installer).await?;
        self.cdp.work().count(Row::ActionCheckCommands);
        self.called_on_bundle(
            None,
            self.cdp.main_frame(),
            context,
            &bundle,
            call,
            argument,
            true,
        )
        .await
    }

    /// Invokes a one-argument helper `call` on the kept guard helper bundle
    /// (`installer`) of the active target frame (or the page's main frame),
    /// evaluating the bundle once per guard world context (case C3-5) and
    /// decoding its result straight into `R`.
    pub(crate) async fn call_guard<A: Serialize + Sync, R: DeserializeOwned>(
        &mut self,
        installer: &str,
        call: &str,
        argument: &A,
        await_promise: bool,
    ) -> Result<Option<R>, Unanswered> {
        if let Some((session, frame_id, context)) = self.target_frame.clone() {
            let bundle = self
                .guard_bundle_in(Some(&session), &frame_id, context, installer)
                .await?;
            return self
                .called_on_bundle(
                    Some(&session),
                    &frame_id,
                    context,
                    &bundle,
                    call,
                    argument,
                    await_promise,
                )
                .await;
        }
        let (context, bundle) = self.guard_bundle(installer).await?;
        self.called_on_bundle(
            None,
            self.cdp.main_frame(),
            context,
            &bundle,
            call,
            argument,
            await_promise,
        )
        .await
    }

    /// Invokes a zero-argument helper `call` on the kept guard helper bundle
    /// (`installer`) of the active target frame (or the page's main frame),
    /// evaluating the bundle once per guard world context (case C3-5: `disarm`,
    /// `settled`) and decoding its result straight into `R`.
    pub(crate) async fn call_guard_no_args<R: DeserializeOwned>(
        &mut self,
        installer: &str,
        call: &str,
        await_promise: bool,
    ) -> Result<Option<R>, Unanswered> {
        let target_frame = self.target_frame.clone();
        let (target, frame, context, called) =
            if let Some((session, frame_id, context)) = &target_frame {
                let bundle = self
                    .guard_bundle_in(Some(session), frame_id, *context, installer)
                    .await?;
                let called = self
                    .cdp
                    .call_on_handle_no_args_on::<R>(session, &bundle, call, await_promise)
                    .await;
                (Some(session), frame_id.as_str(), *context, called)
            } else {
                let (context, bundle) = self.guard_bundle(installer).await?;
                let called = self
                    .cdp
                    .call_on_handle_no_args::<R>(&bundle, call, await_promise)
                    .await;
                (None, self.cdp.main_frame(), context, called)
            };
        match called {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(thrown)) => Err(Unanswered::Failed(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("the guard's script threw in the page: {}", thrown.0),
            ))),
            Err(not_taken) => {
                self.handle_not_taken(target, frame, &not_taken, context)
                    .await
            }
        }
    }

    /// Presses `press` on the page within this gesture's deadline.
    pub(crate) async fn press_keys(&self, press: &KeyPress) -> Result<(), CallError> {
        self.cdp.press_keys(press, &self.call).await
    }

    /// Clicks at `(x, y)` in the page's viewport within this gesture's deadline.
    pub(crate) async fn pointer_click(&self, x: f64, y: f64) -> Result<(), CallError> {
        self.cdp.pointer_click(x, y, &self.call).await
    }

    /// Moves the pointer to `(x, y)` in the page's viewport within this gesture's deadline.
    pub(crate) async fn pointer_move_to(&self, x: f64, y: f64) -> Result<(), CallError> {
        self.cdp.pointer_move_to(x, y, &self.call).await
    }

    /// Presses and releases the primary button at `(x, y)` within this gesture's deadline.
    pub(crate) async fn pointer_press_release(&self, x: f64, y: f64) -> Result<(), CallError> {
        self.cdp.pointer_press_release(x, y, &self.call).await
    }

    /// Presses the primary button at `(x, y)` within this gesture's deadline.
    pub(crate) async fn pointer_down(&self, x: f64, y: f64) -> Result<(), CallError> {
        self.cdp.pointer_down(x, y, &self.call).await
    }

    /// Moves the pointer to `(x, y)` while holding the primary button within this gesture's deadline.
    pub(crate) async fn pointer_drag_to(&self, x: f64, y: f64) -> Result<(), CallError> {
        self.cdp.pointer_drag_to(x, y, &self.call).await
    }

    /// Releases the primary button at `(x, y)` within this gesture's deadline.
    pub(crate) async fn pointer_up(&self, x: f64, y: f64) -> Result<(), CallError> {
        self.cdp.pointer_up(x, y, &self.call).await
    }

    /// Sends one wheel notch `delta` at `anchor` within this gesture's deadline.
    pub(crate) async fn pointer_wheel(
        &self,
        anchor: (f64, f64),
        delta: (f64, f64),
    ) -> Result<(), CallError> {
        self.cdp.pointer_wheel(anchor, delta, &self.call).await
    }

    /// The page's keyboard and mouse state held across gestures (ADR 0085).
    pub(crate) fn devices(&mut self) -> &mut crate::gesture_order::Devices {
        self.granted.devices()
    }

    /// Lends the page's pointer between two of the gesture's checks
    /// ([`GestureTurn::lend_pointer`]).
    ///
    /// # Cancel safety
    ///
    /// That of [`GestureTurn::lend_pointer`].
    pub(crate) async fn lend_pointer(&mut self) {
        self.granted.lend_pointer().await;
    }

    /// Inserts `text` where the focused element's selection is, as an
    /// input method commits text: one trusted `input` event.
    ///
    /// # Errors
    ///
    /// The browser's failure as the Gesture's code.
    pub(crate) async fn insert_text(&mut self, text: &str) -> Result<(), CallError> {
        if let Some((session, _, _)) = self.target_frame.clone() {
            return self.cdp.insert_text_on(&session, text, &self.call).await;
        }
        self.cdp.insert_text(text, &self.call).await
    }

    /// The context of the guard's world in the page's main frame, the one
    /// the Page keeps, or made and kept now, on first use in its document.
    async fn guard_world(&self) -> Result<i64, Unanswered> {
        let frame = self.cdp.main_frame();
        match self
            .worlds
            .get_or_create_main_guard(frame, || self.cdp.guard_world(frame))
            .await
        {
            Ok((context, _)) => Ok(context),
            Err(not_taken) => Err(self.unanswered(&not_taken).await),
        }
    }

    /// The context of the guard's world and its kept helper bundle handle in
    /// the page's main frame, making the world and evaluating `installer`
    /// once per document on first use.
    async fn guard_bundle(&self, installer: &str) -> Result<(i64, Arc<str>), Unanswered> {
        let context = self.guard_world().await?;
        let handle = self
            .guard_bundle_in(None, self.cdp.main_frame(), context, installer)
            .await?;
        Ok((context, handle))
    }

    /// The kept guard helper bundle handle for `(target, frame, context)` (the
    /// main session when `target` is `None`), evaluating `installer` once per
    /// document on first use.
    async fn guard_bundle_in(
        &self,
        target: Option<&TargetSession>,
        frame: &str,
        context: i64,
        installer: &str,
    ) -> Result<Arc<str>, Unanswered> {
        let (_, kept_bundle, generation) = match target {
            Some(session) => self.worlds.guard_bundle(&session.0, frame),
            None => self.worlds.main_guard_bundle(frame),
        };
        if let Some(bundle) = kept_bundle {
            return Ok(bundle);
        }
        let outcome = match target {
            Some(session) => {
                self.cdp
                    .install_guard_bundle_on(session, context, installer)
                    .await
            }
            None => self.cdp.install_guard_bundle(context, installer).await,
        };
        match outcome {
            Ok(Ok(Some(object_id))) => {
                let handle: Arc<str> = Arc::from(object_id);
                let already_installed = match target {
                    Some(session) => self.worlds.keep_guard_bundle(
                        &session.0,
                        frame,
                        context,
                        Arc::clone(&handle),
                        generation,
                    ),
                    None => self.worlds.keep_main_guard_bundle(
                        frame,
                        context,
                        Arc::clone(&handle),
                        generation,
                    ),
                };
                if already_installed {
                    self.cdp.work().count(Row::ActionScriptSends);
                }
                Ok(handle)
            }
            Ok(Ok(None)) => Err(Unanswered::Failed(CallError::protocol(
                ProtocolFailure::InternalError,
                "the browser returned no remote-object handle for the guard bundle",
            ))),
            Ok(Err(thrown)) => Err(Unanswered::Failed(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "installing the guard bundle threw in the page: {}",
                    thrown.0
                ),
            ))),
            Err(not_taken) => {
                self.handle_not_taken(target, frame, &not_taken, context)
                    .await
            }
        }
    }

    /// Invokes `call` on `bundle` with `argument` on `(target, frame)` (the
    /// main session when `target` is `None`), decoding its answer straight
    /// into `R` and forgetting the guard world on `ContextGone`.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper bundling target frame, kept handle, and call options"
    )]
    async fn called_on_bundle<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        target: Option<&TargetSession>,
        frame: &str,
        context: i64,
        bundle: &str,
        call: &str,
        argument: &A,
        await_promise: bool,
    ) -> Result<Option<R>, Unanswered> {
        let called = match target {
            Some(session) => {
                self.cdp
                    .call_on_handle_on::<A, R>(session, bundle, call, argument, await_promise)
                    .await
            }
            None => {
                self.cdp
                    .call_on_handle::<A, R>(bundle, call, argument, await_promise)
                    .await
            }
        };
        match called {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(thrown)) => Err(Unanswered::Failed(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("the guard's script threw in the page: {}", thrown.0),
            ))),
            Err(not_taken) => {
                self.handle_not_taken(target, frame, &not_taken, context)
                    .await
            }
        }
    }

    /// Calls `function` with `argument` in the guard's world of the main frame,
    /// whose context is `context`, decoding its answer straight into `R` from
    /// the CDP frame's bytes; a lost document is [`Unanswered::WorldGone`], its
    /// world no longer kept.
    async fn called_typed<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        function: &str,
        argument: &A,
        context: i64,
        allow_unreadable: bool,
    ) -> Result<Option<R>, Unanswered> {
        self.called_typed_in(
            None,
            self.cdp.main_frame(),
            context,
            function,
            argument,
            allow_unreadable,
        )
        .await
    }

    /// As [`called_typed`](Self::called_typed), targeting `(target, frame)`
    /// (the main session when `target` is `None`).
    async fn called_typed_in<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        target: Option<&TargetSession>,
        frame: &str,
        context: i64,
        function: &str,
        argument: &A,
        allow_unreadable: bool,
    ) -> Result<Option<R>, Unanswered> {
        let called = match target {
            Some(session) => {
                self.cdp
                    .call_in_world_on::<A, R>(session, context, function, argument)
                    .await
            }
            None => {
                self.cdp
                    .call_in_world::<A, R>(context, function, argument)
                    .await
            }
        };
        match called {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(thrown)) => Err(Unanswered::Failed(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("the guard's script threw in the page: {}", thrown.0),
            ))),
            Err(not_taken) if allow_unreadable && not_taken.is_unreadable() => Ok(None),
            Err(not_taken) => {
                self.handle_not_taken(target, frame, &not_taken, context)
                    .await
            }
        }
    }

    async fn handle_not_taken<T>(
        &self,
        target: Option<&TargetSession>,
        frame: &str,
        not_taken: &NotTaken,
        context: i64,
    ) -> Result<T, Unanswered> {
        let unanswered = self.unanswered(not_taken).await;
        if matches!(unanswered, Unanswered::WorldGone) {
            match target {
                Some(session) => self.worlds.forget_guard(&session.0, frame, context),
                None => self.worlds.forget_main_guard(frame, context),
            }
        }
        Err(unanswered)
    }

    /// Why a command of the guard's world did not answer, from what the
    /// browser said of it.
    async fn unanswered(&self, not_taken: &NotTaken) -> Unanswered {
        if not_taken.context_gone() {
            Unanswered::WorldGone
        } else {
            Unanswered::Failed(self.cdp.raised(&self.call, not_taken).await)
        }
    }
}

#[cfg(test)]
mod tests;
