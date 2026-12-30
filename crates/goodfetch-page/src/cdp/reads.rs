//! The primitives a Page's reads send (ADR 0146): a world made or found in
//! a frame's document, a function called there, a page function's
//! evaluation in its own world or in the main world, the page's document
//! serialized once and its URL, and text inserted where the focused
//! element's selection is.

use bytestring::ByteString;
use goodfetch_cdp::generated::{dom, input, page, runtime};
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::CallError;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::CdpPage;
use super::driver::{GUARD_WORLD, world};
use super::functions::{
    WalkerDomMode, call_walker, evaluation, install_walker, page_function_world,
};
use super::paused::NotTaken;
use super::runtime_values::{called_returned, returned};
use crate::errors::Call;
use crate::page_functions::Returned;
use crate::page_worlds::PageWorlds;

/// A page's document as it stands, serialized once.
pub(crate) struct SerializedDocument {
    /// Its HTML.
    pub(crate) html: ByteString,
    /// Its URL.
    pub(crate) url: String,
    /// Its base URL.
    pub(crate) base_url: String,
}

/// The URL and load ID of the main frame's current document, read in one
/// `Page.getFrameTree` round trip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CurrentDocument {
    /// The URL of the document the main frame holds, including any
    /// `#fragment`, or the URL it could not reach when showing an error page.
    pub(crate) url: String,
    /// The browser's `loaderId` for the main frame's current document, if
    /// non-empty.
    pub(crate) loader: Option<String>,
}

/// What a function called in a world threw, as the browser words it.
pub(crate) struct Thrown(pub(crate) String);

/// Raw outcome of calling a guard bundle helper with `returnByValue: false`,
/// used to resolve DOM frame owner elements via `DOM.describeNode` without
/// leaking `goodfetch_cdp` types outside `cdp` (ADR 0146).
pub(crate) enum RawHandleOutcome {
    /// A DOM node remote-object handle (`objectId`), to be described and released.
    Node(String),
    /// A string value returned directly (e.g. serialized `invalid` or `many` metadata).
    Text(String),
    /// `null` or `undefined` (no match).
    Empty,
}

impl NotTaken {
    /// Whether the command failed as the document it ran in went away, by
    /// a navigation or frame detach.
    pub(crate) fn context_gone(&self) -> bool {
        matches!(
            self.0,
            goodfetch_cdp::Failure::Refused {
                refusal: goodfetch_cdp::Refusal::ContextGone,
                ..
            }
        )
    }

    /// Whether the command failed because the targeted session or target went
    /// away (such as a detached out-of-process iframe session or a closed page).
    pub(crate) fn target_gone(&self) -> bool {
        matches!(
            self.0,
            goodfetch_cdp::Failure::Refused {
                refusal: goodfetch_cdp::Refusal::TargetGone,
                ..
            }
        )
    }

    /// Whether the browser's answer did not decode into the requested return
    /// type.
    pub(crate) fn is_unreadable(&self) -> bool {
        matches!(self.0, goodfetch_cdp::Failure::Unreadable { .. })
    }
}

impl CdpPage {
    /// This page with each command it sends counted on `row` as well, as a
    /// guarded action's attempt counts its commands by its kind, a guard's
    /// check its own and a serialization its two (ADR 0140).
    pub(crate) fn counting(&self, row: Row) -> Self {
        Self {
            page: self.page.counting(row),
        }
    }

    /// The Counted work of the page's Run.
    pub(crate) fn work(&self) -> &CountedWork {
        self.page.work()
    }

    /// The page's main frame.
    pub(crate) fn main_frame(&self) -> &str {
        self.page.main_frame()
    }

    /// Whether `session` is the page's own main target session.
    pub(crate) fn is_main_session(&self, session: &super::TargetSession) -> bool {
        self.page.is_main_session(session)
    }

    /// Whether `not_taken` means the targeted frame or its document went away
    /// rather than the main page crashing: `ContextGone` on any frame, or
    /// `TargetGone` on a non-main out-of-process iframe session.
    pub(crate) fn is_frame_gone(
        &self,
        target: Option<&super::TargetSession>,
        not_taken: &NotTaken,
    ) -> bool {
        not_taken.context_gone()
            || (target.is_some_and(|session| !self.is_main_session(session))
                && not_taken.target_gone())
    }

    /// The isolated worlds registry for this page and its out-of-process
    /// frames.
    pub(crate) fn worlds(&self) -> &PageWorlds {
        self.page.worlds()
    }

    /// The Error code `not_taken` raises from `call`, naming how the
    /// browser ended when it was lost.
    pub(crate) async fn raised(&self, call: &Call, not_taken: &NotTaken) -> CallError {
        self.page.raised(call, &not_taken.0).await
    }

    /// Makes the guard's world in the current document of `frame`, one of
    /// the page's own frames, or finds the one there: answers its context.
    ///
    /// # Errors
    ///
    /// When the frame or its document went.
    pub(crate) async fn guard_world(&self, frame: &str) -> Result<i64, NotTaken> {
        let made = self
            .page
            .command(&page::CreateIsolatedWorldParams {
                frame_id: frame.to_owned(),
                world_name: Some(GUARD_WORLD.to_owned()),
                grant_univeral_access: None,
                content_security_policy: None,
            })
            .await?;
        Ok(made.execution_context_id)
    }

    /// Calls `function`, a JavaScript function's source, with `argument` in
    /// the world whose context is `context`, on the page's own target, its
    /// promise awaited: decodes its value straight into `R` from the CDP
    /// frame's bytes, answering none for a value the browser cannot return by
    /// value (or `null`), or what it threw.
    ///
    /// # Errors
    ///
    /// When the world's document went, the page's target went, or the answer
    /// does not decode as `R`.
    pub(crate) async fn call_in_world<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        context: i64,
        function: &str,
        argument: &A,
    ) -> Result<Result<Option<R>, Thrown>, NotTaken> {
        let called = self
            .page
            .command(&world::call_typed::<_, R>(function, argument, context))
            .await?;
        Ok(typed_call_outcome(called))
    }

    /// As [`Self::call_in_world`], targeting `session` (the page's main target
    /// or an attached child-frame OOPIF target).
    ///
    /// # Errors
    ///
    /// When the world's document went, `session`'s target went, or the answer
    /// does not decode as `R`.
    pub(crate) async fn call_in_world_on<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        session: &super::TargetSession,
        context: i64,
        function: &str,
        argument: &A,
    ) -> Result<Result<Option<R>, Thrown>, NotTaken> {
        let called = self
            .page
            .command_on(
                session,
                &world::call_typed::<_, R>(function, argument, context),
            )
            .await?;
        Ok(typed_call_outcome(called))
    }

    /// Evaluates the guard helper bundle `expression` once in `context`
    /// (`Runtime.evaluate`, `returnByValue: false`) and answers its
    /// remote-object handle (`objectId`).
    ///
    /// # Errors
    ///
    /// When the world's document went, or the page's target.
    pub(crate) async fn install_guard_bundle(
        &self,
        context: i64,
        expression: &str,
    ) -> Result<Result<Option<String>, Thrown>, NotTaken> {
        let outcome = self
            .page
            .command(&world::evaluate_handle(expression, context))
            .await?;
        Ok(match outcome.exception_details {
            Some(thrown) => Err(Thrown(thrown.text)),
            None => Ok(outcome.result.object_id),
        })
    }

    /// As [`Self::install_guard_bundle`], targeting `session`.
    pub(crate) async fn install_guard_bundle_on(
        &self,
        session: &super::TargetSession,
        context: i64,
        expression: &str,
    ) -> Result<Result<Option<String>, Thrown>, NotTaken> {
        let outcome = self
            .page
            .command_on(session, &world::evaluate_handle(expression, context))
            .await?;
        Ok(match outcome.exception_details {
            Some(thrown) => Err(Thrown(thrown.text)),
            None => Ok(outcome.result.object_id),
        })
    }

    /// Invokes `function` on the kept remote-object handle `object_id` with
    /// `argument`, decoding its value straight into `R` from the CDP frame's
    /// bytes, or answering what it threw.
    ///
    /// # Errors
    ///
    /// When the handle's document went, the handle is stale, the page's target
    /// went, or the answer does not decode as `R`.
    pub(crate) async fn call_on_handle<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        object_id: &str,
        function: &str,
        argument: &A,
        await_promise: bool,
    ) -> Result<Result<Option<R>, Thrown>, NotTaken> {
        let called = self
            .page
            .command(&world::call_handle_typed::<_, R>(
                object_id,
                function,
                argument,
                await_promise,
            ))
            .await?;
        Ok(typed_call_outcome(called))
    }

    /// As [`Self::call_on_handle`], targeting `session`.
    pub(crate) async fn call_on_handle_on<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        session: &super::TargetSession,
        object_id: &str,
        function: &str,
        argument: &A,
        await_promise: bool,
    ) -> Result<Result<Option<R>, Thrown>, NotTaken> {
        let called = self
            .page
            .command_on(
                session,
                &world::call_handle_typed::<_, R>(object_id, function, argument, await_promise),
            )
            .await?;
        Ok(typed_call_outcome(called))
    }

    /// Invokes the zero-argument `function` on the kept remote-object handle
    /// `object_id` on the page's own target, decoding its value straight into
    /// `R` from the CDP frame's bytes, or answering what it threw.
    ///
    /// # Errors
    ///
    /// When the handle's document went, the handle is stale, the page's target
    /// went, or the answer does not decode as `R`.
    pub(crate) async fn call_on_handle_no_args<R: DeserializeOwned>(
        &self,
        object_id: &str,
        function: &str,
        await_promise: bool,
    ) -> Result<Result<Option<R>, Thrown>, NotTaken> {
        let called = self
            .page
            .command(&world::call_handle_no_args_typed::<R>(
                object_id,
                function,
                await_promise,
            ))
            .await?;
        Ok(typed_call_outcome(called))
    }

    /// Invokes the zero-argument `function` on the kept remote-object handle
    /// `object_id` on `session`, decoding its value straight into `R` from the
    /// CDP frame's bytes, or answering what it threw.
    ///
    /// # Errors
    ///
    /// When the handle's document went, the handle is stale, `session`'s target
    /// went, or the answer does not decode as `R`.
    pub(crate) async fn call_on_handle_no_args_on<R: DeserializeOwned>(
        &self,
        session: &super::TargetSession,
        object_id: &str,
        function: &str,
        await_promise: bool,
    ) -> Result<Result<Option<R>, Thrown>, NotTaken> {
        let called = self
            .page
            .command_on(
                session,
                &world::call_handle_no_args_typed::<R>(object_id, function, await_promise),
            )
            .await?;
        Ok(typed_call_outcome(called))
    }

    /// As [`Self::call_on_handle`], targeting `session` with
    /// `returnByValue: false` so a DOM node handle (`objectId`) or metadata
    /// string is returned directly.
    pub(crate) async fn call_on_handle_raw_on<A: Serialize + Sync>(
        &self,
        session: &super::TargetSession,
        object_id: &str,
        function: &str,
        argument: &A,
    ) -> Result<Result<RawHandleOutcome, Thrown>, NotTaken> {
        let called = self
            .page
            .command_on(
                session,
                &world::call_handle_raw(object_id, function, argument),
            )
            .await?;
        if let Some(thrown) = called.exception_details {
            return Ok(Err(Thrown(thrown.text)));
        }
        if let Some(node_id) = called.result.object_id {
            return Ok(Ok(RawHandleOutcome::Node(node_id)));
        }
        if let Some(text) = called
            .result
            .value
            .and_then(|v| v.as_str().map(str::to_owned))
        {
            return Ok(Ok(RawHandleOutcome::Text(text)));
        }
        Ok(Ok(RawHandleOutcome::Empty))
    }

    /// Makes the page functions' world in `frame`'s current document on
    /// `session`, or finds the one there: answers its context.
    ///
    /// # Errors
    ///
    /// When the frame or its document went, or `session`'s target.
    pub(crate) async fn page_function_world_on(
        &self,
        session: &super::TargetSession,
        frame: &str,
    ) -> Result<i64, NotTaken> {
        let made = self
            .page
            .command_on(session, &page_function_world(frame.to_owned()))
            .await?;
        Ok(made.execution_context_id)
    }

    /// Installs the page-function walker bundle `installer` in `context` on
    /// `session` once and answers its remote-object handle (`objectId`).
    pub(crate) async fn install_page_function_walker_on(
        &self,
        session: &super::TargetSession,
        context: i64,
        installer: &str,
    ) -> Result<Result<Option<String>, Thrown>, NotTaken> {
        let outcome = self
            .page
            .command_on(session, &install_walker(installer, context))
            .await?;
        Ok(match outcome.exception_details {
            Some(thrown) => Err(Thrown(thrown.text)),
            None => Ok(outcome.result.object_id),
        })
    }

    /// Invokes a prepared isolated-world page function `call` on `session`'s
    /// installed walker handle `walker_object_id`.
    pub(crate) async fn call_page_function_on(
        &self,
        session: &super::TargetSession,
        walker_object_id: &str,
        call: &str,
        dom_mode: WalkerDomMode,
    ) -> Result<Returned, NotTaken> {
        Ok(called_returned(
            self.page
                .command_on(session, &call_walker(walker_object_id, call, dom_mode))
                .await?,
        ))
    }

    /// Evaluates `expression` in the main world of `(session, frame_id)`
    /// without enabling `Runtime` (ADR 0019): uses `Runtime.evaluate` directly
    /// for the main frame or an OOPIF target's root frame, and bridges
    /// same-origin subframes via their isolated world's `document` node
    /// resolved into the subframe's main world (`DOM.describeNode` +
    /// `DOM.resolveNode`).
    pub(crate) async fn evaluate_in_frame_main_world(
        &self,
        (session, frame_id): (&super::TargetSession, &str),
        expression: &str,
    ) -> Result<Option<Returned>, NotTaken> {
        if self.page.is_main_frame(session, frame_id) {
            return self.evaluate(expression).await.map(Some);
        }
        // For an OOPIF target's root frame, `Runtime.evaluate` on that session
        // with no `contextId` already runs in that OOPIF's main world.
        let is_session_root = if self.page.is_main_session(session) {
            false
        } else {
            let tree = self
                .page
                .command_on(session, &page::GetFrameTreeParams {})
                .await?;
            tree.frame_tree.frame.id == frame_id
        };
        if is_session_root {
            return Ok(Some(returned(
                self.page
                    .command_on(session, &evaluation(expression))
                    .await?,
            )));
        }
        // Same-origin subframe on `session`: resolve its `document` into its
        // main world without enabling `Runtime`.
        let isolated_ctx = self.guard_world_on((session, frame_id)).await?;
        let doc = match self
            .page
            .command_on(session, &world::evaluate_handle("document", isolated_ctx))
            .await
        {
            Ok(doc) => doc,
            Err(failure) => {
                let not_taken = NotTaken(failure);
                if self.is_frame_gone(Some(session), &not_taken) {
                    self.forget_guard_world_on((session, frame_id), isolated_ctx);
                }
                return Err(not_taken);
            }
        };
        let Some(isolated_doc_id) = doc.result.object_id else {
            return Ok(None);
        };
        let described = self
            .page
            .command_on(
                session,
                &dom::DescribeNodeParams {
                    node_id: None,
                    backend_node_id: None,
                    object_id: Some(isolated_doc_id.clone()),
                    depth: Some(0),
                    pierce: None,
                },
            )
            .await;
        self.release_object_on(session, isolated_doc_id).await;
        let described = match described {
            Ok(described) => described,
            Err(failure) => {
                let not_taken = NotTaken(failure);
                if self.is_frame_gone(Some(session), &not_taken) {
                    self.forget_guard_world_on((session, frame_id), isolated_ctx);
                }
                return Err(not_taken);
            }
        };
        let resolved = self
            .page
            .command_on(
                session,
                &dom::ResolveNodeParams {
                    node_id: None,
                    backend_node_id: Some(described.node.backend_node_id),
                    object_group: None,
                    execution_context_id: None,
                },
            )
            .await?;
        let Some(main_doc_id) = resolved.object.object_id else {
            return Ok(None);
        };
        let declaration = format!("function() {{ return ({expression}); }}");
        let called = self
            .page
            .command_on(
                session,
                &call_walker(&main_doc_id, &declaration, WalkerDomMode::Plain),
            )
            .await;
        self.release_object_on(session, main_doc_id).await;
        Ok(Some(called_returned(called?)))
    }

    /// Best-effort release of a remote-object handle on `session`.
    async fn release_object_on(&self, session: &super::TargetSession, object_id: String) {
        self.release_object(Some(session), object_id).await;
    }

    /// Calls `function` on `handle_object_id` with JSON `arguments`, returning
    /// the resulting remote-object handle (`returnByValue: false`).
    ///
    /// # Errors
    ///
    /// When the world's document went, or the page's target.
    pub(crate) async fn call_handle_for_object(
        &self,
        target: Option<&super::TargetSession>,
        handle_object_id: &str,
        function: &str,
        arguments: Vec<serde_json::Value>,
    ) -> Result<Option<String>, NotTaken> {
        let called = self
            .page
            .command_target(
                target,
                &runtime::CallFunctionOnParams {
                    function_declaration: function.to_owned(),
                    object_id: Some(handle_object_id.to_owned()),
                    arguments: Some(
                        arguments
                            .into_iter()
                            .map(|value| runtime::CallArgument {
                                value: Some(value),
                                unserializable_value: None,
                                object_id: None,
                            })
                            .collect(),
                    ),
                    silent: Some(true),
                    return_by_value: Some(false),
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
            .await?;
        if called.exception_details.is_some() {
            return Ok(None);
        }
        Ok(called.result.object_id)
    }

    /// Resolves a DOM node represented by `source_object_id` (in any world)
    /// into `target_context` (`None` for the frame's main world, `Some(ctx)`
    /// for an isolated world) via `DOM.describeNode` + `DOM.resolveNode`,
    /// releasing `source_object_id` afterwards (ADR 0121).
    ///
    /// # Errors
    ///
    /// When the node, document, or target went.
    pub(crate) async fn resolve_object_to_world(
        &self,
        target: Option<&super::TargetSession>,
        source_object_id: String,
        target_context: Option<i64>,
        object_group: Option<&str>,
    ) -> Result<Option<String>, NotTaken> {
        let described = self
            .page
            .command_target(
                target,
                &dom::DescribeNodeParams {
                    node_id: None,
                    backend_node_id: None,
                    object_id: Some(source_object_id.clone()),
                    depth: Some(0),
                    pierce: None,
                },
            )
            .await;
        self.release_object(target, source_object_id).await;
        let backend_node_id = described?.node.backend_node_id;
        let resolved = self
            .page
            .command_target(
                target,
                &dom::ResolveNodeParams {
                    node_id: None,
                    backend_node_id: Some(backend_node_id),
                    object_group: object_group.map(str::to_owned),
                    execution_context_id: target_context,
                },
            )
            .await?;
        Ok(resolved.object.object_id)
    }

    /// Invokes a page-function declaration on `target_object_id` (passing
    /// `extra_object_ids` as `arguments`), awaiting its promise and returning
    /// its walked JSON value (ADR 0085 and ADR 0121).
    ///
    /// # Errors
    ///
    /// When the document or target went.
    pub(crate) async fn call_page_function_on_object(
        &self,
        target: Option<&super::TargetSession>,
        target_object_id: &str,
        function_declaration: &str,
        extra_object_ids: &[String],
    ) -> Result<Returned, NotTaken> {
        let arguments = (!extra_object_ids.is_empty()).then(|| {
            extra_object_ids
                .iter()
                .map(|object_id| runtime::CallArgument {
                    value: None,
                    unserializable_value: None,
                    object_id: Some(object_id.clone()),
                })
                .collect()
        });
        let returns = self
            .page
            .command_target(
                target,
                &runtime::CallFunctionOnParams {
                    function_declaration: function_declaration.to_owned(),
                    object_id: Some(target_object_id.to_owned()),
                    arguments,
                    silent: Some(true),
                    return_by_value: Some(true),
                    generate_preview: None,
                    user_gesture: None,
                    await_promise: Some(true),
                    execution_context_id: None,
                    object_group: None,
                    throw_on_side_effect: None,
                    unique_context_id: None,
                    serialization_options: None,
                },
            )
            .await?;
        Ok(called_returned(returns))
    }

    /// Releases a temporary remote object handle on `target`.
    pub(crate) async fn release_object(
        &self,
        target: Option<&super::TargetSession>,
        object_id: String,
    ) {
        let _ = self
            .page
            .command_target(target, &runtime::ReleaseObjectParams { object_id })
            .await;
    }

    /// Releases a temporary remote object group on `target`.
    pub(crate) async fn release_object_group(
        &self,
        target: Option<&super::TargetSession>,
        object_group: &str,
    ) {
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

    /// Makes the page functions' world in the main frame's current
    /// document, or finds the one there: answers its context.
    ///
    /// # Errors
    ///
    /// When the frame or its document went, or the page's target.
    pub(crate) async fn page_function_world(&self) -> Result<i64, NotTaken> {
        let made = self
            .page
            .command(&page_function_world(self.page.main_frame().clone()))
            .await?;
        Ok(made.execution_context_id)
    }

    /// Installs the page-function walker bundle `installer` in `context`
    /// once and answers its remote-object handle (`objectId`).
    ///
    /// # Errors
    ///
    /// When the world's document went, or the page's target.
    pub(crate) async fn install_page_function_walker(
        &self,
        context: i64,
        installer: &str,
    ) -> Result<Result<Option<String>, Thrown>, NotTaken> {
        let outcome = self
            .page
            .command(&install_walker(installer, context))
            .await?;
        Ok(match outcome.exception_details {
            Some(thrown) => Err(Thrown(thrown.text)),
            None => Ok(outcome.result.object_id),
        })
    }

    /// Invokes a prepared isolated-world page function `call` on the
    /// context's installed walker handle `walker_object_id`, its promise
    /// awaited and its walked JSON returned by value.
    ///
    /// # Errors
    ///
    /// When the world's document went, or the page's target.
    pub(crate) async fn call_page_function(
        &self,
        walker_object_id: &str,
        call: &str,
        dom_mode: WalkerDomMode,
    ) -> Result<Returned, NotTaken> {
        Ok(called_returned(
            self.page
                .command(&call_walker(walker_object_id, call, dom_mode))
                .await?,
        ))
    }

    /// Evaluates `expression` in the main world of the page's main frame,
    /// its promise awaited and its value answered by value, for as long as
    /// it takes.
    ///
    /// # Errors
    ///
    /// When the document went, or the page's target.
    pub(crate) async fn evaluate(&self, expression: &str) -> Result<Returned, NotTaken> {
        Ok(returned(self.page.command(&evaluation(expression)).await?))
    }

    /// The page's document as the DOM holds it now, serialized once, every
    /// shadow root, open or closed, as a `<template shadowrootmode>`, with
    /// its URL and base URL: two commands, within `call`'s deadline.
    ///
    /// # Errors
    ///
    /// The code of `call` when the browser refuses.
    pub(crate) async fn serialized_document(
        &self,
        call: &Call,
    ) -> Result<SerializedDocument, CallError> {
        let root = self
            .page
            .command_for(
                &dom::GetDocumentParams {
                    depth: Some(0),
                    pierce: None,
                },
                call,
            )
            .await?
            .root;
        let html = self
            .page
            .command_for(
                &dom::GetOuterHTMLParams {
                    node_id: Some(root.node_id),
                    backend_node_id: None,
                    object_id: None,
                    // Every shadow root, open or closed, serialized as a
                    // `<template shadowrootmode>`, so that extraction-side
                    // removal walks them (ADR 0047).
                    include_shadow_dom: Some(true),
                },
                call,
            )
            .await?
            .outer_html;
        let url = match root.document_url {
            Some(url) if !url.is_empty() => url,
            _ => self.document_url(call).await.unwrap_or_default(),
        };
        let base_url = match root.base_url {
            Some(base) if !base.is_empty() => base,
            _ => url.clone(),
        };
        Ok(SerializedDocument {
            html: ByteString::from(html),
            base_url,
            url,
        })
    }

    /// The URL of the document the main frame holds: the one it could not
    /// reach when it shows the browser's error page.
    ///
    /// # Errors
    ///
    /// The code of `call` when the browser refuses.
    pub(crate) async fn document_url(&self, call: &Call) -> Result<String, CallError> {
        let tree = self
            .page
            .command_for(&page::GetFrameTreeParams {}, call)
            .await?;
        let frame = tree.frame_tree.frame;
        Ok(frame.unreachable_url.unwrap_or(frame.url))
    }

    /// The URL (including any `#fragment`) and `loaderId` of the document the
    /// main frame currently holds, read in one `Page.getFrameTree` round trip.
    ///
    /// # Errors
    ///
    /// The code of `call` when the browser refuses.
    pub(crate) async fn current_document(&self, call: &Call) -> Result<CurrentDocument, CallError> {
        let tree = self
            .page
            .command_for(&page::GetFrameTreeParams {}, call)
            .await?;
        let frame = tree.frame_tree.frame;
        let url = match frame.unreachable_url {
            Some(unreachable) => unreachable,
            None => match frame.url_fragment {
                Some(fragment) if !fragment.is_empty() => format!("{}{}", frame.url, fragment),
                _ => frame.url,
            },
        };
        let loader = (!frame.loader_id.is_empty()).then_some(frame.loader_id);
        Ok(CurrentDocument { url, loader })
    }

    /// Inserts `text` where the focused element's selection is, as an
    /// input method commits text: one trusted `input` event, within
    /// `call`'s deadline.
    ///
    /// # Errors
    ///
    /// The code of `call` when the browser refuses.
    pub(crate) async fn insert_text(&self, text: &str, call: &Call) -> Result<(), CallError> {
        self.page
            .command_for(
                &input::InsertTextParams {
                    text: text.to_owned(),
                },
                call,
            )
            .await
            .map(drop)
    }
}

fn typed_call_outcome<R>(called: world::TypedCallReturns<R>) -> Result<Option<R>, Thrown> {
    match called.exception_details {
        Some(thrown) => Err(Thrown(thrown.text)),
        None => Ok(called.result.value),
    }
}
