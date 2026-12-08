//! A Page's reads (ADR 0146): the engine's reads of a frame's document, a
//! page function's evaluation, the document's serialization and its URL,
//! and a Gesture's calls into the guard's world the Page keeps
//! ([`PageWorlds`]), each sent through the CDP module's primitives. A call
//! of the Page API reads once its Page's owner granted it ([`Reads`], from
//! `PageOwner::reads`), one round trip; the Page's own work, its
//! navigations' judgements and its parts' reads, reads as the owner's own.
//!
//! Size: one concern — the single read boundary (`Reads` and `Turn`) routing
//! main-frame and child-frame document reads, isolated- and main-world
//! evaluations, and guard script calls through `CdpPage` and `PageWorlds`
//! while preserving C1/C2 counted-work accounting.

use std::sync::Arc;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::cdp::{
    CdpPage, CurrentDocument, KeyPress, NotTaken, RawHandleOutcome, SerializedDocument,
    TargetSession,
};
use crate::errors::{Call, Unanswered};
use crate::gesture_order::GestureTurn;
use crate::page_functions::{self, Prepared, Returned};
use crate::page_worlds::PageWorlds;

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
                Ok(value) => return Ok(value.unwrap_or(None)),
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

    /// Calls `call` on the guard's kept helper bundle (`installer`) in the
    /// guard's isolated world of `(session, frame_id)`, creating the world and
    /// installing `installer` once per document in [`PageWorlds`] (ADR 0140).
    /// A document gone or not yet attached answers `Ok(None)`.
    ///
    /// # Errors
    ///
    /// The browser's failure as the code of the operation `operation`.
    pub(crate) async fn call_guard_in_frame<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        (session, frame_id): (&TargetSession, &str),
        installer: &str,
        call: &str,
        argument: &A,
        operation: &'static str,
    ) -> Result<Option<(i64, R)>, CallError> {
        let work = self.cdp.work();
        let worlds = self.cdp.worlds();

        for attempt in 0..2 {
            let Some((context, bundle)) = self
                .ensure_guard_bundle_on(session, frame_id, installer, operation)
                .await?
            else {
                if attempt == 0 {
                    continue;
                }
                return Ok(None);
            };
            work.count(Row::PageReadCommands);
            match self
                .cdp
                .call_on_handle_on::<A, R>(session, &bundle, call, argument, true)
                .await
            {
                Ok(Ok(Some(value))) => return Ok(Some((context, value))),
                Ok(Ok(None)) => return Ok(None),
                Ok(Err(thrown)) => {
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!("the guard's script threw in the frame: {}", thrown.0),
                    ));
                }
                Err(not_taken) if not_taken.context_gone() => {
                    worlds.forget_guard(&session.0, frame_id, context);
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

    /// Calls `call` on the guard's kept helper bundle (`installer`) in
    /// `(session, frame_id)` with `returnByValue: false`, returning a raw
    /// [`RawHandleOutcome`] (node handle, metadata text, or empty) along with
    /// the frame's guard world context ID. Returns `Ok(None)` when the frame's
    /// document went away or is not yet attached.
    pub(crate) async fn call_guard_raw_in_frame<A: Serialize + Sync>(
        &self,
        (session, frame_id): (&TargetSession, &str),
        installer: &str,
        call: &str,
        argument: &A,
        operation: &'static str,
    ) -> Result<Option<(i64, RawHandleOutcome)>, CallError> {
        let work = self.cdp.work();
        let worlds = self.cdp.worlds();

        for attempt in 0..2 {
            let Some((context, bundle)) = self
                .ensure_guard_bundle_on(session, frame_id, installer, operation)
                .await?
            else {
                if attempt == 0 {
                    continue;
                }
                return Ok(None);
            };
            work.count(Row::PageReadCommands);
            match self
                .cdp
                .call_on_handle_raw_on(session, &bundle, call, argument)
                .await
            {
                Ok(Ok(outcome)) => return Ok(Some((context, outcome))),
                Ok(Err(thrown)) => {
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!("the guard's script threw in the frame: {}", thrown.0),
                    ));
                }
                Err(not_taken) if not_taken.context_gone() => {
                    worlds.forget_guard(&session.0, frame_id, context);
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
    /// handle for `(session, frame_id)`, creating and installing them once per
    /// document, or `Ok(None)` when the frame's document went away.
    async fn ensure_guard_bundle_on(
        &self,
        session: &TargetSession,
        frame_id: &str,
        installer: &str,
        operation: &'static str,
    ) -> Result<Option<(i64, Arc<str>)>, CallError> {
        let work = self.cdp.work();
        let worlds = self.cdp.worlds();
        let (kept_context, mut kept_bundle, mut generation) =
            worlds.guard_bundle(&session.0, frame_id);
        let context = if let Some(context) = kept_context {
            context
        } else {
            match self.cdp.guard_world_on((session, frame_id)).await {
                Ok(made) => {
                    let (_, bundle, next_generation) = worlds.guard_bundle(&session.0, frame_id);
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
        match self
            .cdp
            .install_guard_bundle_on(session, context, installer)
            .await
        {
            Ok(Ok(Some(object_id))) => {
                let handle: Arc<str> = Arc::from(object_id);
                if worlds.keep_guard_bundle(
                    &session.0,
                    frame_id,
                    context,
                    Arc::clone(&handle),
                    generation,
                ) {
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
                    "installing the guard bundle threw in the frame: {}",
                    thrown.0
                ),
            )),
            Err(not_taken) if not_taken.context_gone() => {
                worlds.forget_guard(&session.0, frame_id, context);
                Ok(None)
            }
            Err(not_taken) => Err(self
                .cdp
                .raised(&Call::Action { operation }, &not_taken)
                .await),
        }
    }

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
        evaluate_in_frame(&self.cdp, (session, frame_id), prepared, operation).await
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
        evaluate(&self.cdp, prepared, operation).await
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
) -> Result<Returned, CallError> {
    let call = &Call::Action { operation };
    match prepared {
        Prepared::Main(expression) => {
            let mut tries = 2;
            loop {
                tries -= 1;
                match cdp.evaluate(expression).await {
                    Ok(returned) => return Ok(returned),
                    Err(not_taken) if not_taken.context_gone() && tries > 0 => {}
                    Err(not_taken) => return Err(cdp.raised(call, &not_taken).await),
                }
            }
        }
        Prepared::Isolated(call_on_handle) => evaluate_isolated(cdp, call_on_handle, call).await,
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
        work.count(Row::PageReadCommands);
        match cdp.call_page_function(&walker, call_on_handle).await {
            Ok(returned) => return Ok(returned),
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

/// Evaluates `prepared` in `(session, frame_id)`: in the frame's main world or
/// its kept page-functions isolated world in [`PageWorlds`] (ADR 0085).
async fn evaluate_in_frame(
    cdp: &CdpPage,
    (session, frame_id): (&TargetSession, &str),
    prepared: &Prepared,
    operation: &'static str,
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
                    Ok(Some(returned)) => return Ok(returned),
                    Ok(None) if tries > 0 => {}
                    Ok(None) => return Ok(Returned::Walked(serde_json::json!({}))),
                    Err(not_taken) if not_taken.context_gone() && tries > 0 => {}
                    Err(not_taken) => return Err(cdp.raised(call, &not_taken).await),
                }
            }
        }
        Prepared::Isolated(call_on_handle) => {
            evaluate_isolated_in_frame(cdp, (session, frame_id), call_on_handle, call).await
        }
    }
}

/// Runs an isolated-world page function `call_on_handle` in `(session, frame)`'s
/// kept page-functions world in [`PageWorlds`], creating the world and
/// installing the walker bundle at most once per frame and document.
async fn evaluate_isolated_in_frame(
    cdp: &CdpPage,
    (session, frame): (&TargetSession, &str),
    call_on_handle: &str,
    call: &Call,
) -> Result<Returned, CallError> {
    let work = cdp.work();
    let worlds = cdp.worlds();

    for attempt in 0..2 {
        let (kept_context, kept_walker, generation) = worlds.page_function(&session.0, frame);
        let context = if let Some(context) = kept_context {
            context
        } else {
            work.count(Row::PageReadCommands);
            work.count(Row::PageReadDocumentWorlds);
            let made = match cdp.page_function_world_on(session, frame).await {
                Ok(made) => made,
                Err(not_taken) if not_taken.context_gone() && attempt == 0 => continue,
                Err(not_taken) => return Err(cdp.raised(call, &not_taken).await),
            };
            if worlds.keep_page_function_world(&session.0, frame, made, generation) {
                work.count(Row::PageReadWorldCreations);
            }
            made
        };
        let walker = if let Some(walker) = kept_walker {
            walker
        } else {
            work.count(Row::PageReadCommands);
            match cdp
                .install_page_function_walker_on(
                    session,
                    context,
                    page_functions::walker_installer(),
                )
                .await
            {
                Ok(Ok(Some(object_id))) => {
                    let handle: Arc<str> = Arc::from(object_id);
                    worlds.keep_page_function_walker(
                        &session.0,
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
                            "installing the page-function walker threw in the frame: {}",
                            thrown.0
                        ),
                    ));
                }
                Err(not_taken) if not_taken.context_gone() => {
                    worlds.forget_page_function(&session.0, frame, context);
                    if attempt == 0 {
                        continue;
                    }
                    return Err(cdp.raised(call, &not_taken).await);
                }
                Err(not_taken) => return Err(cdp.raised(call, &not_taken).await),
            }
        };
        work.count(Row::PageReadCommands);
        match cdp
            .call_page_function_on(session, &walker, call_on_handle)
            .await
        {
            Ok(returned) => return Ok(returned),
            Err(not_taken) if not_taken.context_gone() => {
                worlds.forget_page_function(&session.0, frame, context);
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
    /// bytes (ADR 0140's C1).
    pub(crate) async fn call_typed<A: Serialize + Sync, R: DeserializeOwned>(
        &mut self,
        function: &str,
        argument: &A,
    ) -> Result<Option<R>, Unanswered> {
        if let Some((session, frame_id, context)) = self.target_frame.clone() {
            return self
                .called_typed_in(
                    Some(&session),
                    &frame_id,
                    context,
                    function,
                    argument,
                    false,
                )
                .await;
        }
        let context = self.guard_world().await?;
        self.called_typed(function, argument, context, false).await
    }

    /// As [`call_typed`](Self::call_typed), answering `Ok(None)` when the
    /// document answered a shape that does not decode as `R`.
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

    /// Calls the guard's check on the kept guard helper bundle (`installer`)
    /// in `(session, frame_id)` (ADR 0140's C1 and C3), returning the frame's
    /// guard world context ID alongside the decoded check result.
    pub(crate) async fn check_in_frame<A: Serialize + Sync, R: DeserializeOwned>(
        &mut self,
        (session, frame_id): (&TargetSession, &str),
        installer: &str,
        call: &str,
        argument: &A,
    ) -> Result<Option<(i64, R)>, Unanswered> {
        self.target_frame = None;
        let context = match self.cdp.guard_world_on((session, frame_id)).await {
            Ok(context) => context,
            Err(not_taken) => return Err(self.unanswered(&not_taken).await),
        };
        let bundle = self
            .guard_bundle_in(Some(session), frame_id, context, installer)
            .await?;
        self.cdp.work().count(Row::ActionCheckCommands);
        let value = self
            .called_on_bundle(
                Some(session),
                frame_id,
                context,
                &bundle,
                call,
                argument,
                true,
            )
            .await?;
        Ok(value.map(|seen| (context, seen)))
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
