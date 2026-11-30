//! A call into an isolated world as CDP takes it: `Runtime.callFunctionOn`
//! on the world's execution context, with one argument, its answer awaited
//! and returned by value, never through `Runtime.enable` (ADR 0019). Pure,
//! so the check-and-arm round trip's benchmark sends the very command the
//! guard sends (ADR 0071), and borrowing the function's source (C2-1) so no
//! read allocates a copy of its script in Rust.

use goodfetch_cdp::Command;
use goodfetch_cdp::generated::runtime::{CallFunctionOnReturns, ExecutionContextId};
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
