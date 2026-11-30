//! A call into an isolated world as CDP takes it: `Runtime.callFunctionOn`
//! on the world's execution context, with one argument, its answer awaited
//! and returned by value, never through `Runtime.enable` (ADR 0019). Pure,
//! so the check-and-arm round trip's benchmark sends the very command the
//! guard sends (ADR 0071), and borrowing the function's source (C2-1) so no
//! read allocates a copy of its script in Rust.

use goodfetch_cdp::Command;
use goodfetch_cdp::generated::runtime::{
    CallFunctionOnReturns, EvaluateReturns, ExecutionContextId,
};
use serde::Serialize;

#[derive(Serialize)]
struct Arg<A> {
    value: A,
}

/// Borrowed `Runtime.callFunctionOn` params borrowing the function's source
/// and taking either an owned or borrowed argument so callers clone neither.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorldCall<'a, A> {
    function_declaration: &'a str,
    arguments: [Arg<A>; 1],
    silent: bool,
    return_by_value: bool,
    await_promise: bool,
    execution_context_id: ExecutionContextId,
}

impl<A: Serialize> Command for WorldCall<'_, A> {
    const METHOD: &'static str = "Runtime.callFunctionOn";
    type Returns = CallFunctionOnReturns;
}

/// The command that calls `function`, a JavaScript function's source,
/// with `argument` (owned or borrowed) in the world whose context is
/// `context`.
pub(crate) fn call<A: Serialize>(
    function: &str,
    argument: A,
    context: ExecutionContextId,
) -> WorldCall<'_, A> {
    WorldCall {
        function_declaration: function,
        arguments: [Arg { value: argument }],
        silent: true,
        return_by_value: true,
        await_promise: true,
        execution_context_id: context,
    }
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
pub(crate) struct HandleCall<'a, A> {
    function_declaration: &'a str,
    object_id: &'a str,
    arguments: [Arg<A>; 1],
    silent: bool,
    return_by_value: bool,
    await_promise: bool,
}

impl<A: Serialize> Command for HandleCall<'_, A> {
    const METHOD: &'static str = "Runtime.callFunctionOn";
    type Returns = CallFunctionOnReturns;
}

/// The command that invokes `function` on `object_id` with `argument`.
pub(crate) fn call_handle<'a, A: Serialize>(
    object_id: &'a str,
    function: &'a str,
    argument: A,
    await_promise: bool,
) -> HandleCall<'a, A> {
    HandleCall {
        function_declaration: function,
        object_id,
        arguments: [Arg { value: argument }],
        silent: true,
        return_by_value: true,
        await_promise,
    }
}

/// Borrowed `Runtime.callFunctionOn` params invoking a zero-argument method on
/// a kept remote-object handle (`objectId`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HandleCallNoArgs<'a> {
    function_declaration: &'a str,
    object_id: &'a str,
    silent: bool,
    return_by_value: bool,
    await_promise: bool,
}

impl Command for HandleCallNoArgs<'_> {
    const METHOD: &'static str = "Runtime.callFunctionOn";
    type Returns = CallFunctionOnReturns;
}

/// The command that invokes `function` on `object_id` with no arguments.
pub(crate) fn call_handle_no_args<'a>(
    object_id: &'a str,
    function: &'a str,
    await_promise: bool,
) -> HandleCallNoArgs<'a> {
    HandleCallNoArgs {
        function_declaration: function,
        object_id,
        silent: true,
        return_by_value: true,
        await_promise,
    }
}
