//! A Page's reads (ADR 0146): the engine's reads of a frame's document, a
//! page function's evaluation, the document's serialization and its URL,
//! and a Gesture's calls into the guard's world the Page keeps
//! ([`PageWorlds`]), each sent through the CDP module's primitives. A call
//! of the Page API reads once its Page's owner granted it ([`Reads`], from
//! `PageOwner::reads`), one round trip; the Page's own work, its
//! navigations' judgements and its parts' reads, reads as the owner's own.

mod evaluate;
mod turn;

use std::sync::Arc;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

pub(crate) use evaluate::{CapturedAll, CapturedTarget, MainEvalAll};
pub(crate) use turn::{ActiveGuardTarget, Turn};

use crate::cdp::{
    CdpPage, CurrentDocument, NotTaken, RawHandleOutcome, SerializedDocument, TargetSession, Thrown,
};
use crate::errors::Call;
#[expect(
    unused_imports,
    reason = "referenced by module and method rustdoc links"
)]
use crate::page_worlds::PageWorlds;
use crate::page_worlds::WorldGeneration;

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

    /// The underlying CDP handle granted with these reads, for child-frame
    /// resolution and discovery tied to the same owner grant.
    pub(crate) fn cdp(&self) -> &CdpPage {
        &self.cdp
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
            let Some((context, bundle)) = self
                .ensure_guard_bundle_in(None, installer, operation)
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

    /// Calls `function` with `argument` in the guard's isolated world of
    /// `(session, frame_id)`, creating the world once per document in
    /// [`PageWorlds`] (ADR 0140) and returning `(context_id, R)`. A document
    /// or child frame gone, not yet attached, or throwing answers `Ok(None)`.
    ///
    /// # Errors
    ///
    /// The browser's failure or an unreadable answer as the code of
    /// `operation`.
    pub(crate) async fn in_target_frame_typed<A: Serialize + Sync, R: DeserializeOwned>(
        &self,
        (session, frame_id): (&TargetSession, &str),
        function: &str,
        argument: &A,
        operation: &'static str,
    ) -> Result<Option<(i64, R)>, CallError> {
        let work = self.cdp.work();
        let call = Call::Action { operation };

        for attempt in 0..2 {
            let Some((context, _, _)) = self
                .ensure_guard_world_in(Some((session, frame_id)), &call)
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
                .call_in_world_on::<A, R>(session, context, function, argument)
                .await
            {
                Ok(Ok(value)) => return Ok(value.map(|decoded| (context, decoded))),
                Ok(Err(_)) => return Ok(None),
                Err(not_taken) => {
                    if self
                        .handle_frame_not_taken(
                            session,
                            frame_id,
                            context,
                            attempt == 0,
                            &call,
                            &not_taken,
                        )
                        .await?
                    {
                        continue;
                    }
                    return Ok(None);
                }
            }
        }
        Ok(None)
    }

    /// Forgets a frame's cached guard world on a frame-gone failure (returning
    /// `Ok(true)` to retry once while the target still exists and `Ok(false)`
    /// to answer `None`), or translates other failures into a [`CallError`].
    async fn handle_frame_not_taken(
        &self,
        session: &TargetSession,
        frame_id: &str,
        context: i64,
        may_retry: bool,
        call: &Call,
        not_taken: &NotTaken,
    ) -> Result<bool, CallError> {
        if self.cdp.is_frame_gone(Some(session), not_taken) {
            self.cdp
                .worlds()
                .forget_guard(&session.0, frame_id, context);
            return Ok(may_retry && !not_taken.target_gone());
        }
        Err(raise_for_target(&self.cdp, Some(session), call, not_taken).await)
    }

    /// Calls `call` on the guard's kept helper bundle (`installer`) in the
    /// guard's isolated world of `(session, frame_id)`, creating the world and
    /// installing `installer` once per document in [`PageWorlds`] (ADR 0140).
    /// A document or child frame gone or not yet attached answers `Ok(None)`.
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
        Ok(self
            .call_guard_in_frame_with_bundle(
                (session, frame_id),
                installer,
                call,
                argument,
                operation,
            )
            .await?
            .map(|(context, _, value)| (context, value)))
    }

    /// As [`Self::call_guard_in_frame`], also returning the active bundle
    /// handle that executed the call so callers holding captured `evalTargets`
    /// handles never retain a stale pre-retry bundle.
    pub(crate) async fn call_guard_in_frame_with_bundle<
        A: Serialize + Sync,
        R: DeserializeOwned,
    >(
        &self,
        (session, frame_id): (&TargetSession, &str),
        installer: &str,
        call: &str,
        argument: &A,
        operation: &'static str,
    ) -> Result<Option<(i64, Arc<str>, R)>, CallError> {
        self.run_guard_in_frame(
            (session, frame_id),
            installer,
            operation,
            |bundle| async move {
                self.cdp
                    .call_on_handle_on::<A, R>(session, &bundle, call, argument, true)
                    .await
            },
        )
        .await
    }

    /// Calls `call` on the guard's kept helper bundle (`installer`) in
    /// `(session, frame_id)` with `returnByValue: false`, returning a raw
    /// [`RawHandleOutcome`] (node handle, metadata text, or empty) along with
    /// the frame's guard world context ID. Returns `Ok(None)` when the frame
    /// or its document went away or is not yet attached.
    pub(crate) async fn call_guard_raw_in_frame<A: Serialize + Sync>(
        &self,
        (session, frame_id): (&TargetSession, &str),
        installer: &str,
        call: &str,
        argument: &A,
        operation: &'static str,
    ) -> Result<Option<(i64, RawHandleOutcome)>, CallError> {
        Ok(self
            .run_guard_in_frame(
                (session, frame_id),
                installer,
                operation,
                |bundle| async move {
                    self.cdp
                        .call_on_handle_raw_on(session, &bundle, call, argument)
                        .await
                        .map(|outcome| outcome.map(Some))
                },
            )
            .await?
            .map(|(context, _, outcome)| (context, outcome)))
    }

    /// Runs `invoke` against `(session, frame_id)`'s kept guard helper bundle
    /// with one retry on frame navigation/context invalidation and graceful
    /// `Ok(None)` when the frame or child OOPIF session detaches.
    async fn run_guard_in_frame<T, F, Fut>(
        &self,
        (session, frame_id): (&TargetSession, &str),
        installer: &str,
        operation: &'static str,
        mut invoke: F,
    ) -> Result<Option<(i64, Arc<str>, T)>, CallError>
    where
        F: FnMut(Arc<str>) -> Fut,
        Fut: std::future::Future<Output = Result<Result<Option<T>, Thrown>, NotTaken>>,
    {
        let work = self.cdp.work();
        let call = Call::Action { operation };

        for attempt in 0..2 {
            let Some((context, bundle)) = self
                .ensure_guard_bundle_in(Some((session, frame_id)), installer, operation)
                .await?
            else {
                if attempt == 0 {
                    continue;
                }
                return Ok(None);
            };
            work.count(Row::PageReadCommands);
            match invoke(Arc::clone(&bundle)).await {
                Ok(Ok(Some(value))) => return Ok(Some((context, bundle, value))),
                Ok(Ok(None)) => return Ok(None),
                Ok(Err(thrown)) => {
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!("the guard's script threw in the frame: {}", thrown.0),
                    ));
                }
                Err(not_taken) => {
                    if self
                        .handle_frame_not_taken(
                            session,
                            frame_id,
                            context,
                            attempt == 0,
                            &call,
                            &not_taken,
                        )
                        .await?
                    {
                        continue;
                    }
                    return Ok(None);
                }
            }
        }
        Ok(None)
    }

    /// Ensures the guard isolated world exists for `target` (the page's main
    /// frame when `None`), returning its context, any already-installed bundle
    /// handle, and the world generation, or `Ok(None)` when the frame went
    /// away.
    async fn ensure_guard_world_in(
        &self,
        target: Option<(&TargetSession, &str)>,
        call: &Call,
    ) -> Result<Option<(i64, Option<Arc<str>>, WorldGeneration)>, CallError> {
        let work = self.cdp.work();
        let worlds = self.cdp.worlds();
        let target_session = target.map(|(session, _)| session);
        let (kept_context, kept_bundle, generation) = match target {
            Some((session, frame_id)) => worlds.guard_bundle(&session.0, frame_id),
            None => worlds.main_guard_bundle(self.cdp.main_frame()),
        };
        if let Some(context) = kept_context {
            return Ok(Some((context, kept_bundle, generation)));
        }
        let made_result = if let Some((session, frame_id)) = target {
            self.cdp
                .guard_world_on((session, frame_id))
                .await
                .map(|made| (made, false))
        } else {
            let frame = self.cdp.main_frame();
            worlds
                .get_or_create_main_guard(frame, || {
                    work.count(Row::PageReadCommands);
                    work.count(Row::PageReadDocumentWorlds);
                    self.cdp.guard_world(frame)
                })
                .await
        };
        match made_result {
            Ok((made, already_created)) => {
                if already_created {
                    work.count(Row::PageReadWorldCreations);
                }
                let (_, bundle, next_generation) = match target {
                    Some((session, frame_id)) => worlds.guard_bundle(&session.0, frame_id),
                    None => worlds.main_guard_bundle(self.cdp.main_frame()),
                };
                Ok(Some((made, bundle, next_generation)))
            }
            Err(not_taken) if self.cdp.is_frame_gone(target_session, &not_taken) => Ok(None),
            Err(not_taken) => {
                Err(raise_for_target(&self.cdp, target_session, call, &not_taken).await)
            }
        }
    }

    /// Returns the guard isolated world context and installed helper bundle
    /// handle for `target` (the page's main frame when `None`), creating and
    /// installing them once per document, or `Ok(None)` when the frame or its
    /// document went away.
    async fn ensure_guard_bundle_in(
        &self,
        target: Option<(&TargetSession, &str)>,
        installer: &str,
        operation: &'static str,
    ) -> Result<Option<(i64, Arc<str>)>, CallError> {
        let work = self.cdp.work();
        let worlds = self.cdp.worlds();
        let call = Call::Action { operation };
        let target_session = target.map(|(session, _)| session);
        let Some((context, kept_bundle, generation)) =
            self.ensure_guard_world_in(target, &call).await?
        else {
            return Ok(None);
        };
        if let Some(bundle) = kept_bundle {
            return Ok(Some((context, bundle)));
        }
        work.count(Row::PageReadCommands);
        let bundle_result = match target {
            Some((session, _)) => {
                self.cdp
                    .install_guard_bundle_on(session, context, installer)
                    .await
            }
            None => self.cdp.install_guard_bundle(context, installer).await,
        };
        match bundle_result {
            Ok(Ok(Some(object_id))) => {
                let handle: Arc<str> = Arc::from(object_id);
                let already_installed = match target {
                    Some((session, frame_id)) => worlds.keep_guard_bundle(
                        &session.0,
                        frame_id,
                        context,
                        Arc::clone(&handle),
                        generation,
                    ),
                    None => worlds.keep_main_guard_bundle(
                        self.cdp.main_frame(),
                        context,
                        Arc::clone(&handle),
                        generation,
                    ),
                };
                if already_installed {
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
            Err(not_taken) if self.cdp.is_frame_gone(target_session, &not_taken) => {
                match target {
                    Some((session, frame_id)) => worlds.forget_guard(&session.0, frame_id, context),
                    None => worlds.forget_main_guard(self.cdp.main_frame(), context),
                }
                Ok(None)
            }
            Err(not_taken) => {
                Err(raise_for_target(&self.cdp, target_session, &call, &not_taken).await)
            }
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
        self.ensure_guard_bundle_in(None, installer, operation)
            .await
    }

    /// Ensures the guard isolated world and helper bundle are installed in
    /// `(session, frame_id)`, returning `(context, bundle_object_id)` or
    /// `Ok(None)` when the frame or its document went away.
    pub(crate) async fn ensure_frame_guard_bundle(
        &self,
        (session, frame_id): (&TargetSession, &str),
        installer: &str,
        operation: &'static str,
    ) -> Result<Option<(i64, Arc<str>)>, CallError> {
        self.ensure_guard_bundle_in(Some((session, frame_id)), installer, operation)
            .await
    }
}

/// Converts a command failure on `target` into a [`CallError`], translating
/// `TargetGone` on a non-main OOPIF session into an internal frame-detached
/// error rather than `page_crashed` on a healthy page.
pub(super) async fn raise_for_target(
    cdp: &CdpPage,
    target: Option<&TargetSession>,
    call: &Call,
    not_taken: &NotTaken,
) -> CallError {
    if target.is_some_and(|session| !cdp.is_main_session(session)) && not_taken.target_gone() {
        let operation = match call {
            Call::Action { operation } => *operation,
            _ => "frame",
        };
        return CallError::protocol(
            ProtocolFailure::InternalError,
            format!("the target frame detached during `{operation}`"),
        );
    }
    cdp.raised(call, not_taken).await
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

#[cfg(test)]
mod tests;
