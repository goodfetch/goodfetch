//! A Gesture's turn on its Page (`Turn`) and its guard-world helper bundle
//! dispatch (ADR 0146).

use std::sync::Arc;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::cdp::{CdpPage, KeyPress, NotTaken, TargetSession};
use crate::errors::{Call, Unanswered};
use crate::gesture_order::GestureTurn;
use crate::page_worlds::PageWorlds;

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

/// Kept guard bundle handle (or child-frame context) currently armed for a
/// turn's active target frame, captured when `during_epilogue` yields early on
/// a started cross-document navigation so `guard::act` can disarm `hook.active`
/// if the navigation ends without replacing the document (#4783).
pub(crate) enum ActiveGuardTarget {
    /// Main or child frame with a kept guard bundle `objectId`.
    Bundle {
        session: Option<TargetSession>,
        object_id: Arc<str>,
    },
    /// Child frame armed without a kept guard bundle `objectId`.
    Context {
        session: TargetSession,
        context: i64,
    },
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

    /// This turn with each CDP command it sends counted on `row` as well
    /// (`C3.commands`, ADR 0140).
    pub(crate) fn counting(mut self, row: Row) -> Self {
        self.cdp = self.cdp.counting(row);
        self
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

    /// Returns the currently armed guard bundle handle (or child-frame context)
    /// for this turn's active target frame, so `guard::act` can disarm
    /// `hook.active` if a cross-document navigation that interrupted
    /// `during_epilogue` ends without replacing the document (#4783).
    pub(crate) fn active_guard_target(&self) -> Option<ActiveGuardTarget> {
        if let Some((session, frame_id, context)) = &self.target_frame {
            let (_, bundle, _) = self.worlds.guard_bundle(&session.0, frame_id);
            Some(match bundle {
                Some(object_id) => ActiveGuardTarget::Bundle {
                    session: Some(session.clone()),
                    object_id,
                },
                None => ActiveGuardTarget::Context {
                    session: session.clone(),
                    context: *context,
                },
            })
        } else {
            let (_, bundle, _) = self.worlds.main_guard_bundle(self.cdp.main_frame());
            bundle.map(|object_id| ActiveGuardTarget::Bundle {
                session: None,
                object_id,
            })
        }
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
            Err(not_taken) => return Err(self.unanswered_on(Some(session), &not_taken).await),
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

    /// Sends the key-down half of `press` within this gesture's deadline.
    pub(crate) async fn key_down(&self, press: &KeyPress) -> Result<(), CallError> {
        self.cdp.key_down(press, &self.call).await
    }

    /// Sends the key-up half of `press` within this gesture's deadline.
    pub(crate) async fn key_up(&self, press: &KeyPress) -> Result<(), CallError> {
        self.cdp.key_up(press, &self.call).await
    }

    /// Clone of the underlying [`CdpPage`] handle for cancel-safe drop guards
    /// releasing held pointer buttons or keys.
    pub(crate) fn cdp(&self) -> CdpPage {
        self.cdp.clone()
    }

    /// Clicks at `(x, y)` in the page's viewport within this gesture's deadline.
    pub(crate) async fn pointer_click(&self, x: f64, y: f64) -> Result<(), CallError> {
        self.cdp.pointer_click(x, y, &self.call).await
    }

    /// Moves the pointer to `(x, y)` in the page's viewport within this gesture's deadline.
    pub(crate) async fn pointer_move_to(&self, x: f64, y: f64) -> Result<(), CallError> {
        self.cdp.pointer_move_to(x, y, &self.call).await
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

    /// Resolves the `(oopif_session_id, backendNodeId)` of the element stashed
    /// by `check.js` under `goodfetch.guard.focusedTarget` so Secret-filled
    /// elements stay tracked across scroll, resize, reflow, and SPA changes
    /// via live `DOMSnapshot` queries (B4).
    pub(crate) async fn focused_target_backend_node_id(&mut self) -> Option<(Option<String>, i64)> {
        let (session, context) = match self.target_frame.clone() {
            Some((session, _frame_id, context)) => (Some(session), context),
            None => match self.guard_world().await {
                Ok(context) => (None, context),
                Err(_) => return None,
            },
        };
        self.cdp
            .take_guard_focused_backend_node_id(session.as_ref(), context)
            .await
    }

    /// Sets `files` (staged inside the Run's directory) on the
    /// `<input type="file">` stashed by `check.js` in the active target
    /// frame's guard world via `DOM.setFileInputFiles` (ADRs 0056 and 0085).
    ///
    /// Returns `Ok(true)` once the files are set, or `Ok(false)` when the
    /// execution context or element went away so the guard loop retries.
    pub(crate) async fn set_file_input_files(
        &mut self,
        files: &[String],
    ) -> Result<bool, CallError> {
        let (session, context) = match self.target_frame.clone() {
            Some((session, _frame_id, context)) => (Some(session), context),
            None => match self.guard_world().await {
                Ok(context) => (None, context),
                Err(Unanswered::WorldGone) => return Ok(false),
                Err(Unanswered::Failed(error)) => return Err(error),
            },
        };
        self.cdp
            .set_guard_file_input_files(session.as_ref(), context, files, &self.call)
            .await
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
            Err(not_taken) => Err(self.unanswered_on(None, &not_taken).await),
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
        let unanswered = self.unanswered_on(target, not_taken).await;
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
    async fn unanswered_on(
        &self,
        target: Option<&TargetSession>,
        not_taken: &NotTaken,
    ) -> Unanswered {
        if self.cdp.is_frame_gone(target, not_taken) {
            Unanswered::WorldGone
        } else {
            Unanswered::Failed(
                super::raise_for_target(&self.cdp, target, &self.call, not_taken).await,
            )
        }
    }
}
