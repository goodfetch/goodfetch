//! What a catalog entry declares: an operation, an event, an Error code, a
//! Plugin kind, a metric, a Setting, a Hook stage or a value of a shared
//! type, with the markers and versions ADRs 0030, 0038, 0050 and 0095 give
//! it. Each module that defines entries lists them in one
//! `Entries` value, which the emitter reads.
//!
//! Size: one concern, the catalog schema types (`Entries`, `Operation`,
//! `Event`, `ErrorCodeDefinition`, `PluginKind`, `HookStage`, `Metric`,
//! `Setting` metadata and `Product`/`Stability` markers) kept in one module
//! so every protocol module imports the catalog vocabulary from one path.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

pub mod sections;
mod setting;

pub(crate) use setting::shape_json;
pub use setting::{
    Authority, HostList, PriceValue, SettingJson, SettingScope, SettingWord, ValueKind, ValueShape,
    WeakeningDirection, wire_millis,
};

/// The protocol's version, `major.minor` (ADR 0030), written on the wire as
/// that text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProtocolVersion {
    /// Raised by a breaking change.
    pub major: u16,
    /// Raised by an additive change.
    pub minor: u16,
}

impl ProtocolVersion {
    /// The WebSocket subprotocol a Client offers an Exposed Daemon for this
    /// version, `goodfetch.v<major>` (ADR 0049; spec #606's Transports).
    #[must_use]
    pub fn websocket_subprotocol(self) -> String {
        format!("goodfetch.v{}", self.major)
    }
}

impl fmt::Display for ProtocolVersion {
    /// `major.minor`, as the catalog and the SDKs write it.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.major, self.minor)
    }
}

/// Text that is no `major.minor` version.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("`{0}` is no `major.minor` version")]
pub struct MalformedVersion(String);

impl FromStr for ProtocolVersion {
    type Err = MalformedVersion;

    /// Two decimal numbers without sign, leading zero or space, joined by a
    /// dot.
    fn from_str(text: &str) -> Result<Self, MalformedVersion> {
        let number = |part: &str| -> Option<u16> {
            let canonical = part == "0" || (!part.starts_with('0') && !part.is_empty());
            (canonical && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        };
        let malformed = || MalformedVersion(text.to_owned());
        let (major, minor) = text.split_once('.').ok_or_else(malformed)?;
        Ok(Self {
            major: number(major).ok_or_else(malformed)?,
            minor: number(minor).ok_or_else(malformed)?,
        })
    }
}

impl Serialize for ProtocolVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ProtocolVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Cow::<str>::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for ProtocolVersion {
    fn schema_name() -> Cow<'static, str> {
        "ProtocolVersion".into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "A version `major.minor` (ADR 0030).",
            "type": "string",
            "pattern": "^(0|[1-9][0-9]*)\\.(0|[1-9][0-9]*)$",
        })
    }
}

/// The version this crate speaks.
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// One of Goodfetch's two Products (ADR 0084), by its mark as the catalog
/// writes it.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Product {
    /// Browser automation; Foxhound contains it.
    Collie,
    /// Crawling, which contains Collie.
    Foxhound,
}

impl Product {
    /// Every value, in declaration order.
    pub const ALL: [Self; 2] = [Self::Collie, Self::Foxhound];

    /// The smallest Product that carries an entry defined in `module`, a
    /// `module_path!()`: Foxhound for an item of the `foxhound` module, Collie
    /// for any other (ADR 0099).
    pub fn of_module(module: &str) -> Self {
        if module.split("::").any(|segment| segment == "foxhound") {
            Self::Foxhound
        } else {
            Self::Collie
        }
    }

    /// Whether this Product carries everything `other` carries: each
    /// carries itself, and Foxhound contains Collie (ADR 0084).
    pub fn contains(self, other: Self) -> bool {
        match self {
            Self::Collie => other == Self::Collie,
            Self::Foxhound => true,
        }
    }

    /// The mark as the catalog writes it.
    pub fn as_str(self) -> &'static str {
        crate::wire_name::of(&self)
    }

    /// Its name, as prose and type names write it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Collie => "Collie",
            Self::Foxhound => "Foxhound",
        }
    }

    /// The name of its executable, its crate's (ADR 0090): the binary's
    /// name, the service name of what it exports and the name of its
    /// versioned copy in the Browser cache.
    pub fn executable_name(self) -> &'static str {
        match self {
            Self::Collie => "goodfetch-collie",
            Self::Foxhound => "goodfetch-foxhound",
        }
    }
}

/// What calling an operation does (ADR 0011).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationClass {
    /// Changes nothing.
    Read,
    /// Changes state, and calling it again changes nothing more.
    IdempotentWrite,
    /// Acts on the world, and is never treated as undone (ADR 0010).
    Effect,
}

impl OperationClass {
    /// Its `snake_case` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::IdempotentWrite => "idempotent_write",
            Self::Effect => "effect",
        }
    }
}

/// The shape an operation takes on every surface (ADR 0099), from which
/// each generator applies its one form, such as a method in each SDK or a
/// CLI command. Whether a call can be cancelled is [`Operation::cancellable`],
/// which an operation of any kind may be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    /// A call answered once with its result, which may wait (ADR 0080).
    RoundTrip,
    /// A round trip that never waits, such as ADR 0085's questions
    /// (`is_visible`, `count`), so it takes no timeout.
    Query,
    /// A read the SDK answers itself on a handle, such as `page.url` or
    /// `run.id`.
    Read,
    /// A call that opens a value the caller then names by its ID, such as a
    /// Run: its result carries the new value's ID, `<namespace>_id`.
    Opener,
    /// A call that stays in flight and sends its answer as notifications,
    /// such as an event subscription or a body read in chunks (ADR 0081).
    Sequence,
    /// A read the SDK sends again with the `position` of the value it read
    /// last, as `after`, which the engine answers once a newer value comes,
    /// until a value whose `last` is true: the program reads it as a
    /// sequence, each value the latest when it is read (ADR 0102), such as
    /// `run.progress`.
    Followed,
    /// A wait for an application state, armed when it is called (ADR 0080).
    Waiter,
    /// A side activity a program listens to, such as a page's console
    /// messages (ADR 0081).
    Event,
}

/// Which surfaces offer an operation (ADRs 0011, 0089, 0092, 0099 and 0106).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// Every surface of its Product: the SDKs, the CLI, MCP, skills, Code
    /// mode and the Framework adapters.
    AllSurfaces,
    /// The SDKs only, to the program's own code: a Session's cookies and a
    /// page's storage (ADR 0092), `page.lend` (ADR 0089), `effect.open` and
    /// `effect.close` (ADR 0106), the routes and their answers, whose
    /// handler is the program's own code (ADR 0085), and each read, which
    /// a handle answers from the answer that opened it without a message,
    /// such as `run.started_as` (ADR 0099). No CLI command, MCP
    /// tool, skill, Code mode global or Framework adapter offers it.
    SdkOnly,
    /// A person's answer, given in the Kennel or an interactive
    /// CLI prompt only (ADR 0011's list, such as a certificate's acceptance
    /// or a Limit raise; ADR 0141): no agent surface offers it, and the CLI
    /// offers it as a prompt, never as a generated command.
    PersonOnly,
}

impl Reach {
    /// Its `snake_case` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AllSurfaces => "all_surfaces",
            Self::SdkOnly => "sdk_only",
            Self::PersonOnly => "person_only",
        }
    }
}

/// The canonical names of the entries ADRs 0089, 0092 and 0106 keep to the
/// SDKs, and of the reads an SDK's handle answers without a message (ADR
/// 0099), which the catalog marks [`Reach::SdkOnly`] when it defines them.
/// Each surface generator other than the SDKs' refuses to offer an entry of
/// these names, so one added without the marker fails its checks.
pub const SDK_ONLY: [&str; 13] = [
    "session.cookies",
    "session.add_cookies",
    "session.clear_cookies",
    "page.local_storage",
    "page.session_storage",
    "page.lend",
    "session.grant_live_view",
    "session.revoke_live_view",
    "session.take_control",
    "session.hand_back",
    "effect.open",
    "effect.close",
    "run.started_as",
];

/// Whether an entry is under semver's promise (ADR 0030).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stability {
    /// Under semver.
    Stable,
    /// Outside semver until it is promoted.
    Experimental,
}

impl Stability {
    /// Its `snake_case` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Experimental => "experimental",
        }
    }
}

/// An entry's deprecation (ADRs 0030 and 0099), declared with `'static`
/// text in the catalog and read back with owned `Text` from its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deprecation<Text = &'static str> {
    /// The version that deprecated it.
    pub since: ProtocolVersion,
    /// The canonical name of the entry of its section that replaces it, if
    /// one does.
    pub replacement: Option<Text>,
    /// The earliest version that may remove it: a major after `since`'s.
    pub earliest_removal: ProtocolVersion,
    /// Why it goes, and what moving off it takes beyond the replacement.
    pub note: Text,
}

impl<Text: AsRef<str>> Deprecation<Text> {
    /// The deprecation's one text, which every SDK's type-level marker and
    /// run-time warning and the CLI's warning and `--help` carry (ADR 0099).
    pub fn message(&self) -> String {
        let note = self.note.as_ref();
        let (since, removal) = (self.since, self.earliest_removal);
        match &self.replacement {
            Some(replacement) => format!(
                "Since {since}, removed no earlier than {removal}: use `{}` instead. {note}",
                replacement.as_ref()
            ),
            None => format!("Since {since}, removed no earlier than {removal}: {note}"),
        }
    }
}

/// Registers a type's JSON Schema with the bundle's generator and returns
/// the reference to it.
pub type SchemaOf = fn(&mut SchemaGenerator) -> Schema;

/// The [`SchemaOf`] of `T`.
pub fn schema_of<T: JsonSchema>(generator: &mut SchemaGenerator) -> Schema {
    generator.subschema_for::<T>()
}

/// An operation of the Operation catalog (ADR 0038).
pub struct Operation {
    /// `<namespace>.<member>` in `snake_case` words (ADR 0099).
    pub name: &'static str,
    /// The one text of its SDK docstrings, MCP tool description and
    /// reference page.
    pub description: &'static str,
    /// What calling it does.
    pub class: OperationClass,
    /// The shape it takes on every surface.
    pub kind: OperationKind,
    /// The surfaces that offer it.
    pub reach: Reach,
    /// The type of its params.
    pub params: SchemaOf,
    /// The type of its result.
    pub result: SchemaOf,
    /// The events a call may send, each one of its module's or another's
    /// `Entries::events`.
    pub events: &'static [&'static Event],
    /// Whether a Client may cancel a call in flight.
    pub cancellable: bool,
    /// The stream of values its call takes from the Client, when it takes
    /// one (ADR 0024).
    pub input: Option<StreamInput>,
    /// The read that bounds it, when it is a sequence of what a Run
    /// committed (ADR 0099).
    pub bound: Option<Bound>,
    /// Its semver status.
    pub stability: Stability,
    /// Its deprecation, if any.
    pub deprecated: Option<Deprecation>,
    /// The version that added it.
    pub arrived_in: ProtocolVersion,
}

/// How an eligible call reaches a Daemon group member (ADR 0055).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupRouting {
    /// The receiving Daemon handles this call.
    Local,
    /// Consult the Run index when the call names a Run.
    RunOwner,
    /// Consult the Lead Daemon to place a new or resumed Run.
    Placement,
}

impl Operation {
    /// The routing decision for a call without a stream in either direction.
    /// A Partitioned crawl handles its own placement.
    #[must_use]
    pub fn group_routing(&self) -> GroupRouting {
        match self.name.split_once('.') {
            Some((
                "group" | "daemon" | "connection" | "config" | "audit" | "certs" | "cache"
                | "document" | "human_pause" | "usage" | "needs_you",
                _,
            )) => GroupRouting::Local,
            // Placement follows the registered name. An Opener can also open a
            // different kind of handle, and a contributed handler can be a round trip.
            Some(
                ("run" | "crawl" | "batch" | "recipe" | "catalog_run", "start") | ("run", "resume"),
            ) => GroupRouting::Placement,
            _ => GroupRouting::RunOwner,
        }
    }

    /// Reads per-field `arrived_in` minor versions from this operation's
    /// parameter JSON Schema, recursing into nested object properties, `$defs`
    /// references, `allOf`/`anyOf`/`oneOf` subschemas, and array `items`
    /// (ADR 0096; ticket #755).
    ///
    /// Nested fields are keyed by dotted paths (e.g. `"options.timeout"`, or
    /// `"items.*.field"` for properties of objects inside an array).
    #[must_use]
    pub fn param_field_minors(&self) -> std::collections::BTreeMap<String, ProtocolVersion> {
        let mut generator = schemars::generate::SchemaSettings::draft2020_12().into_generator();
        let schema = (self.params)(&mut generator);
        let mut out = std::collections::BTreeMap::new();
        let mut root = serde_json::to_value(schema).unwrap_or_default();
        if let Some(obj) = root.as_object_mut() {
            obj.insert(
                "$defs".to_owned(),
                serde_json::Value::Object(generator.definitions().clone()),
            );
        }
        let mut active_refs = std::collections::BTreeSet::new();
        collect_schema_field_minors(&root, &root, "", &mut active_refs, &mut out);
        out
    }
}

fn parse_protocol_version(raw: &str) -> Option<ProtocolVersion> {
    let (major, minor) = raw.split_once('.')?;
    Some(ProtocolVersion {
        major: major.parse::<u16>().ok()?,
        minor: minor.parse::<u16>().ok()?,
    })
}

fn resolve_schema_ref<'a>(
    root: &'a serde_json::Value,
    reference: &str,
) -> Option<&'a serde_json::Value> {
    let pointer = reference.strip_prefix('#')?;
    root.pointer(pointer)
}

fn collect_schema_field_minors(
    root: &serde_json::Value,
    schema: &serde_json::Value,
    prefix: &str,
    active_refs: &mut std::collections::BTreeSet<String>,
    out: &mut std::collections::BTreeMap<String, ProtocolVersion>,
) {
    let Some(obj) = schema.as_object() else {
        return;
    };
    if let Some(reference) = obj.get("$ref").and_then(serde_json::Value::as_str)
        && active_refs.insert(reference.to_owned())
    {
        if let Some(target) = resolve_schema_ref(root, reference) {
            collect_schema_field_minors(root, target, prefix, active_refs, out);
        }
        active_refs.remove(reference);
    }
    if let Some(props) = obj.get("properties").and_then(serde_json::Value::as_object) {
        for (name, prop) in props {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}.{name}")
            };
            if let Some(raw) = prop.get("arrived_in").and_then(serde_json::Value::as_str)
                && let Some(version) = parse_protocol_version(raw)
            {
                out.entry(path.clone())
                    .and_modify(|existing| {
                        if version > *existing {
                            *existing = version;
                        }
                    })
                    .or_insert(version);
            }
            collect_schema_field_minors(root, prop, &path, active_refs, out);
        }
    }
    for combiner in ["allOf", "anyOf", "oneOf"] {
        if let Some(subschemas) = obj.get(combiner).and_then(serde_json::Value::as_array) {
            for sub in subschemas {
                collect_schema_field_minors(root, sub, prefix, active_refs, out);
            }
        }
    }
    if let Some(items) = obj.get("items") {
        let item_prefix = if prefix.is_empty() {
            "*".to_owned()
        } else {
            format!("{prefix}.*")
        };
        collect_schema_field_minors(root, items, &item_prefix, active_refs, out);
    }
}

/// The stream of values a sequence's call takes from the Client (ADR
/// 0024): the Client sends them in notifications, never more than the
/// credits the engine granted the call, and a command line reads them from
/// stdin, one per line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamInput {
    /// The notification that carries a batch of the values, such as
    /// `$/seeds`.
    pub notification: &'static str,
    /// The field of its params that lists them.
    pub field: &'static str,
}

/// The read that bounds a sequence of what a Run committed (ADR 0099). Such
/// a sequence follows a live Run, so a surface that reads it to an end,
/// such as a command without `--follow`, first asks the read for the last
/// item committed, then reads the sequence through it.
#[derive(Clone, Copy)]
pub struct Bound {
    /// The read that answers the last item committed.
    pub read: &'static Operation,
    /// The read's params that ask for it alone, from the sequence's own.
    pub params: fn(&serde_json::Value) -> serde_json::Value,
    /// The field of the read's answer that names the last item committed,
    /// and the sequence's param that takes it.
    pub through: &'static str,
}

/// How an event travels when a subscriber reads slower than the engine
/// produces (ADR 0024).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventClass {
    /// Never dropped: while a subscription's queue is full, its producer
    /// waits (axis changes, "Needs you" items).
    Lossless,
    /// Coalesced: a newer event of the same kind and scope replaces an
    /// unsent one, which the one sent counts as `dropped` (progress, logs).
    Telemetry,
}

impl EventClass {
    /// Its `snake_case` name.
    fn as_str(self) -> &'static str {
        match self {
            Self::Lossless => "lossless",
            Self::Telemetry => "telemetry",
        }
    }
}

/// An event the engine sends.
pub struct Event {
    /// Its `snake_case` name, dotted by namespace.
    pub name: &'static str,
    /// What it reports.
    pub description: &'static str,
    /// How it travels to a slow subscriber.
    pub class: EventClass,
    /// The type of its payload.
    pub payload: SchemaOf,
    /// Its semver status.
    pub stability: Stability,
    /// Its deprecation, if any.
    pub deprecated: Option<Deprecation>,
    /// The version that added it.
    pub arrived_in: ProtocolVersion,
}

/// A request the engine sends to a handler of the program over the
/// Connection that serves it, whose reply is the handler's answer (ADRs 0024
/// and 0069): the program's own code, never a Plugin.
pub struct HandlerRequest {
    /// `<namespace>.<member>` in `snake_case` words (ADR 0099).
    pub name: &'static str,
    /// What the handler is asked to do.
    pub description: &'static str,
    /// The type of its params.
    pub params: SchemaOf,
    /// The type of the handler's answer.
    pub result: SchemaOf,
    /// Its semver status.
    pub stability: Stability,
    /// Its deprecation, if any.
    pub deprecated: Option<Deprecation>,
    /// The version that added it.
    pub arrived_in: ProtocolVersion,
}

/// The seven groups of Error codes, named for their remedy (ADR 0079).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorGroup {
    /// The program is wrong.
    Program,
    /// A policy, a Limit, a lock or a person refused.
    Refused,
    /// The page or site never reached the state the call needed.
    Page,
    /// The Model provider's answer was unusable.
    Model,
    /// The deadline passed.
    DeadlineExceeded,
    /// Something Goodfetch depends on is unreachable or gone.
    Unavailable,
    /// A bug in Goodfetch.
    Internal,
}

impl ErrorGroup {
    /// Every group, in the order ADR 0079 lists them.
    pub const ALL: [Self; 7] = [
        Self::Program,
        Self::Refused,
        Self::Page,
        Self::Model,
        Self::DeadlineExceeded,
        Self::Unavailable,
        Self::Internal,
    ];

    /// Its `snake_case` name.
    pub fn as_str(self) -> &'static str {
        crate::wire_name::of(&self)
    }

    /// Its JSON-RPC numeric class, in the range JSON-RPC 2.0 leaves to
    /// servers (ADRs 0038 and 0079).
    pub fn json_rpc_class(self) -> i32 {
        match self {
            Self::Program => -32001,
            Self::Refused => -32002,
            Self::Page => -32003,
            Self::Model => -32004,
            Self::DeadlineExceeded => -32005,
            Self::Unavailable => -32006,
            Self::Internal => -32007,
        }
    }

    /// Its row of ADR 0069's exit-code table: the exit code of a CLI command
    /// that fails with one of its codes that has no row of its own.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Internal => 1,
            Self::Program => 3,
            Self::Refused => 4,
            Self::Page => 5,
            Self::Model => 6,
            Self::DeadlineExceeded => 7,
            Self::Unavailable => 8,
        }
    }

    /// What it means, for the generated error classes' docs.
    pub fn description(self) -> &'static str {
        match self {
            Self::Program => {
                "The program is wrong: its call, its settings or its own handler code. Fix the program."
            }
            Self::Refused => {
                "A policy, a Limit, a lock or a person refused. Change a setting, raise the Limit or ask the operator."
            }
            Self::Page => {
                "The page or site never reached the state the call needed. Read the Run trace; change the step, the wait or the Access mode."
            }
            Self::Model => {
                "The Model provider's answer was unusable. Change the model or the strategy."
            }
            Self::DeadlineExceeded => "The deadline passed. Raise it, or wait for the right thing.",
            Self::Unavailable => {
                "Something Goodfetch depends on is unreachable or gone. Retry, or fix the setup."
            }
            Self::Internal => "A bug in Goodfetch. Report it.",
        }
    }
}

/// An Error code (ADR 0038).
pub struct ErrorCodeDefinition {
    /// The code's `snake_case` string.
    pub name: &'static str,
    /// What went wrong.
    pub description: &'static str,
    /// Its group, whose numeric class the wire carries.
    pub group: ErrorGroup,
    /// Whether the same call may succeed when made again.
    pub retryable: bool,
    /// Its own row of ADR 0069's exit-code table, the exit code of a CLI
    /// command that fails with it; `None` takes its group's.
    pub exit_code: Option<u8>,
    /// The version that added it.
    pub arrived_in: ProtocolVersion,
}

/// One request the engine sends to an implementation of a Plugin kind.
pub struct PluginMethod {
    /// Its `snake_case` name.
    pub name: &'static str,
    /// What the implementation does.
    pub description: &'static str,
    /// The type of its params.
    pub params: SchemaOf,
    /// The type of its result.
    pub result: SchemaOf,
}

/// A Plugin kind (ADRs 0033 and 0104), whose SDK handlers get generated
/// `connect()` options, handler types and Rust call types.
pub struct PluginKind {
    /// Its `snake_case` name.
    pub name: &'static str,
    /// What its implementations do.
    pub description: &'static str,
    /// The requests the engine sends to an implementation.
    pub methods: &'static [PluginMethod],
    /// The one setting that chooses its implementation by name, when one
    /// alone does, as `proxy.provider` chooses a Proxy provider: a
    /// Connection's only SDK handler of the kind becomes that setting's
    /// value there, with the origin `registered` (ADR 0104). None for a
    /// kind another setting or a reference names, such as a Model provider.
    pub chosen_by: Option<&'static Setting>,
    /// Optional `snake_case` option name on `connect()` (such as
    /// `browser_backends` or `proxy_providers`); when `None`, codegen derives
    /// `<name>s` automatically.
    pub sdk_option: Option<&'static str>,
    /// Optional `snake_case` builder method name on Rust `ConnectOptions`
    /// (such as `browser_backend` or `extractor`); when `None`, codegen uses
    /// `name`.
    pub sdk_builder: Option<&'static str>,
    /// Optional `snake_case` stream method name on Rust connections (such as
    /// `secret_provider_requests` so it never collides with `secret_requests`);
    /// when `None`, codegen derives `<name>_requests`.
    pub sdk_stream: Option<&'static str>,
    /// The `<kind>_handler_failed` Error code raised when an SDK handler of
    /// this kind fails with a non-`GoodfetchError` (ADR 0104).
    pub handler_failed: Option<&'static ErrorCodeDefinition>,
    /// The unreachable Error code raised when an SDK handler call of this kind
    /// is dropped unanswered or has no registered handler (ADR 0104).
    pub unavailable: Option<&'static ErrorCodeDefinition>,
    /// Its semver status.
    pub stability: Stability,
    /// The version that added it.
    pub arrived_in: ProtocolVersion,
}

/// The kind of OpenTelemetry instrument a metric is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Instrument {
    /// A sum that only grows.
    Counter,
    /// A sum that grows and shrinks.
    UpDownCounter,
    /// A distribution of measurements.
    Histogram,
    /// A value sampled when read.
    Gauge,
}

impl Instrument {
    /// Its `snake_case` name.
    fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::UpDownCounter => "up_down_counter",
            Self::Histogram => "histogram",
            Self::Gauge => "gauge",
        }
    }
}

/// A metric, whose name is a versioned contract (ADR 0050).
pub struct Metric {
    /// Its OpenTelemetry name under `goodfetch.`.
    pub name: &'static str,
    /// What it measures.
    pub description: &'static str,
    /// Its instrument.
    pub instrument: Instrument,
    /// Its UCUM unit, such as `s` or `{request}`.
    pub unit: &'static str,
    /// Its labels (OpenTelemetry's attributes), each with the bounded set
    /// of values it takes (ADR 0050).
    pub labels: &'static [MetricLabel],
    /// Its semver status.
    pub stability: Stability,
    /// The version that added it.
    pub arrived_in: ProtocolVersion,
}

/// Where a [`MetricLabel`]'s bounded set of values comes from.
#[derive(Clone, Copy)]
pub enum LabelValues {
    /// A fixed list derived from a wire enum or constant list.
    Static(fn() -> Vec<&'static str>),
    /// Every [`SharedTypeValue`] registered across all Products for this
    /// [`SharedType`].
    SharedType(SharedType),
}

/// A label of a metric and every value it takes: a bounded set, never a
/// URL, a domain or a Run ID (ADR 0050).
pub struct MetricLabel {
    /// Its `snake_case` name, the key a recorded value is put under.
    pub name: &'static str,
    /// Every value it takes, derived from the wire enum or [`SharedType`]
    /// it labels, so a value the engine records is always declared.
    pub values: LabelValues,
}

/// A Setting (ADR 0028), named by its key, which ADR 0087 refuses on a
/// Product that lacks it: the kind of its values, its built-in default and
/// who may set it, from which the settings schema is generated (ADR 0083).
pub struct Setting {
    /// Its key, a dotted `snake_case` path with its area first, such as
    /// `crawl.max_pages` (ADR 0083).
    pub name: &'static str,
    /// What the setting shapes.
    pub description: &'static str,
    /// The kind of its values.
    pub kind: ValueKind,
    /// Its built-in default, the lowest layer; `null` when it has none.
    pub default: fn() -> serde_json::Value,
    /// Whether `null` clears it (ADR 0083's three states).
    pub clearable: bool,
    /// Which layers may set it, and how.
    pub authority: Authority,
    /// The values that weaken a guarantee class or switch off a costly
    /// control, which the results it touches are marked with (ADR 0028);
    /// `None` when no value does.
    pub weakens: Option<fn(&serde_json::Value) -> bool>,
    /// Whether it is fixed for a Run's life (ADRs 0102 and 0120): a start
    /// under the Run's ID that changes it is refused, since what the Run
    /// already did under the first value would no longer hold.
    pub fixed_for_run: bool,
    /// The feature a value away from its default asks for while no product
    /// code reads the setting, as `capability_unavailable` names it in
    /// `kind` (ADR 0083: "A value that cannot take effect where it is set
    /// is refused when the scope opens, never ignored, clamped or
    /// dropped"); `None` once its reader is built, in the change that
    /// builds it.
    pub unbuilt: Option<&'static str>,
    /// Its deprecation, if any: its `replacement` is another setting's key.
    /// A program that sets it is warned once per process through its SDK's
    /// host channel, and the release notes list it (ADR 0099).
    pub deprecated: Option<Deprecation>,
    /// The version that added it.
    pub arrived_in: ProtocolVersion,
}

/// A setting whose value yields to another setting's: where `to` holds a
/// value `to_values` matches, a value of `key` that `when` matches, set at
/// any layer but the built-in default, does not take effect, and
/// `config explain` names `to`, its value and its layer in the setting's
/// `yields_to` (#2418).
pub struct Yielding {
    /// The setting that yields.
    pub key: &'static Setting,
    /// The values of `key` that yield.
    pub when: fn(&serde_json::Value) -> bool,
    /// The setting it yields to.
    pub to: &'static Setting,
    /// The values of `to` it yields to.
    pub to_values: fn(&serde_json::Value) -> bool,
    /// The setting whose value, set at a layer closer than `to`'s, keeps
    /// `key` from yielding; `None` when none does.
    pub unless: Option<Overruling>,
    /// Why it yields, as `config explain` says it after `to`.
    pub reason: &'static str,
}

/// What keeps a [`Yielding`] from taking effect: a value of `by` that
/// `when` matches, set at a layer closer than the one it would yield to,
/// as a `stealth.fingerprint_method` that makes a Session `stealth` over
/// the `browser.access_mode` its items would yield to (spec #599).
pub struct Overruling {
    /// The setting that overrules.
    pub by: &'static Setting,
    /// The values of `by` that overrule.
    pub when: fn(&serde_json::Value) -> bool,
}

/// A Hook stage: a fixed stage of a request, a navigation, a page, a Record
/// or a run's lifecycle where Hooks run (ADR 0033).
pub struct HookStage {
    /// Its `snake_case` name.
    pub name: &'static str,
    /// The stage the Hooks run at.
    pub description: &'static str,
    /// The version that added it.
    pub arrived_in: ProtocolVersion,
}

/// A type both Products share, to which each may add values (ADR 0095).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedType {
    /// What Usage counts.
    UsageKind,
    /// What a Limit applies to.
    LimitScope,
    /// What a Notification reports.
    NotificationEvent,
    /// Why a site refused a page (ADR 0035).
    BlockCause,
    /// What an Audit log entry records (ADR 0016).
    AuditKind,
    /// What a Run report's warning says (ADR 0102).
    RunWarningCode,
    /// Why a Run is not `complete` (ADRs 0029 and 0102).
    CompletenessReasonCode,
    /// What waits for a person in "Needs you" (ADR 0031).
    NeedsYouKind,
    /// The tool set an MCP server offers, chosen by `--profile` or
    /// `mcp.profile`; a Collie profile offers the same tools in both
    /// Products' servers (ADR 0095).
    McpProfile,
    /// What a folder the Resource governor samples holds, the `holds` label of
    /// the storage metrics (ADR 0122).
    SampledFolder,
    /// What kind of handler `edge_handlers_unsupported` refused (ADR 0049).
    EdgeHandlerKind,
}

impl SharedType {
    /// Its `snake_case` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UsageKind => "usage_kind",
            Self::LimitScope => "limit_scope",
            Self::NotificationEvent => "notification_event",
            Self::BlockCause => "block_cause",
            Self::AuditKind => "audit_kind",
            Self::RunWarningCode => "run_warning_code",
            Self::CompletenessReasonCode => "completeness_reason_code",
            Self::NeedsYouKind => "needs_you_kind",
            Self::McpProfile => "mcp_profile",
            Self::SampledFolder => "sampled_folder",
            Self::EdgeHandlerKind => "edge_handler_kind",
        }
    }
}

/// A value of a type both Products share, such as a Usage kind.
pub struct SharedTypeValue {
    /// The type it is a value of.
    pub shared_type: SharedType,
    /// The value's `snake_case` name.
    pub name: &'static str,
    /// What it means.
    pub description: &'static str,
    /// The version that added it.
    pub arrived_in: ProtocolVersion,
}

/// What a kind of Run adds to what an entry answers or carries for every
/// Run, such as a crawl's parts of `run.progress` (ADR 0102): on the wire
/// beside every Run's, which a reader of the entry's own type keeps as it
/// got them. The catalog lists it so that its Product's SDKs type it.
pub struct KindPart {
    /// The `module_path!()` of the module that defines it, which gives its
    /// Product (ADR 0099).
    pub defined_in: &'static str,
    /// The entry it adds to: the operation whose result, and the event
    /// whose payload, it extends.
    pub entry: &'static str,
    /// The kind of Run that adds it, such as `crawl`.
    pub kind: &'static str,
    /// What it adds.
    pub description: &'static str,
    /// The type of the entry's value for that kind: every Run's parts with
    /// the kind's own.
    pub value: SchemaOf,
    /// The version that added it.
    pub arrived_in: ProtocolVersion,
}

/// Every entry one module defines.
pub struct Entries {
    /// The `module_path!()` of the module, which gives each entry's Product
    /// (ADR 0099).
    pub defined_in: &'static str,
    /// Its operations.
    pub operations: &'static [Operation],
    /// Its events.
    pub events: &'static [Event],
    /// The requests the engine sends to the program's handlers.
    pub handler_requests: &'static [HandlerRequest],
    /// Its Error codes.
    pub error_codes: &'static [ErrorCodeDefinition],
    /// Its Plugin kinds.
    pub plugin_kinds: &'static [PluginKind],
    /// Its metrics.
    pub metrics: &'static [Metric],
    /// Its Settings.
    pub settings: &'static [Setting],
    /// Its Hook stages.
    pub hook_stages: &'static [HookStage],
    /// The values it adds to types both Products share.
    pub shared_type_values: &'static [SharedTypeValue],
}

/// The form a Client's user writes names in (ADR 0099), which the engine
/// renders the names and targets of its messages in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Form {
    /// The TypeScript SDK, and Code mode.
    Typescript,
    /// The Python SDK.
    Python,
    /// A Rust program.
    Rust,
    /// The CLI.
    Cli,
    /// The MCP server and the Framework adapters.
    Tool,
    /// The catalog's own names: Integrations and the HTTP
    /// listener.
    Catalog,
}

impl Form {
    /// Every value, in declaration order.
    pub const ALL: [Self; 6] = [
        Self::Typescript,
        Self::Python,
        Self::Rust,
        Self::Cli,
        Self::Tool,
        Self::Catalog,
    ];

    /// Its name on the wire.
    pub fn as_str(self) -> &'static str {
        crate::wire_name::of(&self)
    }
}

#[cfg(test)]
mod tests;
