//! A Page's reads (ADR 0146): the engine's reads of a frame's document, a
//! page function's evaluation, the document's serialization and its URL,
//! and a Gesture's calls into the guard's world the Page keeps
//! ([`PageWorlds`]), each sent through the CDP module's primitives. A call
//! of the Page API reads once its Page's owner granted it ([`Reads`], from
//! `PageOwner::reads`), one round trip; the Page's own work, its
//! navigations' judgements and its parts' reads, reads as the owner's own.

mod turn;

use std::sync::Arc;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

pub(crate) use turn::{ActiveGuardTarget, Turn};

use crate::cdp::{CdpPage, CurrentDocument, NotTaken, SerializedDocument};
use crate::errors::Call;
use crate::page_functions::{self, Prepared, Returned};
#[expect(
    unused_imports,
    reason = "referenced by module and method rustdoc links"
)]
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
