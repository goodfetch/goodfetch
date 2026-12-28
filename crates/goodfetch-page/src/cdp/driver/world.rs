//! A call into an isolated world as CDP takes it: `Runtime.callFunctionOn`
//! on the world's execution context, with one argument, its answer awaited
//! and returned by value, never through `Runtime.enable` (ADR 0019). Pure,
//! so the check-and-arm round trip's benchmark sends the very command the
//! guard sends (ADR 0071), and borrowing the function's source (C2-1) so no
//! read allocates a copy of its script in Rust.

use std::marker::PhantomData;

use goodfetch_cdp::Command;
use goodfetch_cdp::generated::runtime::{
    CallFunctionOnReturns, EvaluateReturns, ExceptionDetails, ExecutionContextId,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

#[derive(Serialize)]
struct Argument<A> {
    value: A,
}

/// The subset of `Runtime.callFunctionOn`'s return value that a typed page
/// read inspects, decoding `result.value` straight into `R` from the CDP
/// frame's bytes with no intermediate `serde_json::Value` (ADR 0140's C1).
///
/// Inspects `exceptionDetails` before decoding `result.value` into `R`: when a
/// script throws or rejects with a primitive or JSON-serializable value, CDP
/// populates both `exceptionDetails` and `result.value`, and `result.value`'s
/// shape belongs to the thrown value rather than `R`.
pub(crate) struct TypedCallReturns<R> {
    pub(crate) result: TypedRemoteObject<R>,
    pub(crate) exception_details: Option<ExceptionDetails>,
}

/// The `value` member of `Runtime.RemoteObject`, decoded directly as `R`.
pub(crate) struct TypedRemoteObject<R> {
    pub(crate) value: Option<R>,
}

impl<'de, R: Deserialize<'de>> Deserialize<'de> for TypedCallReturns<R> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RawCallReturns<'a> {
            #[serde(borrow)]
            result: RawRemoteObject<'a>,
            #[serde(default)]
            exception_details: Option<ExceptionDetails>,
        }

        #[derive(Deserialize)]
        struct RawRemoteObject<'a> {
            #[serde(borrow, default)]
            value: Option<&'a RawValue>,
        }

        let raw = RawCallReturns::<'de>::deserialize(deserializer)?;
        if raw.exception_details.is_some() {
            return Ok(Self {
                result: TypedRemoteObject { value: None },
                exception_details: raw.exception_details,
            });
        }
        let value = raw
            .result
            .value
            .map(|value| serde_json::from_str::<R>(value.get()).map_err(serde::de::Error::custom))
            .transpose()?;
        Ok(Self {
            result: TypedRemoteObject { value },
            exception_details: None,
        })
    }
}

/// Borrowed `Runtime.callFunctionOn` params borrowing the function's source
/// and taking either an owned or borrowed argument so callers clone neither.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorldCall<'a, A, R = CallFunctionOnReturns> {
    function_declaration: &'a str,
    arguments: [Argument<A>; 1],
    silent: bool,
    return_by_value: bool,
    await_promise: bool,
    execution_context_id: ExecutionContextId,
    #[serde(skip)]
    returns: PhantomData<fn() -> R>,
}

impl<A: Serialize, R: DeserializeOwned> Command for WorldCall<'_, A, R> {
    const METHOD: &'static str = "Runtime.callFunctionOn";
    type Returns = R;
}

fn build_call<A, R>(
    function: &str,
    argument: A,
    context: ExecutionContextId,
) -> WorldCall<'_, A, R> {
    WorldCall {
        function_declaration: function,
        arguments: [Argument { value: argument }],
        silent: true,
        return_by_value: true,
        await_promise: true,
        execution_context_id: context,
        returns: PhantomData,
    }
}

/// The command that calls `function`, a JavaScript function's source,
/// with `argument` (owned or borrowed) in the world whose context is
/// `context`.
pub(crate) fn call<A: Serialize>(
    function: &str,
    argument: A,
    context: ExecutionContextId,
) -> WorldCall<'_, A> {
    build_call(function, argument, context)
}

/// The command that calls `function`, a JavaScript function's source, with
/// `argument` in the world whose context is `context`, decoding `result.value`
/// straight into `R` from the CDP frame's bytes (ADR 0140's C1).
pub(crate) fn call_typed<A: Serialize, R: DeserializeOwned>(
    function: &str,
    argument: A,
    context: ExecutionContextId,
) -> WorldCall<'_, A, TypedCallReturns<R>> {
    build_call(function, argument, context)
}

/// Borrowed `Runtime.evaluate` params evaluating an installer expression once
/// in an isolated world and returning its remote-object handle
/// (`returnByValue: false`), never enabling `Runtime` (ADRs 0019 and 0140).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EvaluateHandle<'a> {
    expression: &'a str,
    context_id: ExecutionContextId,
    silent: bool,
    return_by_value: bool,
    await_promise: bool,
}

impl Command for EvaluateHandle<'_> {
    const METHOD: &'static str = "Runtime.evaluate";
    type Returns = EvaluateReturns;
}

/// The command that evaluates `expression` in `context` and answers its
/// remote-object handle (`objectId`).
pub(crate) fn evaluate_handle(expression: &str, context: ExecutionContextId) -> EvaluateHandle<'_> {
    EvaluateHandle {
        expression,
        context_id: context,
        silent: true,
        return_by_value: false,
        await_promise: false,
    }
}

/// Borrowed `Runtime.callFunctionOn` params invoking a method on a kept
/// remote-object handle (`objectId`) with one argument, borrowing both the
/// handle and the short invocation stub so no script source is resent.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HandleCall<'a, A, R = CallFunctionOnReturns> {
    function_declaration: &'a str,
    object_id: &'a str,
    arguments: [Argument<A>; 1],
    silent: bool,
    return_by_value: bool,
    await_promise: bool,
    #[serde(skip)]
    returns: PhantomData<fn() -> R>,
}

impl<A: Serialize, R: DeserializeOwned> Command for HandleCall<'_, A, R> {
    const METHOD: &'static str = "Runtime.callFunctionOn";
    type Returns = R;
}

/// The command that invokes `function` on `object_id` with `argument`,
/// decoding `result.value` straight into `R` from the CDP frame's bytes
/// (ADR 0140's C1).
pub(crate) fn call_handle_typed<'a, A: Serialize, R: DeserializeOwned>(
    object_id: &'a str,
    function: &'a str,
    argument: A,
    await_promise: bool,
) -> HandleCall<'a, A, TypedCallReturns<R>> {
    HandleCall {
        function_declaration: function,
        object_id,
        arguments: [Argument { value: argument }],
        silent: true,
        return_by_value: true,
        await_promise,
        returns: PhantomData,
    }
}

/// The command that invokes `function` on `object_id` with `argument` and
/// returns the raw `Runtime.RemoteObject` (`returnByValue: false`) so DOM
/// element handles (`objectId`) can be described via `DOM.describeNode`.
pub(crate) fn call_handle_raw<'a, A: Serialize>(
    object_id: &'a str,
    function: &'a str,
    argument: A,
) -> HandleCall<'a, A> {
    HandleCall {
        function_declaration: function,
        object_id,
        arguments: [Argument { value: argument }],
        silent: true,
        return_by_value: false,
        await_promise: false,
        returns: PhantomData,
    }
}

/// Borrowed `Runtime.callFunctionOn` params invoking a zero-argument method on
/// a kept remote-object handle (`objectId`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HandleCallNoArgs<'a, R = CallFunctionOnReturns> {
    function_declaration: &'a str,
    object_id: &'a str,
    silent: bool,
    return_by_value: bool,
    await_promise: bool,
    #[serde(skip)]
    returns: PhantomData<fn() -> R>,
}

impl<R: DeserializeOwned> Command for HandleCallNoArgs<'_, R> {
    const METHOD: &'static str = "Runtime.callFunctionOn";
    type Returns = R;
}

/// The command that invokes `function` on `object_id` with no arguments,
/// decoding `result.value` straight into `R` from the CDP frame's bytes
/// (ADR 0140's C1).
pub(crate) fn call_handle_no_args_typed<'a, R: DeserializeOwned>(
    object_id: &'a str,
    function: &'a str,
    await_promise: bool,
) -> HandleCallNoArgs<'a, TypedCallReturns<R>> {
    HandleCallNoArgs {
        function_declaration: function,
        object_id,
        silent: true,
        return_by_value: true,
        await_promise,
        returns: PhantomData,
    }
}
