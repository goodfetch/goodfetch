//! What the Consent prompt runner drives besides a locator action (ADR
//! 0048): a page's frames' own targets, attached under the page, by their
//! sessions; calls into a world on any of them; and a trusted click at a
//! point of the page's viewport, wherever in its frames it lies, sent while
//! the page's pointer is lent to the runner (`gesture_order`).

use goodfetch_cdp::generated::{input, runtime};
use goodfetch_cdp::{Command, Failure, Refusal, SessionId as TargetSession, Subscription};
use goodfetch_engine::CallError;
use goodfetch_protocol::jsonrpc::ProtocolFailure;

use super::{PageDriver, UNBOUNDED, world};
use crate::errors::Unanswered;

impl PageDriver {
    /// The page's own session.
    pub(crate) fn session(&self) -> &TargetSession {
        &self.session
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
        match self
            .browser
            .try_send(Some(session), &world::call(function, argument, context))
            .await
        {
            Ok(called) => match called.exception_details {
                Some(thrown) => Err(Unanswered::Failed(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("an engine script threw in the page: {}", thrown.text),
                ))),
                None => Ok(called.result.value.unwrap_or(serde_json::Value::Null)),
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
    /// with `argument`, returning its JSON value.
    pub(crate) async fn call_handle_in<A: serde::Serialize + Sync>(
        &self,
        session: &TargetSession,
        object_id: &str,
        function: &str,
        argument: &A,
        await_promise: bool,
    ) -> Result<serde_json::Value, Unanswered> {
        match self
            .browser
            .try_send(
                Some(session),
                &world::call_handle(object_id, function, argument, await_promise),
            )
            .await
        {
            Ok(called) => match called.exception_details {
                Some(thrown) => Err(Unanswered::Failed(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("an engine script threw in the page: {}", thrown.text),
                ))),
                None => Ok(called.result.value.unwrap_or(serde_json::Value::Null)),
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

    /// Invokes the zero-argument `function` on `object_id` on `session`.
    pub(crate) async fn call_handle_no_args_in(
        &self,
        session: &TargetSession,
        object_id: &str,
        function: &str,
        await_promise: bool,
    ) -> Result<serde_json::Value, Unanswered> {
        match self
            .browser
            .try_send(
                Some(session),
                &world::call_handle_no_args(object_id, function, await_promise),
            )
            .await
        {
            Ok(called) => match called.exception_details {
                Some(thrown) => Err(Unanswered::Failed(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("an engine script threw in the page: {}", thrown.text),
                ))),
                None => Ok(called.result.value.unwrap_or(serde_json::Value::Null)),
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
