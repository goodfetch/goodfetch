//! Typed isolated-world `Runtime.callFunctionOn` calls whose `result.value`
//! decodes straight from the CDP frame's bytes into `R` without an
//! intermediate `serde_json::Value` (ADR 0140's C1).

use std::marker::PhantomData;

use goodfetch_cdp::Command;
use goodfetch_cdp::generated::runtime::{ExceptionDetails, ExecutionContextId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
struct Arg<A> {
    value: A,
}

/// The subset of `Runtime.callFunctionOn`'s return value that a typed page
/// read inspects, decoding `result.value` straight into `R` from the CDP
/// frame's bytes with no intermediate `serde_json::Value` (ADR 0140's C1).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", bound(deserialize = "R: Deserialize<'de>"))]
pub(crate) struct TypedCallReturns<R> {
    pub(crate) result: TypedRemoteObject<R>,
    #[serde(default)]
    pub(crate) exception_details: Option<ExceptionDetails>,
}

/// The `value` member of `Runtime.RemoteObject`, decoded directly as `R`.
#[derive(Deserialize)]
#[serde(bound(deserialize = "R: Deserialize<'de>"))]
pub(crate) struct TypedRemoteObject<R> {
    #[serde(default = "none")]
    pub(crate) value: Option<R>,
}

fn none<T>() -> Option<T> {
    None
}

/// Borrowed `Runtime.callFunctionOn` params whose answer decodes
/// `result.value` straight into `R` from the CDP frame's bytes.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TypedWorldCall<'a, A, R> {
    function_declaration: &'a str,
    arguments: [Arg<A>; 1],
    silent: bool,
    return_by_value: bool,
    await_promise: bool,
    execution_context_id: ExecutionContextId,
    #[serde(skip)]
    returns: PhantomData<fn() -> R>,
}

impl<A: Serialize, R: DeserializeOwned> Command for TypedWorldCall<'_, A, R> {
    const METHOD: &'static str = "Runtime.callFunctionOn";
    type Returns = TypedCallReturns<R>;
}

/// The command that calls `function`, a JavaScript function's source, with
/// `argument` in the world whose context is `context`, decoding `result.value`
/// straight into `R` from the CDP frame's bytes.
pub(crate) fn call_typed<A: Serialize, R: DeserializeOwned>(
    function: &str,
    argument: A,
    context: ExecutionContextId,
) -> TypedWorldCall<'_, A, R> {
    TypedWorldCall {
        function_declaration: function,
        arguments: [Arg { value: argument }],
        silent: true,
        return_by_value: true,
        await_promise: true,
        execution_context_id: context,
        returns: PhantomData,
    }
}
