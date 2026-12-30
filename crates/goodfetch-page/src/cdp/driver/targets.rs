//! What the Consent prompt runner drives besides a locator action (ADR
//! 0048): a page's frames' own targets, attached under the page, by their
//! sessions; calls into a world on any of them; and a trusted click at a
//! point of the page's viewport, wherever in its frames it lies, sent while
//! the page's pointer is lent to the runner (`gesture_order`).

use std::collections::BTreeSet;
use std::time::Duration;

use goodfetch_cdp::generated::{input, page, runtime, target};
use goodfetch_cdp::{Command, Failure, Refusal, SessionId as TargetSession, Subscription};
use goodfetch_engine::CallError;
use goodfetch_protocol::jsonrpc::ProtocolFailure;

use super::{FrameId, PageDriver, UNBOUNDED, world};
use crate::errors::{Call, Unanswered};

impl PageDriver {
    /// The page's main document key `(session, main_frame)`.
    pub(crate) fn main_document_key(&self) -> (TargetSession, FrameId) {
        (self.session.clone(), self.frame.clone())
    }

    /// The page's own target session and its event subscription from now.
    pub(in crate::cdp) fn main_events(&self) -> (TargetSession, Subscription) {
        (self.session.clone(), self.events())
    }

    /// Whether `session` is the page's own target session.
    pub(crate) fn is_main_session(&self, session: &TargetSession) -> bool {
        *session == self.session
    }

    /// Whether `(session, frame)` is the page's main frame.
    pub(crate) fn is_main_frame(&self, session: &TargetSession, frame: &str) -> bool {
        *session == self.session && frame == self.frame
    }

    /// Reads the main target's frame tree together with its session ID.
    pub(crate) async fn main_frame_tree(
        &self,
    ) -> Result<(TargetSession, page::FrameTree), Failure> {
        let tree = self.command(&page::GetFrameTreeParams {}).await?;
        Ok((self.session.clone(), tree.frame_tree))
    }

    /// Probes the exact deduplicated list of `sessions` with unleased
    /// `Page.getFrameTree` commands within a shared `limit` budget, returning
    /// whether any discovered frame ID is in `candidates` along with all frame
    /// IDs collected before stopping.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future aborts any in-flight `Page.getFrameTree` request
    /// and discards partial results without mutating page state.
    pub(crate) async fn probe_frame_trees(
        &self,
        sessions: &[TargetSession],
        candidates: &BTreeSet<String>,
        limit: Duration,
    ) -> (bool, Vec<String>) {
        if sessions.is_empty() || candidates.is_empty() || limit.is_zero() {
            return (false, Vec::new());
        }
        let clock = self.run_clock();
        let deadline = clock.now() + limit;
        let mut seen = BTreeSet::new();
        let mut discovered = Vec::new();
        for session in sessions {
            if session.0.is_empty() || !seen.insert(session.0.as_str()) {
                continue;
            }
            let remaining = deadline.saturating_duration_since(clock.now());
            if remaining.is_zero() {
                break;
            }
            let Ok(tree) = self
                .browser
                .try_send_unleased_within(Some(session), &page::GetFrameTreeParams {}, remaining)
                .await
            else {
                continue;
            };
            let start = discovered.len();
            collect_frame_tree_ids(&tree.frame_tree, &mut discovered);
            if discovered[start..]
                .iter()
                .any(|frame_id| candidates.contains(frame_id))
            {
                return (true, discovered);
            }
        }
        (false, discovered)
    }

    /// Queries browser-level `Target.getTargets` without a lease check within
    /// `limit`, returning `None` on timeout or CDP failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future aborts any in-flight `Target.getTargets` request
    /// without mutating page state.
    pub(in crate::cdp) async fn raw_targets_within(
        &self,
        limit: Duration,
    ) -> Option<Vec<target::TargetInfo>> {
        if limit.is_zero() {
            return None;
        }
        self.browser
            .try_send_unleased_within(None, &target::GetTargetsParams { filter: None }, limit)
            .await
            .ok()
            .map(|returned| returned.target_infos)
    }

    /// Sends `params` on `target`, or on the page's own target when `None`.
    pub(crate) async fn command_target<C: Command>(
        &self,
        target: Option<&TargetSession>,
        params: &C,
    ) -> Result<C::Returns, Failure> {
        let session = target.unwrap_or(&self.session);
        self.browser.try_send(Some(session), params).await
    }

    /// The events of `session`, the page's or one of its frames' targets,
    /// from when this answers, which its page's reader hands on.
    pub(crate) fn events_on(&self, session: &TargetSession) -> Subscription {
        self.page_reader.events_on(session)
    }

    /// Sends `params` on `session`, the page's or one of its frames'
    /// targets, recorded in the Run trace, answering the failure itself.
    pub(crate) async fn command_on<C: Command>(
        &self,
        session: &TargetSession,
        params: &C,
    ) -> Result<C::Returns, Failure> {
        self.browser.try_send(Some(session), params).await
    }

    /// Sends `params` on `session` within the deadline of `call`, recorded in
    /// the Run trace; a failure raises the code of `call` (ADR 0127).
    pub(crate) async fn command_for_on<C: Command>(
        &self,
        session: &TargetSession,
        params: &C,
        call: &Call,
    ) -> Result<C::Returns, CallError> {
        self.browser.send(Some(session), params, call).await
    }

    /// Sends `params` on `session`, within the limit of a command of the
    /// page's opening, raising what such a command raises.
    pub(crate) async fn opening_command_on<C: Command>(
        &self,
        session: &TargetSession,
        params: &C,
    ) -> Result<C::Returns, CallError> {
        self.browser
            .send(Some(session), params, &self.browser.opening())
            .await
    }

    /// Calls `function`, a JavaScript function's source, with `argument` in
    /// the world whose context is `context` on `session`, and answers its
    /// value, never through `Runtime.enable`.
    pub(crate) async fn call_in(
        &self,
        session: &TargetSession,
        context: runtime::ExecutionContextId,
        function: &str,
        argument: serde_json::Value,
    ) -> Result<serde_json::Value, Unanswered> {
        self.call_in_typed::<_, serde_json::Value>(session, context, function, &argument)
            .await
            .map(Option::unwrap_or_default)
    }

    /// As [`Self::call_in`], decoding `result.value` straight into `R` from
    /// the CDP frame's bytes without an intermediate `serde_json::Value`.
    pub(crate) async fn call_in_typed<
        A: serde::Serialize + Sync,
        R: serde::de::DeserializeOwned,
    >(
        &self,
        session: &TargetSession,
        context: runtime::ExecutionContextId,
        function: &str,
        argument: &A,
    ) -> Result<Option<R>, Unanswered> {
        unwrap_typed_call_outcome(
            self.browser
                .try_send(
                    Some(session),
                    &world::call_typed::<_, R>(function, argument, context),
                )
                .await,
        )
    }

    /// Evaluates `expression` once in `context` on `session`
    /// (`Runtime.evaluate`, `returnByValue: false`) and answers its
    /// remote-object handle (`objectId`).
    pub(crate) async fn evaluate_handle_in(
        &self,
        session: &TargetSession,
        context: runtime::ExecutionContextId,
        expression: &str,
    ) -> Result<String, Unanswered> {
        match self
            .browser
            .try_send(Some(session), &world::evaluate_handle(expression, context))
            .await
        {
            Ok(outcome) => match outcome.exception_details {
                Some(thrown) => Err(Unanswered::Failed(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!(
                        "installing the guard bundle threw in the page: {}",
                        thrown.text
                    ),
                ))),
                None => outcome.result.object_id.ok_or_else(|| {
                    Unanswered::Failed(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "the browser returned no remote-object handle for the guard bundle",
                    ))
                }),
            },
            Err(Failure::Refused {
                refusal: Refusal::ContextGone,
                ..
            }) => Err(Unanswered::WorldGone),
            Err(failure) => Err(Unanswered::Failed(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("installing the guard bundle failed: {failure}"),
            ))),
        }
    }

    /// Invokes `function` on the remote-object handle `object_id` on `session`
    /// with `argument`, decoding `result.value` straight into `R` from the CDP
    /// frame's bytes.
    pub(crate) async fn call_handle_in_typed<
        A: serde::Serialize + Sync,
        R: serde::de::DeserializeOwned,
    >(
        &self,
        session: &TargetSession,
        object_id: &str,
        function: &str,
        argument: &A,
        await_promise: bool,
    ) -> Result<Option<R>, Unanswered> {
        unwrap_typed_call_outcome(
            self.browser
                .try_send(
                    Some(session),
                    &world::call_handle_typed::<_, R>(object_id, function, argument, await_promise),
                )
                .await,
        )
    }

    /// Invokes the zero-argument `function` on `object_id` on `session`,
    /// decoding `result.value` straight into `R` from the CDP frame's bytes.
    pub(crate) async fn call_handle_no_args_in_typed<R: serde::de::DeserializeOwned>(
        &self,
        session: &TargetSession,
        object_id: &str,
        function: &str,
        await_promise: bool,
    ) -> Result<Option<R>, Unanswered> {
        unwrap_typed_call_outcome(
            self.browser
                .try_send(
                    Some(session),
                    &world::call_handle_no_args_typed::<R>(object_id, function, await_promise),
                )
                .await,
        )
    }

    /// Clicks at (`x`, `y`) in the page's viewport with the left button, as
    /// trusted input, wherever in the page's frames that point lies: one
    /// burst, so a click cut short leaves no button down.
    pub(crate) async fn press(&self, x: f64, y: f64) -> Result<(), Failure> {
        self.browser
            .try_burst_within(Some(&self.session), &pointer_click(x, y), UNBOUNDED)
            .await
    }

    /// Moves the pointer to (`x`, `y`) in the page's viewport, as trusted
    /// input, pressing nothing.
    pub(crate) async fn move_pointer(&self, x: f64, y: f64) -> Result<(), Failure> {
        let [moved, ..] = pointer_click(x, y);
        self.browser
            .try_send(Some(&self.session), &moved)
            .await
            .map(drop)
    }
}

/// The mouse events of a left click at (`x`, `y`) in the page's viewport:
/// the pointer moves there, presses and releases. The CDP module's pointer
/// click, press and move send them, the last its first event alone.
pub(crate) fn pointer_click(x: f64, y: f64) -> [input::DispatchMouseEventParams; 3] {
    [
        mouse_event(
            input::DispatchMouseEventType::MouseMoved,
            (x, y),
            None,
            None,
            None,
        ),
        mouse_event(
            input::DispatchMouseEventType::MousePressed,
            (x, y),
            Some(input::MouseButton::Left),
            Some(1),
            None,
        ),
        mouse_event(
            input::DispatchMouseEventType::MouseReleased,
            (x, y),
            Some(input::MouseButton::Left),
            Some(0),
            None,
        ),
    ]
}

/// One `Input.dispatchMouseEvent` with `kind` at `(x, y)` and optional
/// button, button mask and wheel delta.
pub(crate) fn mouse_event(
    kind: input::DispatchMouseEventType,
    (x, y): (f64, f64),
    button: Option<input::MouseButton>,
    buttons: Option<i64>,
    delta: Option<(f64, f64)>,
) -> input::DispatchMouseEventParams {
    input::DispatchMouseEventParams {
        r#type: kind,
        x,
        y,
        modifiers: None,
        timestamp: None,
        button,
        buttons,
        click_count: button.map(|_| 1),
        force: None,
        tangential_pressure: None,
        tilt_x: None,
        tilt_y: None,
        twist: None,
        delta_x: delta.map(|(dx, _)| dx),
        delta_y: delta.map(|(_, dy)| dy),
        pointer_type: None,
    }
}

/// Unwraps the result of a typed `Runtime.callFunctionOn` engine-script call
/// into its decoded return value or an [`Unanswered`] failure.
fn unwrap_typed_call_outcome<R>(
    outcome: Result<world::TypedCallReturns<R>, Failure>,
) -> Result<Option<R>, Unanswered> {
    match outcome {
        Ok(called) => match called.exception_details {
            Some(thrown) => Err(Unanswered::Failed(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("an engine script threw in the page: {}", thrown.text),
            ))),
            None => Ok(called.result.value),
        },
        Err(Failure::Refused {
            refusal: Refusal::ContextGone,
            ..
        }) => Err(Unanswered::WorldGone),
        Err(failure) => Err(Unanswered::Failed(CallError::protocol(
            ProtocolFailure::InternalError,
            format!("an engine script's call failed: {failure}"),
        ))),
    }
}

fn collect_frame_tree_ids(tree: &page::FrameTree, out: &mut Vec<String>) {
    out.push(tree.frame.id.clone());
    if let Some(children) = tree.child_frames.as_deref() {
        for child in children {
            collect_frame_tree_ids(child, out);
        }
    }
}
