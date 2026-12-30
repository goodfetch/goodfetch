//! JSON-RPC 2.0's messages as Goodfetch's protocol frames them (ADRs 0024
//! and 0038): one message per line, never a batch, every failure an error
//! object whose `data` names its Error code and says whether a retry may
//! succeed. A message is the JSON-RPC protocol's unit in the format
//! registry, whose recorded transcripts hold one per line (ADR 0066).

use std::borrow::Cow;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::catalog::{ErrorCodeDefinition, ErrorGroup};

/// The `jsonrpc` member every message carries, `"2.0"`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Version;

impl Serialize for Version {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("2.0")
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Cow::<str>::deserialize(deserializer)?;
        if text == "2.0" {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom("`jsonrpc` is not \"2.0\""))
        }
    }
}

impl JsonSchema for Version {
    fn schema_name() -> Cow<'static, str> {
        "JsonRpcVersion".into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "JSON-RPC's version, always \"2.0\".",
            "const": "2.0",
        })
    }
}

/// A request's id, which its reply carries back.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(untagged)]
pub enum RequestId {
    /// A number the Client chose.
    Number(i64),
    /// A string the Client chose.
    Text(String),
}

/// A call that expects a reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Always `"2.0"`.
    pub jsonrpc: Version,
    /// What the reply carries back.
    pub id: RequestId,
    /// The operation, or `hello`.
    pub method: String,
    /// Its params, a JSON object.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_option_plain_value"
    )]
    pub params: Option<Value>,
}

/// The member of a request's params that holds its [`RequestMeta`] (ADR
/// 0132), an envelope field, not a catalog parameter: `xtask codegen` adds
/// it to every request's params, and no generator gives it a member.
pub const META: &str = "_meta";

/// What a request's `_meta` holds (ADR 0132), which its runtime writes and
/// never a program: its Trace context, with no Baggage, and the raw mark of
/// a call a program made through the raw `call` (ADR 0099). A closed
/// object: the engine refuses any other key. The schema checks only that
/// each Trace context field is a string: a receiver drops a value it cannot
/// use, and never fails the call for it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequestMeta {
    /// The caller's span, as W3C Trace Context's `traceparent` header
    /// holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub traceparent: Option<String>,
    /// Its vendors' values, as W3C Trace Context's `tracestate` header
    /// holds them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tracestate: Option<String>,
    /// Whether the program sent the call through the raw `call`, the way
    /// down to an operation its SDK does not generate (ADR 0099): an SDK
    /// sets it on that call alone, and refuses a `_meta` the program writes
    /// into its params, so a program neither forges nor removes it. The
    /// engine validates and enforces a raw call as any other.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub raw: bool,
    /// Optional per-call naming form override (ADR 0099): a Framework adapter
    /// riding on an SDK's Connection sends `tool` here so the engine renders
    /// names in error messages and `fix` hints in tool form. Strictly cosmetic:
    /// naming form confers no authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub form: Option<crate::catalog::Form>,
    /// Whether this invocation acts for a model on a shared SDK Connection
    /// (ADR 0092): a Framework adapter's runtime sets this per call so the
    /// engine enforces model permissions for this invocation alone without
    /// changing the Connection's own role. Strictly monotonic: `false` never
    /// relaxes a restricted surface (`mcp`, `worker`, `http_listener`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub acting_for_model: bool,
}

impl RequestMeta {
    /// Its Trace context.
    #[must_use]
    pub fn trace_context(self) -> TraceContext {
        TraceContext {
            traceparent: self.traceparent,
            tracestate: self.tracestate,
        }
    }
}

/// A request's Trace context (ADR 0132): W3C Trace Context's `traceparent`
/// and `tracestate`, as the engine reads them from a request's
/// [`RequestMeta`] and writes them in the `_meta` of a request it sends,
/// which is raw only when it sends a raw call's on to its Run's owner (ADR
/// 0099).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TraceContext {
    /// The caller's span, as W3C Trace Context's `traceparent` header
    /// holds it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traceparent: Option<String>,
    /// Its vendors' values, as W3C Trace Context's `tracestate` header
    /// holds them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tracestate: Option<String>,
}

/// A message that expects no reply, such as `$/cancel`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Notification {
    /// Always `"2.0"`.
    pub jsonrpc: Version,
    /// What it says.
    pub method: String,
    /// Its params, a JSON object.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_option_plain_value"
    )]
    pub params: Option<Value>,
}

/// The reply to a call that succeeded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Response {
    /// Always `"2.0"`.
    pub jsonrpc: Version,
    /// The call's id.
    pub id: RequestId,
    /// What the call answered.
    #[serde(deserialize_with = "deserialize_plain_value")]
    pub result: Value,
}

/// The reply to a call that failed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorResponse {
    /// Always `"2.0"`.
    pub jsonrpc: Version,
    /// The call's id, or `null` when the engine could not read one.
    pub id: Option<RequestId>,
    /// The failure.
    pub error: ErrorObject,
}

/// A failure on the wire (ADR 0038).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorObject {
    /// One of JSON-RPC's predefined codes for a protocol failure; otherwise
    /// the numeric class of the Error code's group, from −32000 to −32099.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: i32,
    /// What went wrong, for people; never matched on.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub message: String,
    /// The Error code and its details.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub data: ErrorData,
}

impl ErrorObject {
    /// The group carried by the numeric class, including the predefined
    /// JSON-RPC failures (ADR 0079). A newer code keeps its received name.
    #[must_use]
    pub fn group(&self) -> ErrorGroup {
        ErrorGroup::ALL
            .into_iter()
            .find(|group| group.json_rpc_class() == self.code)
            .or_else(|| ProtocolFailure::from_code(self.code).map(ProtocolFailure::group))
            .unwrap_or(ErrorGroup::Internal)
    }

    /// Builds a failure with the catalog's numeric class, code and retry flag.
    #[must_use]
    pub fn from_definition(
        definition: &ErrorCodeDefinition,
        message: String,
        details: Map<String, Value>,
    ) -> Self {
        Self {
            code: definition.group.json_rpc_class(),
            message,
            data: ErrorData {
                code: definition.name.to_owned(),
                retryable: definition.retryable,
                details,
            },
        }
    }
}

/// What a failure's `data` holds: its Error code, whether the same call may
/// succeed when made again, and the code's own details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorData {
    /// The Error code, or the name of the protocol failure.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: String,
    /// Whether the same call may succeed when made again.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub retryable: bool,
    /// The code's details, such as `fix`.
    #[serde(flatten, deserialize_with = "deserialize_plain_map")]
    pub details: Map<String, Value>,
}

/// Any message of the protocol, as one line of a transcript holds it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Message {
    /// A call.
    Request(Request),
    /// A message that expects no reply.
    Notification(Notification),
    /// A success.
    Response(Response),
    /// A failure.
    Error(ErrorResponse),
}

/// A failure of the protocol itself, which takes one of the codes JSON-RPC
/// 2.0 predefines (ADR 0038) and maps to a group as ADR 0079 says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProtocolFailure {
    /// A line that is no JSON.
    ParseError,
    /// JSON that is no request or notification this protocol reads, a
    /// batch included, or a connection that does not open with `hello`.
    InvalidRequest,
    /// A line longer than the engine reads.
    MessageTooLarge,
    /// JSON nested deeper than the engine reads.
    MessageTooDeep,
    /// An operation no Product carries.
    MethodNotFound,
    /// Params that are not the operation's.
    InvalidParams,
    /// A failure inside the RPC layer itself, such as a reply it cannot
    /// encode.
    InternalError,
}

impl ProtocolFailure {
    /// The standard failure for a bare JSON-RPC code. Size and depth errors
    /// share `invalid_request`'s number and require an explicit name.
    #[must_use]
    pub fn from_code(code: i32) -> Option<Self> {
        Self::ALL.into_iter().find(|failure| failure.code() == code)
    }

    /// Every failure of the protocol itself, in declaration order.
    pub const ALL: [Self; 7] = [
        Self::ParseError,
        Self::InvalidRequest,
        Self::MessageTooLarge,
        Self::MessageTooDeep,
        Self::MethodNotFound,
        Self::InvalidParams,
        Self::InternalError,
    ];

    /// Its name, which the error's `data.code` carries.
    pub fn name(self) -> &'static str {
        match self {
            Self::ParseError => "parse_error",
            Self::InvalidRequest => "invalid_request",
            Self::MessageTooLarge => "message_too_large",
            Self::MessageTooDeep => "message_too_deep",
            Self::MethodNotFound => "method_not_found",
            Self::InvalidParams => "invalid_params",
            Self::InternalError => "internal_error",
        }
    }

    /// The JSON-RPC code it takes.
    pub fn code(self) -> i32 {
        match self {
            Self::ParseError => -32700,
            Self::InvalidRequest | Self::MessageTooLarge | Self::MessageTooDeep => -32600,
            Self::MethodNotFound => -32601,
            Self::InvalidParams => -32602,
            Self::InternalError => -32603,
        }
    }

    /// The group an SDK raises it in (ADR 0079).
    pub fn group(self) -> ErrorGroup {
        match self {
            Self::MethodNotFound | Self::InvalidParams => ErrorGroup::Program,
            Self::ParseError
            | Self::InvalidRequest
            | Self::MessageTooLarge
            | Self::MessageTooDeep
            | Self::InternalError => ErrorGroup::Internal,
        }
    }
}

/// Deserializes an arbitrary JSON value without `serde_json`'s `raw_value`
/// sentinel key (`$serde_json::private::RawValue`) hijack, so untrusted JSON
/// objects carrying that key round-trip verbatim instead of being reinterpreted
/// as raw JSON or failing to parse when sorted first.
pub(crate) fn deserialize_plain_value<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Value, D::Error> {
    deserializer.deserialize_any(PlainValueVisitor)
}

/// Optional counterpart of [`deserialize_plain_value`], treating `null` as
/// `None` to match `Option<Value>`.
pub(crate) fn deserialize_option_plain_value<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    struct OptionPlainValueVisitor;

    impl<'de> Visitor<'de> for OptionPlainValueVisitor {
        type Value = Option<Value>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an optional JSON value")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserialize_plain_value(deserializer).map(Some)
        }
    }

    deserializer.deserialize_option(OptionPlainValueVisitor)
}

/// Optional-sequence counterpart of [`deserialize_plain_value`], treating
/// `null` as `None` to match `Option<Vec<Value>>`.
pub(crate) fn deserialize_option_plain_values<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<Value>>, D::Error> {
    struct OptionPlainValuesVisitor;

    impl<'de> Visitor<'de> for OptionPlainValuesVisitor {
        type Value = Option<Vec<Value>>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an optional array of JSON values")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_seq(PlainSeqVisitor).map(Some)
        }
    }

    deserializer.deserialize_option(OptionPlainValuesVisitor)
}

/// Map counterpart of [`deserialize_plain_value`] for flattened object fields.
fn deserialize_plain_map<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Map<String, Value>, D::Error> {
    deserializer.deserialize_map(PlainMapVisitor)
}

struct PlainSeqVisitor;

impl<'de> Visitor<'de> for PlainSeqVisitor {
    type Value = Vec<Value>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(PlainValueSeed)? {
            items.push(item);
        }
        Ok(items)
    }
}

struct PlainMapVisitor;

impl<'de> Visitor<'de> for PlainMapVisitor {
    type Value = Map<String, Value>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut entries = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value_seed(PlainValueSeed)?;
            entries.insert(key, value);
        }
        Ok(entries)
    }
}

struct PlainValueSeed;

impl<'de> DeserializeSeed<'de> for PlainValueSeed {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserialize_plain_value(deserializer)
    }
}

struct PlainValueVisitor;

impl<'de> Visitor<'de> for PlainValueVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_i128<E: serde::de::Error>(self, value: i128) -> Result<Value, E> {
        let deserializer = serde::de::value::I128Deserializer::new(value);
        Number::deserialize(deserializer).map(Value::Number)
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u128<E: serde::de::Error>(self, value: u128) -> Result<Value, E> {
        let deserializer = serde::de::value::U128Deserializer::new(value);
        Number::deserialize(deserializer).map(Value::Number)
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(Number::from_f64(value).map_or(Value::Null, Value::Number))
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserialize_plain_value(deserializer)
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Value, A::Error> {
        PlainSeqVisitor.visit_seq(seq).map(Value::Array)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Value, A::Error> {
        PlainMapVisitor.visit_map(map).map(Value::Object)
    }
}

#[cfg(test)]
mod tests;
