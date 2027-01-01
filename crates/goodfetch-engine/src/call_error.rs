//! A failure a call answers with (ADR 0038): an Error code of the catalog
//! with its message and details, or a failure of the protocol itself.
//! Handlers and the modules beneath them build one; only the RPC layer
//! turns it into the wire's error object, in the form of the Connection it
//! answers (ADR 0099), the names [`named`] marks in its text included.

use std::fmt;

use goodfetch_protocol::catalog::ErrorCodeDefinition;
use goodfetch_protocol::checkpoint::{FORMAT_VERSION_UNSUPPORTED, FormatVersionUnsupportedDetails};
use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy, Form};
use goodfetch_protocol::formats::{Compatibility, Format};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, ProtocolFailure};
use goodfetch_protocol::naming;
use serde::Serialize;
use serde_json::{Map, Value};

pub mod named;

/// The `tracing` target of outcome records (ADR 0072): Error codes no
/// JSON-RPC reply carries (for example, a Run's driver or a Live view
/// channel error). Kept equal to [`crate::runs::outcome::OUTCOME_TARGET`]
/// by a compile-time assertion there.
pub(crate) const OUTCOME_TARGET: &str = "goodfetch::run::outcome";

/// A failure a call answers with: an Error code of the catalog, with its
/// message and details, or a failure of the protocol itself.
#[derive(Clone)]
pub struct CallError(Box<Failure>);

#[derive(Clone)]
enum Failure {
    Code {
        definition: &'static ErrorCodeDefinition,
        /// Whether a retry may succeed; defaults to `definition.retryable` and
        /// can be cleared when input may already have reached the site.
        retryable: bool,
        /// Its message, each name [`named`] marked in it canonical.
        message: String,
        /// Its details, each name marked in them canonical.
        details: Map<String, Value>,
        /// Its message and details as written, when they mark a name,
        /// which the RPC layer renders in its Connection's form.
        marked: Option<Box<Marked>>,
    },
    Protocol {
        failure: ProtocolFailure,
        message: String,
    },
    /// A failure relayed from another Goodfetch process (such as a Browser
    /// host) whose Error code was not in this catalog.
    Forwarded {
        code: i32,
        error_code: &'static str,
        retryable: bool,
        message: String,
        details: Map<String, Value>,
    },
}

/// A failure's message and details as written, marks and all.
#[derive(Clone)]
struct Marked {
    message: String,
    details: Map<String, Value>,
}

impl Marked {
    /// Its message and details with each mark rendered in `form`.
    fn rendered(&self, form: Form) -> (String, Map<String, Value>) {
        let details = self
            .details
            .iter()
            .map(|(key, value)| (key.clone(), named::render_value(value, form)))
            .collect();
        (named::render(&self.message, form).into_owned(), details)
    }
}

impl CallError {
    /// A failure with an Error code of the catalog and the code's details,
    /// which serialize to a JSON object. Its message, and a text of its
    /// details such as a `fix`, may mark the names its Client spells in
    /// its own form (ADR 0099) with [`named`].
    pub fn new(
        definition: &'static ErrorCodeDefinition,
        message: impl Into<String>,
        details: &impl Serialize,
    ) -> Self {
        let message = message.into();
        let details = match serde_json::to_value(details) {
            Ok(Value::Object(details)) => details,
            _ => Map::new(),
        };
        let (message, details, marked) =
            if named::marked(&message) || details.values().any(named::marked_value) {
                let marked = Marked { message, details };
                let (message, details) = marked.rendered(Form::Catalog);
                (message, details, Some(Box::new(marked)))
            } else {
                (message, details, None)
            };
        Self(Box::new(Failure::Code {
            definition,
            retryable: definition.retryable,
            message,
            details,
            marked,
        }))
    }

    /// A failure of the protocol itself, such as params that are not the
    /// operation's: a name marked in its message reads canonically.
    pub fn protocol(failure: ProtocolFailure, message: impl Into<String>) -> Self {
        let message = message.into();
        Self(Box::new(Failure::Protocol {
            failure,
            message: named::render(&message, Form::Catalog).into_owned(),
        }))
    }

    /// The failure as the call `operation`, a catalog name, answers it
    /// (ADRs 0079 and 0099): its message headed by the operation in the
    /// Client's `form`, and `operation` in its details by its canonical
    /// name. A failure that already names its operation, and a protocol
    /// failure, stay as they are.
    #[must_use]
    pub fn in_call(mut self, operation: &str, form: Form) -> Self {
        if let Failure::Code {
            message,
            details,
            marked,
            ..
        } = &mut *self.0
            && !details.contains_key("operation")
        {
            let spelled = naming::operation(form, operation);
            let head = |message: &mut String, details: &mut Map<String, Value>| {
                *message = format!("{spelled}: {message}");
                details.insert("operation".to_owned(), Value::from(operation));
            };
            head(message, details);
            if let Some(marked) = marked {
                head(&mut marked.message, &mut marked.details);
            }
        }
        self
    }

    /// Reconstructs a [`CallError`] from a wire [`ErrorObject`] returned by
    /// another Goodfetch process such as a Browser host, preserving its Error
    /// code, retryable flag, message and details.
    pub fn from_wire(error: ErrorObject) -> Self {
        if let Some(definition) = goodfetch_protocol::entries::error_code(&error.data.code) {
            return Self(Box::new(Failure::Code {
                definition,
                retryable: error.data.retryable,
                message: error.message,
                details: error.data.details,
                marked: None,
            }));
        }
        let protocol = match error.code {
            -32700 => Some(ProtocolFailure::ParseError),
            -32600 => Some(ProtocolFailure::InvalidRequest),
            -32601 => Some(ProtocolFailure::MethodNotFound),
            -32602 => Some(ProtocolFailure::InvalidParams),
            -32603 => Some(ProtocolFailure::InternalError),
            _ => None,
        };
        if let Some(failure) = protocol {
            return Self(Box::new(Failure::Protocol {
                failure,
                message: error.message,
            }));
        }
        Self(Box::new(Failure::Forwarded {
            code: error.code,
            error_code: "internal_error",
            retryable: error.data.retryable,
            message: error.message,
            details: error.data.details,
        }))
    }

    /// Its Error code, or the protocol failure's name.
    pub fn code(&self) -> &'static str {
        match &*self.0 {
            Failure::Code { definition, .. } => definition.name,
            Failure::Protocol { failure, .. } => failure.name(),
            Failure::Forwarded { error_code, .. } => error_code,
        }
    }

    /// Its Error code's details; none for a protocol failure.
    pub fn details(&self) -> Option<&Map<String, Value>> {
        match &*self.0 {
            Failure::Code { details, .. } | Failure::Forwarded { details, .. } => Some(details),
            Failure::Protocol { .. } => None,
        }
    }

    /// What it says, for people.
    pub fn message(&self) -> &str {
        match &*self.0 {
            Failure::Code { message, .. }
            | Failure::Protocol { message, .. }
            | Failure::Forwarded { message, .. } => message,
        }
    }

    /// Marks this failure non-retryable, overriding its catalog default when
    /// input may already have reached the site so callers never replay it
    /// automatically (ADRs 0019 and 0085).
    #[must_use]
    pub fn non_retryable(mut self) -> Self {
        match &mut *self.0 {
            Failure::Code { retryable, .. } | Failure::Forwarded { retryable, .. } => {
                *retryable = false;
            }
            Failure::Protocol { .. } => {}
        }
        self
    }

    /// Whether a retry may succeed; defaults to its Error code's catalog flag
    /// unless overridden with [`Self::non_retryable`], and is never true for a
    /// protocol failure.
    pub fn retryable(&self) -> bool {
        match &*self.0 {
            Failure::Code { retryable, .. } | Failure::Forwarded { retryable, .. } => *retryable,
            Failure::Protocol { .. } => false,
        }
    }

    /// Its numeric code on the wire: a predefined JSON-RPC code or its
    /// group's class.
    pub(crate) fn wire_code(&self) -> i32 {
        match &*self.0 {
            Failure::Code { definition, .. } => definition.group.json_rpc_class(),
            Failure::Protocol { failure, .. } => failure.code(),
            Failure::Forwarded { code, .. } => *code,
        }
    }

    /// Its error object, as the wire carries it and as a CLI command that
    /// fails before any call prints it: each name it marks canonical.
    pub fn to_error_object(&self) -> ErrorObject {
        self.object(
            self.message().to_owned(),
            self.details().cloned().unwrap_or_default(),
        )
    }

    /// Its error object as a Connection whose Client writes `form` receives
    /// it (ADR 0099): each name its message and its details' texts mark
    /// spelled in that form, its structured fields, such as `limit`'s
    /// `key`, canonical.
    pub fn to_error_object_in(&self, form: Form) -> ErrorObject {
        match &*self.0 {
            Failure::Code {
                marked: Some(marked),
                ..
            } => {
                let (message, details) = marked.rendered(form);
                self.object(message, details)
            }
            Failure::Code { .. } | Failure::Protocol { .. } | Failure::Forwarded { .. } => {
                self.to_error_object()
            }
        }
    }

    /// Records, under [`OUTCOME_TARGET`], that this Error code was sent
    /// outside JSON-RPC dispatch (for example, a Live view channel error), so
    /// ADR 0072's exercise audit still sees it.
    pub(crate) fn record_outcome(&self) {
        tracing::trace!(
            target: OUTCOME_TARGET,
            error_code = self.code(),
            "error sent outside rpc dispatch"
        );
    }

    /// Its error object with `message` and `details`.
    fn object(&self, message: String, details: Map<String, Value>) -> ErrorObject {
        ErrorObject {
            code: self.wire_code(),
            message,
            data: ErrorData {
                code: self.code().to_owned(),
                retryable: self.retryable(),
                details,
            },
        }
    }
}

impl fmt::Debug for CallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let empty = Map::new();
        let details = self.details().unwrap_or(&empty);
        formatter
            .debug_struct("CallError")
            .field("code", &self.code())
            .field("message", &self.message())
            .field("retryable", &self.retryable())
            .field("details", details)
            .finish()
    }
}

impl fmt::Display for CallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code(), self.message())
    }
}

impl std::error::Error for CallError {}

/// A call cancelled directly by its Client, without a person or a closed value (ADR 0113).
#[must_use]
pub fn cancelled_by_client() -> CallError {
    CallError::new(
        &CALL_CANCELLED,
        "The call was cancelled by its Client.",
        &CallCancelledDetails {
            by: CancelledBy::Client,
            closed: None,
            person: None,
        },
    )
}

/// The refusal of a file of `format` at the version `found`, which this
/// engine, reading `format`'s own version, makes `compatibility` of: what
/// to upgrade, or `upgrade-files` for an older major (ADRs 0030 and 0066).
pub fn format_refusal(format: &Format, found: &str, compatibility: Compatibility) -> CallError {
    let supported = format.version.to_string();
    let (message, fix) = match compatibility {
        Compatibility::OlderMajor => (
            format!(
                "The file is {} {found}, of an older major than this engine's {supported}; run `upgrade-files` to upgrade it.",
                format.name
            ),
            "Run `upgrade-files`, then try again.".to_owned(),
        ),
        Compatibility::NewerMinor | Compatibility::NewerMajor | Compatibility::Compatible => (
            format!(
                "The file is {} {found}, newer than this engine's {supported}; upgrade Goodfetch to read it.",
                format.name
            ),
            format!(
                "Upgrade Goodfetch to a version that reads {} {found}.",
                format.name
            ),
        ),
    };
    CallError::new(
        &FORMAT_VERSION_UNSUPPORTED,
        message,
        &FormatVersionUnsupportedDetails {
            format: format.name.to_owned(),
            found: found.to_owned(),
            supported,
            fix,
        },
    )
}

/// The refusal of a shared store of `format` at the version `found` whose
/// lowest minor is newer than this engine (ADR 0098): the Product version
/// `install` and newer can use it.
pub fn store_refusal(format: &Format, found: &str, install: &str) -> CallError {
    CallError::new(
        &FORMAT_VERSION_UNSUPPORTED,
        format!(
            "The {} ({found}) was last written by a newer engine and can be used from Goodfetch {install} on, newer than this engine; install Goodfetch {install} or newer to use it.",
            format.name
        ),
        &FormatVersionUnsupportedDetails {
            format: format.name.to_owned(),
            found: found.to_owned(),
            supported: format.version.to_string(),
            fix: format!("Install Goodfetch {install} or newer, then try again."),
        },
    )
}

#[cfg(test)]
mod tests;
