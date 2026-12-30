//! The commands a page function's evaluation sends (ADR 0085): its
//! isolated world, the engine's own apart from the guard's, so a page
//! function neither sees the page's globals nor touches the guard's state,
//! its one-time walker installer returning a remote-object handle, its
//! handle-based call in that world (`Runtime.callFunctionOn`), and its
//! main-world evaluation (`Runtime.evaluate`), never through `Runtime.enable`
//! (ADR 0019).

use goodfetch_cdp::Command;
use goodfetch_cdp::generated::{page, runtime};
use serde::Serialize;

/// The isolated world page functions run in on request.
const PAGE_FUNCTION_WORLD: &str = "goodfetch-page-functions";

/// The command that makes, or finds by its name, the page functions'
/// isolated world in `frame`'s document.
pub(crate) fn page_function_world(frame: page::FrameId) -> page::CreateIsolatedWorldParams {
    page::CreateIsolatedWorldParams {
        frame_id: frame,
        world_name: Some(PAGE_FUNCTION_WORLD.to_owned()),
        grant_univeral_access: None,
        content_security_policy: None,
    }
}

/// Borrowed `Runtime.evaluate` params for main-world page function
/// evaluation without cloning the expression string.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MainEvaluation<'a> {
    expression: &'a str,
    silent: bool,
    return_by_value: bool,
    await_promise: bool,
}

impl Command for MainEvaluation<'_> {
    const METHOD: &'static str = "Runtime.evaluate";
    type Returns = runtime::EvaluateReturns;
}

/// The command that evaluates `expression` in the main world of the page's
/// main frame, its promise awaited and its value returned by value.
pub(crate) fn evaluation(expression: &str) -> MainEvaluation<'_> {
    MainEvaluation {
        expression,
        silent: true,
        return_by_value: true,
        await_promise: true,
    }
}

/// Borrowed `Runtime.callFunctionOn` params that install the walker helper
/// bundle once in an isolated world context and return its remote-object
/// handle (`returnByValue: false`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstallWalker<'a> {
    function_declaration: &'a str,
    silent: bool,
    return_by_value: bool,
    await_promise: bool,
    execution_context_id: runtime::ExecutionContextId,
}

impl Command for InstallWalker<'_> {
    const METHOD: &'static str = "Runtime.callFunctionOn";
    type Returns = runtime::CallFunctionOnReturns;
}

/// The command that installs `installer` in `context` and answers its
/// remote-object handle.
pub(crate) fn install_walker(
    installer: &str,
    context: runtime::ExecutionContextId,
) -> InstallWalker<'_> {
    InstallWalker {
        function_declaration: installer,
        silent: true,
        return_by_value: false,
        await_promise: false,
        execution_context_id: context,
    }
}

/// How the isolated page-function walker handles its passive `MutationObserver`
/// flag for one invocation (ADR 0121).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WalkerDomMode {
    /// Plain evaluation: neither bails on prior DOM mutations nor clears them.
    Plain = 0,
    /// Locator evaluation whose closed-shadow cache was not freshly probed:
    /// bail before invoking the user callback if DOM mutations occurred.
    BailIfMutated = 1,
    /// Locator evaluation immediately after a closed-shadow sync: clear prior
    /// DOM mutations before invoking the user callback once.
    AfterSync = 2,
}

#[derive(Serialize)]
struct ModeArgument {
    value: u8,
}

/// Borrowed `Runtime.callFunctionOn` params that invoke a prepared page
/// function on the context's installed walker handle (`objectId`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HandleCall<'a> {
    function_declaration: &'a str,
    object_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<[ModeArgument; 1]>,
    silent: bool,
    return_by_value: bool,
    await_promise: bool,
}

impl Command for HandleCall<'_> {
    const METHOD: &'static str = "Runtime.callFunctionOn";
    type Returns = runtime::CallFunctionOnReturns;
}

/// The command that runs `function_declaration` with `this` bound to the
/// installed walker handle `object_id`, awaiting its promise and returning
/// the walked JSON value.
pub(crate) fn call_walker<'a>(
    object_id: &'a str,
    function_declaration: &'a str,
    dom_mode: WalkerDomMode,
) -> HandleCall<'a> {
    let arguments = match dom_mode {
        WalkerDomMode::Plain => None,
        WalkerDomMode::BailIfMutated | WalkerDomMode::AfterSync => Some([ModeArgument {
            value: dom_mode as u8,
        }]),
    };
    HandleCall {
        function_declaration,
        object_id,
        arguments,
        silent: true,
        return_by_value: true,
        await_promise: true,
    }
}
