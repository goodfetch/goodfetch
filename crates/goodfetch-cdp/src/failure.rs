//! Why a command failed, as typed variants (ADR 0127): the browser's
//! refusal, classified here from its error's code and message, the only
//! place that reads them; a command the browser did not answer in time; or
//! a browser that is gone. The browser's own message is kept for diagnosis
//! in [`PartyText`], which has no accessor and formats redacted.

use std::borrow::Cow;
use std::fmt;

/// The browser's own text, never matched on outside this module and
/// redacted wherever it is formatted, as the engine's own party texts are:
/// the browser may echo what it was given, such as a cookie's value in an
/// answer that did not read, and a failure's text reaches the message of
/// the Error code it raises.
#[derive(Clone, PartialEq, Eq)]
pub struct PartyText(String);

impl PartyText {
    pub(crate) fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }
}

impl fmt::Debug for PartyText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "PartyText(<{} bytes, redacted>)", self.0.len())
    }
}

impl fmt::Display for PartyText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "<{} bytes, redacted>", self.0.len())
    }
}

/// What a refusal of the browser's says, by its message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The page or Session the command named is gone: closed, or its
    /// renderer crashed.
    TargetGone,
    /// The page is transitioning between documents during a navigation and has
    /// no active top-level document yet ("Not attached to an active page"):
    /// the target is alive, so the caller waits for the navigation to finish
    /// and retries or fails as `navigation_interrupted`, never `page_crashed`.
    PageNotActive,
    /// The URL is not one the browser can navigate to.
    InvalidUrl,
    /// The execution context or remote-object handle the command named is
    /// gone, such as after a navigation or release: a world or handle made
    /// in it must be made again.
    ContextGone,
    /// The browser holds no resource body for the request ID named by
    /// `Network.getResponseBody` (evicted from durable/network buffers or
    /// empty).
    ResourceGone,
    /// The browser does not support the command (JSON-RPC `-32601`, or
    /// Chromium's `-32000` `'<method>' wasn't found` refusal).
    MethodUnsupported,
    /// A message this table does not know yet: logged at `warn`, and the
    /// call that met it raises its own generic code (ADR 0127).
    Unrecognized,
}

/// Why a command failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Failure {
    /// The browser answered with an error.
    #[error("the browser refused `{method}` ({code}): {message}")]
    Refused {
        /// The command's method.
        method: Cow<'static, str>,
        /// What the refusal says.
        refusal: Refusal,
        /// The error's JSON-RPC code.
        code: i64,
        /// The browser's message.
        message: PartyText,
    },
    /// The browser did not answer within the command's timeout.
    #[error("the browser did not answer `{method}` in time")]
    TimedOut {
        /// The command's method.
        method: Cow<'static, str>,
    },
    /// The connection to the browser ended: its process exited or closed
    /// its end of the pipe.
    #[error("the browser's connection ended")]
    Disconnected,
    /// The command was never sent: its caller withheld it, as a page whose
    /// work item's lease ended sends nothing more (ADR 0087).
    #[error("`{method}` was withheld: the lease of the page's work item ended")]
    Withheld {
        /// The command's method.
        method: Cow<'static, str>,
    },
    /// The browser's answer was longer than the connection reads in one
    /// message ([`crate::MAX_FRAME`]): it was dropped, and the connection
    /// went on.
    #[error("the browser's answer to `{method}` is longer than one message the connection reads")]
    TooLarge {
        /// The command's method.
        method: Cow<'static, str>,
    },
    /// The browser's answer is not what the command returns.
    #[error("the browser's answer to `{method}` is not what it returns: {message}")]
    Unreadable {
        /// The command's method.
        method: Cow<'static, str>,
        /// What did not read.
        message: PartyText,
    },
}

/// The messages the browser refuses with, each with its meaning. Chromium's
/// texts, as its protocol handlers word them.
const REFUSALS: [(&str, Refusal); 12] = [
    ("Target closed", Refusal::TargetGone),
    ("Session with given id not found", Refusal::TargetGone),
    ("No target with given id found", Refusal::TargetGone),
    ("Not attached to an active page", Refusal::PageNotActive),
    ("Cannot navigate to invalid URL", Refusal::InvalidUrl),
    (
        "Cannot find context with specified id",
        Refusal::ContextGone,
    ),
    ("Execution context was destroyed", Refusal::ContextGone),
    ("Inspected target navigated or closed", Refusal::ContextGone),
    ("Could not find object with given id", Refusal::ContextGone),
    ("No frame for given id found", Refusal::ContextGone),
    (
        "No resource with given identifier found",
        Refusal::ResourceGone,
    ),
    (
        "No data found for resource with given identifier",
        Refusal::ResourceGone,
    ),
];

/// JSON-RPC server error code Chromium uses alongside `-32601` for
/// unsupported CDP methods (e.g. `'Browser.setGlobalPrivacyControl' wasn't found`).
const JSON_RPC_SERVER_ERROR: i64 = -32000;

/// JSON-RPC 2.0 "Method not found" error code.
const JSON_RPC_METHOD_NOT_FOUND: i64 = -32601;

impl Failure {
    /// The failure an error object of the browser's answer to `method` is,
    /// from its `code` and `message` fields directly without allocating a
    /// `serde_json::Value` (ADR 0140's C1).
    pub(crate) fn refused_parts(
        method: impl Into<Cow<'static, str>>,
        code: i64,
        message: impl Into<String>,
    ) -> Self {
        let method = method.into();
        let message = message.into();
        let refusal = if code == JSON_RPC_METHOD_NOT_FOUND
            || (code == JSON_RPC_SERVER_ERROR && message.ends_with("wasn't found"))
        {
            Refusal::MethodUnsupported
        } else {
            REFUSALS
                .iter()
                .find(|(text, _)| message.starts_with(text))
                .map_or(Refusal::Unrecognized, |(_, refusal)| *refusal)
        };
        let party_text = PartyText::new(message);
        if refusal == Refusal::Unrecognized {
            tracing::warn!(
                method = method.as_ref(),
                code,
                message = %party_text,
                "an unrecognized refusal of the browser's"
            );
        }
        Self::Refused {
            method,
            refusal,
            code,
            message: party_text,
        }
    }
}

#[cfg(test)]
mod tests;
