//! The handles a program holds (ADR 0099), read from each operation's kind,
//! its namespace and its handle ID, for every language's generator: which
//! operations are a handle's members and in which form, which parameters
//! are positional, which values a handle builds without a call and which
//! sub-objects it holds. Nothing here is per entry: a rule the catalog
//! breaks fails `xtask codegen` with the entry named.
//!
//! - A handle's ID is the required parameter `<namespace>_id`, or the one
//!   named as the namespace whose type is the value itself (a locator).
//!   An operation of the namespace that takes no such parameter is no
//!   member: it is how a program gets the value (`run.start`).
//! - A round trip, a query and a waiter are members; a query declares no
//!   `timeout`, and a waiter's name starts with `wait_for`. A round trip
//!   named `new_<value>` opens that value, whose ID its result carries, and
//!   a handle's own `close` that takes no required parameter closes it. An
//!   event named `on` of a namespace in [`LISTENERS`] or
//!   [`PUBLISHED_LISTENERS`], whose one required parameter is the event
//!   listened to, is the handle's listener (ADR 0081): each value of that
//!   parameter names the event `<namespace>.<value>`, whose payload the
//!   listener gets, or the handle it names when it is what an opener of
//!   another handle answers. A published event's payload names its handle
//!   by the handle's ID. A sequence and another event get their forms
//!   with their own tickets (issue 1233), as does an opener, which opens its
//!   own namespace's value.
//! - A read answers a value of the answer that opened its handle, which
//!   the handle holds, so it sends nothing (issue 2798): it takes nothing
//!   but the handle's ID, its result's one property is required, and the
//!   type each opener of its namespace answers holds that property with the
//!   same type. A handle with reads is built only by its opener, never by
//!   another handle or a listener. Reads that events update come with
//!   their own ticket.
//! - A prefix has one meaning: `new_` starts a round trip or an opener,
//!   `wait_for` a waiter and every waiter, `is_` a query or a read, `on` an
//!   event or a sequence, and `get_by_` no operation, since it builds
//!   without I/O.
//! - Required parameters are positional in the catalog's order, but a
//!   boolean, which is named like every optional one. An optional
//!   parameter marked `catalog_only` is the catalog operation's alone: no
//!   member takes it, so a program never passes it, as `run.checkpoint()`
//!   takes no path on the engine's machine (ADR 0102); a required one so
//!   marked is refused.
//! - A handle whose ID is a value that holds another handle's ID is built
//!   by that handle, without a call, from the value's other fields.
//! - A handle every answer that builds it requires the ID of one other
//!   handle in, an opener's result or a listener's event's payload, holds
//!   that handle and answers it without a call, by a member named after its
//!   namespace: a page's `session()`. An answer that builds it without that
//!   ID is refused. The held handle's own opener or listener builds it with
//!   itself; another handle's opener keeps each one its answers name,
//!   reached rather than opened, the first answer building it and every
//!   later one sharing it, as the Run keeps its default Session (ADRs 0078,
//!   0092). A listener of another handle that builds it is refused.
//! - `<handle>.<name>.<member>` is a member of the handle's sub-object
//!   `<name>`, which takes the handle's ID.
//! - A result property marked `typed_by` a parameter holds the values of
//!   the fields that parameter declares (ADR 0147), so a member types it
//!   from the fields its caller passes. The parameter is a required one of
//!   the operation, and a result marks one property at most.
//! - A round trip, a query or a waiter whose result has exactly one
//!   property answers that property's value, so `page.goto` answers the
//!   document's response rather than a wrapper of it (issue 2517); an
//!   optional property answers the language's none when it is absent. The
//!   operation's own function, the wire and the result type are unchanged.
//!   One whose answer is a `PageResponse`, its result or that property,
//!   answers the language's hand-written `Response` in its place, which
//!   holds the page that reads its body (ADR 0085).
//! - An optional parameter marked `deprecation`, or a value of a
//!   parameter's choice of strings marked so, is a deprecated form of a
//!   member that is not deprecated itself: a language with overloads gives
//!   each its own overload carrying the deprecation, so a type checker
//!   reports a call that uses it and no other (ADR 0099), and ends with one
//!   that takes every form, so a call whose value only its type gives, a
//!   union or an optional one, still resolves. A required
//!   parameter, which every call passes, or every value of a choice, which
//!   leaves no call free of it, is refused.
//!
//! Size: one concern, the rules that read the catalog's operations into
//! the handles every generator writes, each refusal naming its entry; the
//! reads' rules and the held handles' each live in a module of their own.

mod holdings;
mod reads;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value};

pub(super) use self::reads::{Read, Reads};
use super::layer::{Deprecation, Event, Kind, Layer, Operation, Stability};
use super::naming;

/// The namespaces whose handles the generators write so far; each other
/// one joins with the ticket that builds its value.
pub(super) const HANDLES: [&str; 6] = [
    "run",
    "session",
    "page",
    "locator",
    "schedule",
    "cdp_session",
];

/// The namespaces whose values the Connection holds rather than a Run, such
/// as a Schedule (spec 589): Rust's handle reaches its engine through the
/// Connection alone.
pub(super) const CONNECTION_SCOPED: [&str; 1] = ["schedule"];

/// The namespaces whose `on` the generators write as a listener (ADR 0081),
/// which gets its events on its own call.
pub(super) const LISTENERS: [&str; 1] = ["page"];

/// The namespaces whose `on` the generators write as a listener whose
/// events the engine publishes on its event stream (ADR 0081), which the
/// Connection's own Subscription reads; the call only arms it.
pub(super) const PUBLISHED_LISTENERS: [&str; 1] = ["session"];

/// The namespaces whose `on` listens to an open string-named event (such as
/// a raw CDP event on `CDPSession`, ADR 0085), carrying one catalog event on
/// its call whose raw JSON `params` field reaches callers directly.
pub(super) const OPEN_LISTENERS: [&str; 1] = ["cdp_session"];

/// The parameter that names a handle in its operations' params.
pub(super) struct HandleId {
    /// The parameter, such as `page_id`.
    pub(super) param: String,
    /// Its type in the bundle, such as `PageId`.
    pub(super) type_name: String,
    /// Whether the type is the handle's own value rather than an ID the
    /// engine or the program gave it.
    pub(super) value: bool,
}

/// A member's or a builder's parameters but the handle's ID, as a caller
/// passes them.
#[derive(Default)]
pub(super) struct Parameters {
    /// The required ones that are no boolean, in the catalog's order.
    pub(super) positional: Vec<String>,
    /// Optional parameters marked `positional: true` (ADR 0099's `(method, params?)`
    /// pair on `CDPSession.send`), positional in TypeScript and Python and a
    /// builder method in Rust.
    pub(super) optional_positional: Vec<String>,
    /// The required booleans, which are named.
    pub(super) named: Vec<String>,
    /// The optional ones, which are named.
    pub(super) optional: Vec<String>,
}

/// The form a member takes.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Form {
    RoundTrip,
    Query,
    Waiter,
    /// A round trip that opens a value of this namespace, whose ID its
    /// result carries as `<namespace>_id`.
    Opens(String),
    /// The handle's own `close` (ADR 0078): idempotent, it answers nothing,
    /// and every other call on the value then fails with `closed`.
    Closes,
}

/// A handle's `on`, which registers a listener for one of its events (ADR
/// 0081): its call stays in flight and gets them.
pub(super) struct Listener<'a> {
    pub(super) operation: &'a Operation,
    /// The parameter that names the event listened to, such as `event`.
    pub(super) param: String,
    /// Its type in the bundle, such as `PageEventName`.
    pub(super) event_type: String,
    /// The events it listens to, in the order its parameter's type lists them.
    pub(super) events: Vec<Listened>,
}

/// A handle's `on` for an open string-named event (such as raw CDP events on
/// `CDPSession`, ADR 0085): its one required parameter beside the handle's ID
/// is a free string, and its call carries one catalog event whose `params`
/// JSON field reaches callers directly.
pub(super) struct OpenListener<'a> {
    pub(super) operation: &'a Operation,
    /// The parameter that names the event listened to, such as `event`.
    pub(super) param: String,
    /// The catalog event carried on the call, such as `cdp_session.event`.
    pub(super) event: &'a Event,
    /// The payload property unwrapped for callers (`params`).
    pub(super) unwrap_field: String,
}

/// An event a [`Listener`] gets.
pub(super) struct Listened {
    /// The value its call's parameter names it by, such as `page_error`.
    pub(super) wire: String,
    /// Its payload's type in the bundle, such as `WebError`.
    pub(super) payload: String,
    /// Its description in the catalog.
    pub(super) description: String,
    /// The namespace of the handle its listener gets in place of its
    /// payload, which is what an opener of that handle answers, such as
    /// `page` for `session.page`'s `PageOpened`.
    pub(super) builds: Option<&'static str>,
    /// Whether the handle it builds holds the listening handle, which it
    /// is built with, as a Session's page is.
    pub(super) holds: bool,
    /// The value its listener gets in place of its payload when the call
    /// also carries that value's own events, such as the WebSocket a page's
    /// `web_socket` opens.
    pub(super) opens: Option<Opens>,
    /// Its semver status in the catalog, which its marker warns of.
    pub(super) stability: Stability,
    /// Its deprecation in the catalog, which its marker warns of.
    pub(super) deprecated: Option<Deprecation>,
}

/// A value an event of a [`Listener`] opens (ADR 0081): the catalog's
/// events named `<event>.<name>`, such as `web_socket.frame_received` for a
/// page's `web_socket`, are that value's own, which the listener's call also
/// carries, and each names the value by `<event>_id`, as the opening
/// payload does.
pub(super) struct Opens {
    /// The namespace of its own events, the opening event's name, such as
    /// `web_socket`.
    pub(super) namespace: String,
    /// The property that names it in the opening payload and in each of its
    /// own events' payloads, `<namespace>_id`, such as `web_socket_id`.
    pub(super) id: String,
    /// What it holds of the opening payload: each property but the
    /// listening handle's ID, with its description, in the payload's order.
    pub(super) fields: Vec<(String, String)>,
    /// Its own events, in the catalog's order, which its own `on` takes.
    pub(super) events: Vec<Listened>,
}

impl Listener<'_> {
    /// Whether one of its events opens a value whose own events its call
    /// also carries.
    pub(super) fn opens(&self) -> bool {
        self.events.iter().any(|listened| listened.opens.is_some())
    }
}

impl Listened {
    /// Its name as `form`'s program listens to it, by the rule the engine
    /// names it by in its messages (ADR 0099): Playwright's in TypeScript
    /// and Python, its words joined in lowercase, such as `pageerror` (ADR
    /// 0081).
    pub(super) fn spelled(&self, form: goodfetch_protocol::connection::Form) -> String {
        naming::event(form, &self.wire, &self.payload)
    }
}

/// The schema keyword that marks a result property typed by a parameter.
const TYPED_BY: &str = "typed_by";

/// The schema keyword that marks an optional parameter the catalog's
/// operation takes and no handle's member does, such as `run.checkpoint`'s
/// `location`, a path on the engine's machine (ADR 0102).
const CATALOG_ONLY: &str = "catalog_only";

/// The schema keyword that marks a positional string parameter as also
/// accepting a `SecretPlaceholder`, naming the optional `catalog_only` field
/// carrying the placeholder name on the wire (ADR 0092).
const SECRET_FIELD: &str = "secret_field";

/// The schema keyword that marks an optional parameter as positional in
/// TypeScript and Python (ADR 0099's `(method, params?)` on `CDPSession.send`),
/// staying a builder method in Rust.
const POSITIONAL: &str = "positional";

/// The schema keyword that marks an unconstrained JSON schema as carrying a
/// `JSONValue` across the wire (ADR 0085).
pub(super) const JSON_VALUE: &str = "json_value";

/// The schema keyword that names the Duration setting a call's own
/// `timeout` sets for that call alone (ADR 0080).
const SETTING: &str = "setting";

/// A result property whose names and types follow the fields a parameter
/// declares (ADR 0147).
pub(super) struct TypedBy {
    /// The positional parameter that declares the fields, such as `fields`.
    pub(super) param: String,
    /// The result's property that holds their values, such as `values`.
    pub(super) property: String,
}

/// The one property of a member's result, which the member answers in
/// place of the result.
pub(super) struct Unwrapped {
    /// The property, as the wire names it, such as `response`.
    pub(super) property: String,
    /// Whether the result always carries it; an optional one answers the
    /// language's none when it is absent.
    pub(super) required: bool,
}

/// The schema keyword that marks a deprecated parameter, or a deprecated
/// value of a choice of strings, with its deprecation (ADR 0099).
pub(super) const DEPRECATION: &str = "deprecation";

/// A deprecated form of a member's call (ADR 0099): passing an optional
/// parameter, or one value of a parameter's choice of strings.
pub(super) struct DeprecatedForm {
    /// The parameter, as the wire names it.
    pub(super) param: String,
    /// The value of its choice that is deprecated; none when passing the
    /// parameter at all is.
    pub(super) value: Option<String>,
    pub(super) deprecation: Deprecation,
}

impl DeprecatedForm {
    /// Whether this form is the deprecated value `value` of the parameter
    /// `param`.
    pub(super) fn is_value(&self, param: &str, value: &str) -> bool {
        self.param == param && self.value.as_deref() == Some(value)
    }
}

/// An operation as a member of a handle or of one of its sub-objects.
pub(super) struct Member<'a> {
    pub(super) operation: &'a Operation,
    /// Its `snake_case` name on the handle, such as `wait_for_url`.
    pub(super) name: &'a str,
    pub(super) form: Form,
    pub(super) parameters: Parameters,
    /// The result property its declared fields type, if any.
    pub(super) typed_by: Option<TypedBy>,
    /// The Duration setting its own `timeout` sets for the call alone, such
    /// as `timeout.wait`; none when it takes no `timeout`.
    pub(super) timeout_setting: Option<String>,
    /// The one property of its result, which it answers in place of the
    /// result; none when the result has no property or several.
    pub(super) unwrapped: Option<Unwrapped>,
    /// The hand-written class that wraps what this member answers, if any
    /// (`Response`, `Checkpoint` or `RunTrace`).
    pub(super) wrapped: Option<Wrapped>,
    /// Its deprecated forms, each an overload of its own; none when the
    /// member itself is deprecated, which marks every call.
    pub(super) deprecated_forms: Vec<DeprecatedForm>,
    /// For an opener whose value holds another handle, how it gets that
    /// handle.
    pub(super) holding: Option<Holding>,
    /// Positional string parameters marked `secret_field` -> the `catalog_only`
    /// optional field carrying the placeholder name on the wire (ADR 0092).
    pub(super) secret_params: BTreeMap<String, String>,
    /// Positional parameters whose schema references a value handle's type
    /// (`handle.id.value == true`, e.g. `Locator`), mapped to that handle's
    /// namespace so SDKs take the handle class rather than the wire type.
    pub(super) handle_params: BTreeMap<String, &'static str>,
    /// Optional parameters whose schema references `PauseUntil` (directly or
    /// alongside `null`) when composed locators are present, so SDKs accept a
    /// `Locator`, `UrlMatcher`, URL glob, regex, or wire `PauseUntil`
    /// (ADRs 0092 and 0099).
    pub(super) pause_until_params: BTreeSet<String>,
}

/// The handle a handle holds (ADRs 0078, 0092): every answer that builds
/// it names that handle by its ID, so it answers it without a call, by a
/// member named after its namespace, as a page answers its Session.
#[derive(Clone)]
pub(super) struct Holds {
    /// The namespace of the handle held, which names the member, such as
    /// `session`.
    pub(super) namespace: &'static str,
    /// The property of each building answer that names it, such as
    /// `session_id`.
    pub(super) id: String,
    /// The type of its ID in the bundle, such as `SessionId`.
    pub(super) type_name: String,
}

/// How a value an opener opens gets the handle it holds, which each
/// variant names.
#[derive(Clone)]
pub(super) enum Holding {
    /// The opener's own handle is the one held, as for a Session's
    /// `new_page`.
    Builder(Holds),
    /// The opener's handle keeps the held handle its answer names: the
    /// first answer naming it builds it, reached rather than opened, so
    /// dropping it closes nothing, and every later one shares it, as the
    /// Run's `new_page` keeps its default Session.
    Kept(Holds),
}

impl Holding {
    /// The handle held.
    pub(super) fn holds(&self) -> &Holds {
        match self {
            Self::Builder(holds) | Self::Kept(holds) => holds,
        }
    }
}

/// Which of a member's signatures a generator declares (ADR 0099): an
/// overload free of the deprecated forms leaves out a deprecated parameter
/// and narrows a choice to its current values; a deprecated form's overload
/// requires that parameter, narrowed to the deprecated value for one. The
/// last overload takes every form, as the implementation does.
#[derive(Clone, Copy)]
pub(super) enum Overload<'f> {
    /// The implementation, which takes every form.
    Every,
    /// The overload free of every deprecated form of the member.
    Current(&'f [DeprecatedForm]),
    /// The overload of one deprecated form, which takes the others too.
    Deprecated(&'f DeprecatedForm),
}

impl Overload<'_> {
    /// Whether the parameter `param` takes the value `value` of its choice.
    pub(super) fn takes(self, param: &str, value: &str) -> bool {
        match self {
            Self::Every => true,
            Self::Current(forms) => !forms.iter().any(|form| form.is_value(param, value)),
            Self::Deprecated(form) => {
                form.param != param || form.value.as_deref().is_none_or(|only| only == value)
            }
        }
    }

    /// Whether the parameter `param` is this overload's deprecated form,
    /// which a call passes to choose it.
    pub(super) fn chosen_by(self, param: &str) -> bool {
        matches!(self, Self::Deprecated(form) if form.param == param)
    }

    /// Whether this overload is the deprecated value of the parameter
    /// `param`, which it takes alone, without the language's none.
    pub(super) fn chosen_value_of(self, param: &str) -> bool {
        matches!(self, Self::Deprecated(form) if form.param == param && form.value.is_some())
    }

    /// Whether the parameter `param` is left out: passing it is a
    /// deprecated form, which the current overload never takes.
    pub(super) fn leaves_out(self, param: &str) -> bool {
        matches!(self, Self::Current(forms) if forms.iter().any(|form| form.param == param && form.value.is_none()))
    }
}

/// A value a handle builds without a call.
pub(super) struct Builder {
    /// The namespace of the value built, which names the method.
    pub(super) builds: String,
    /// The value's type in the bundle.
    pub(super) type_name: String,
    /// The value's description in the bundle.
    pub(super) description: String,
    pub(super) parameters: Parameters,
}

/// A sub-object of a handle: its name and its members.
pub(super) struct SubObject<'a> {
    pub(super) name: &'a str,
    pub(super) members: Vec<Member<'a>>,
}

impl SubObject<'_> {
    /// A sub-object is Experimental when every operation it groups is Experimental.
    pub(super) fn stability(&self) -> Stability {
        if !self.members.is_empty()
            && self
                .members
                .iter()
                .all(|member| member.operation.stability == Stability::Experimental)
        {
            Stability::Experimental
        } else {
            Stability::Stable
        }
    }
}

/// One namespace's handle.
pub(super) struct Handle<'a> {
    pub(super) namespace: &'static str,
    pub(super) id: HandleId,
    pub(super) members: Vec<Member<'a>>,
    pub(super) builders: Vec<Builder>,
    pub(super) sub_objects: Vec<SubObject<'a>>,
    /// Its `on`, when its namespace is one of [`LISTENERS`].
    pub(super) listener: Option<Listener<'a>>,
    /// Its `on`, when its namespace is one of [`PUBLISHED_LISTENERS`].
    pub(super) published_listener: Option<Listener<'a>>,
    /// Its `on`, when its namespace is one of [`OPEN_LISTENERS`].
    pub(super) open_listener: Option<OpenListener<'a>>,
    /// Its reads, when it has any: the handle is then built with the
    /// answer that opened it.
    pub(super) reads: Option<Reads<'a>>,
    /// The handle it holds, when every answer that builds it names one.
    pub(super) holds: Option<Holds>,
    /// The handles its openers keep, each built once from the answers that
    /// name it ([`Holding::Kept`]).
    pub(super) keeps: Vec<Holds>,
    /// `config.explain`, when this handle exposes `explainSettings` /
    /// `explain_settings` (currently `session`, when `ConfigExplainParams`
    /// accepts `session_id`; ADR 0083, issue #3082).
    pub(super) explains: Option<&'a Operation>,
}

impl<'a> Handle<'a> {
    /// Adds `member`, to the sub-object `sub_object` names when one does,
    /// which its first member opens.
    fn push(&mut self, sub_object: Option<&'a str>, member: Member<'a>) {
        let Some(sub_object) = sub_object else {
            self.members.push(member);
            return;
        };
        match self
            .sub_objects
            .iter_mut()
            .find(|held| held.name == sub_object)
        {
            Some(held) => held.members.push(member),
            None => self.sub_objects.push(SubObject {
                name: sub_object,
                members: vec![member],
            }),
        }
    }

    /// Adds `read`, of the answer of type `opened`, which its first read
    /// names.
    fn push_read(&mut self, opened: String, read: Read<'a>) {
        self.reads
            .get_or_insert_with(|| Reads {
                opened,
                members: Vec::new(),
            })
            .members
            .push(read);
    }

    /// The handle of `namespace`, named by `id`, before its members.
    fn of(namespace: &'static str, id: HandleId) -> Self {
        Self {
            namespace,
            id,
            members: Vec::new(),
            builders: Vec::new(),
            sub_objects: Vec::new(),
            listener: None,
            published_listener: None,
            open_listener: None,
            reads: None,
            holds: None,
            keeps: Vec::new(),
            explains: None,
        }
    }

    /// Its reads, none when it has no answer to read from.
    pub(super) fn reads(&self) -> &[Read<'_>] {
        self.reads
            .as_ref()
            .map_or(&[], |reads| reads.members.as_slice())
    }

    /// Whether a program closes the value: its catalog has a `close` in
    /// the closing form.
    pub(super) fn closes(&self) -> bool {
        self.members
            .iter()
            .any(|member| member.form == Form::Closes)
    }
}

fn names(schema: &Value, key: &str) -> Vec<String> {
    schema[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn referenced(property: &Value) -> Option<&str> {
    property["$ref"].as_str()?.strip_prefix("#/$defs/")
}

fn nullable_referenced(property: &Value) -> Option<&str> {
    if let Some(name) = referenced(property) {
        return Some(name);
    }
    let variants = property["anyOf"].as_array()?;
    let mut non_null = variants.iter().filter(|variant| variant["type"] != "null");
    let only = non_null.next()?;
    non_null
        .next()
        .is_none()
        .then_some(only)
        .and_then(referenced)
}

/// The parameter of `operation`'s params, `schema`, that names a handle of
/// `namespace`, if it takes one.
fn handle_id(namespace: &str, operation: &Operation, schema: &Value) -> Result<Option<HandleId>> {
    let required = names(schema, "required");
    let scalar = format!("{namespace}_id");
    let (param, value) = if required.contains(&scalar) {
        (scalar, false)
    } else if required.iter().any(|name| name == namespace) {
        (namespace.to_owned(), true)
    } else {
        return Ok(None);
    };
    let Some(type_name) = referenced(&schema["properties"][&param]) else {
        bail!(
            "operation `{}`: its handle ID `{param}` has a type of its own in the bundle, which the handle's class is typed by (ADR 0099)",
            operation.name
        );
    };
    Ok(Some(HandleId {
        type_name: type_name.to_owned(),
        param,
        value,
    }))
}

/// Fails when the last segment of `operation`'s name starts with a prefix
/// whose one meaning its kind does not have (ADR 0099).
fn check_prefix(operation: &Operation, name: &str) -> Result<()> {
    let starts = |prefix: &str| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('_'))
    };
    let kind = operation.kind;
    let broken = if starts("wait_for") != (kind == Kind::Waiter) {
        Some("`wait_for` starts the name of a waiter, and of nothing else")
    } else if starts("new") && !matches!(kind, Kind::RoundTrip | Kind::Opener) {
        Some("`new_` opens a value the caller closes, which a round trip or an opener does")
    } else if starts("is") && !matches!(kind, Kind::Query | Kind::Read) {
        Some("`is_` answers yes or no and never waits, which a query or a read does")
    } else if starts("on") && !matches!(kind, Kind::Event | Kind::Sequence) {
        Some("`on` observes side activity, which an event or a sequence does")
    } else if starts("get_by") {
        Some("`get_by_` builds a value without I/O, which no operation does")
    } else {
        None
    };
    match broken {
        Some(why) => bail!("operation `{}`: {why} (ADR 0099)", operation.name),
        None => Ok(()),
    }
}

/// The parameters of `owner`'s params, `schema`, but `id`, as a caller
/// passes them: an optional one marked [`CATALOG_ONLY`] is the catalog's
/// alone, which no handle's member takes; a required one so marked is
/// refused, since every call passes it.
fn parameters(owner: &str, schema: &Value, id: &str) -> Result<Parameters> {
    let required = names(schema, "required");
    let mut parameters = Parameters::default();
    for name in required.iter().filter(|name| *name != id) {
        if schema["properties"][name].get(CATALOG_ONLY).is_some() {
            bail!(
                "{owner}: its required parameter `{name}` is marked `{CATALOG_ONLY}`, which only an optional one can be (ADR 0102)"
            );
        }
        if schema["properties"][name].get(POSITIONAL) == Some(&Value::Bool(true)) {
            bail!(
                "{owner}: its required parameter `{name}` is marked `{POSITIONAL}`, which only an optional one can be (ADR 0099)"
            );
        }
        if schema["properties"][name]["type"] == "boolean" {
            parameters.named.push(name.clone());
        } else {
            parameters.positional.push(name.clone());
        }
    }
    for (name, property) in schema["properties"]
        .as_object()
        .into_iter()
        .flat_map(Map::iter)
        .filter(|(name, property)| {
            *name != id && !required.contains(name) && property.get(CATALOG_ONLY).is_none()
        })
    {
        if property.get(POSITIONAL) == Some(&Value::Bool(true)) {
            if property["type"] == "boolean" {
                bail!(
                    "{owner}: its boolean parameter `{name}` is marked `{POSITIONAL}`, which a boolean never is (ADR 0099)"
                );
            }
            parameters.optional_positional.push(name.clone());
        } else {
            parameters.optional.push(name.clone());
        }
    }
    if !parameters.optional_positional.is_empty() && !parameters.named.is_empty() {
        bail!(
            "{owner}: optional positional parameters cannot combine with required named booleans (ADR 0099)"
        );
    }
    Ok(parameters)
}

/// The property of `operation`'s result marked `typed_by` one of its
/// `parameters`, if it has one.
fn typed_by(
    layer: &Layer,
    operation: &Operation,
    form: &Form,
    parameters: &Parameters,
) -> Result<Option<TypedBy>> {
    let Some(result) = layer.definitions.get(&operation.result.0) else {
        return Ok(None);
    };
    let mut marked = result["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(property, schema)| Some((property, schema.get(TYPED_BY)?)));
    let Some((property, param)) = marked.next() else {
        return Ok(None);
    };
    if !matches!(form, Form::RoundTrip | Form::Query | Form::Waiter) {
        bail!(
            "operation `{}`: its result's `{property}` is `{TYPED_BY}`, which only a round trip, a query or a waiter answers: an opened or closed value answers no fields (ADR 0147)",
            operation.name
        );
    }
    if marked.next().is_some() {
        bail!(
            "operation `{}`: its result marks more than one property `{TYPED_BY}`, where a call declares one set of fields (ADR 0147)",
            operation.name
        );
    }
    let Some(param) = param
        .as_str()
        .filter(|param| parameters.positional.iter().any(|name| name == param))
    else {
        bail!(
            "operation `{}`: its result's `{property}` is `{TYPED_BY}` {param}, which names no required parameter of it, so no call declares its fields (ADR 0147)",
            operation.name
        );
    };
    Ok(Some(TypedBy {
        param: param.to_owned(),
        property: property.clone(),
    }))
}

/// The one property of `operation`'s result, which its member in `form`
/// answers in place of the result: a round trip's, a query's or a waiter's
/// whose result has exactly one property. A property `typed_by` the call's
/// fields is refused there, since its values' type is the member's own.
fn unwrapped(
    layer: &Layer,
    operation: &Operation,
    form: &Form,
    typed_by: Option<&TypedBy>,
) -> Result<Option<Unwrapped>> {
    if !matches!(form, Form::RoundTrip | Form::Query | Form::Waiter) {
        return Ok(None);
    }
    let Some(result) = layer.definitions.get(&operation.result.0) else {
        return Ok(None);
    };
    let Some(properties) = result["properties"].as_object() else {
        return Ok(None);
    };
    let mut only = properties.keys();
    let (Some(property), None) = (only.next(), only.next()) else {
        return Ok(None);
    };
    if let Some(typed) = typed_by {
        bail!(
            "operation `{}`: its result's one property `{}` is `{TYPED_BY}`, which a member answers in place of the result, so the fields' values need a result of two properties or more (ADR 0147)",
            operation.name,
            typed.property
        );
    }
    Ok(Some(Unwrapped {
        required: names(result, "required").contains(property),
        property: property.clone(),
    }))
}

/// The definition `property` takes: a reference, alone or beside `null`.
fn definition_of<'l>(layer: &'l Layer, property: &Value) -> Option<&'l Value> {
    layer.definitions.get(definition_name(property)?)
}

/// The name of the definition `property` takes: a reference, alone or
/// beside `null`.
fn definition_name(property: &Value) -> Option<&str> {
    let reference = match property["anyOf"].as_array() {
        Some(variants) => {
            let mut values = variants.iter().filter(|variant| variant["type"] != "null");
            let only = values.next()?;
            values.next().is_none().then_some(only)?
        }
        None => property,
    };
    referenced(reference)
}

/// A hand-written handle class that wraps an operation's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wrapped {
    /// A page's `Response` (ADR 0085).
    Response,
    /// A Run's `Checkpoint` with `saveAs` / `stream` (ADRs 0102 and 0116).
    Checkpoint,
    /// A Run's `RunTrace` with `saveAs` / `stream` (ADRs 0102 and 0116).
    RunTrace,
}

/// The type of a page's response, which a member answering it wraps.
pub(super) const PAGE_RESPONSE: &str = "PageResponse";
/// The type of a Run's Checkpoint, which a member answering it wraps.
pub(super) const RUN_CHECKPOINT: &str = "Checkpoint";
/// The type of a Run's trace copy, which a member answering it wraps.
pub(super) const RUN_TRACE: &str = "RunTrace";

/// What hand-written class `operation`'s member in `form` wraps its answer in,
/// if any.
fn wrapped_kind(
    layer: &Layer,
    operation: &Operation,
    form: &Form,
    unwrapped: Option<&Unwrapped>,
) -> Option<Wrapped> {
    if !matches!(form, Form::RoundTrip | Form::Query | Form::Waiter) {
        return None;
    }
    let name = match unwrapped {
        None => Some(operation.result.0.as_str()),
        Some(unwrapped) => layer
            .definitions
            .get(&operation.result.0)
            .and_then(|result| definition_name(&result["properties"][&unwrapped.property])),
    };
    match name {
        Some(PAGE_RESPONSE) => Some(Wrapped::Response),
        Some(RUN_CHECKPOINT) => Some(Wrapped::Checkpoint),
        Some(RUN_TRACE) => Some(Wrapped::RunTrace),
        _ => None,
    }
}

/// `schema`'s deprecation, if it marks one.
fn deprecation(operation: &Operation, schema: &Value) -> Result<Option<Deprecation>> {
    schema
        .get(DEPRECATION)
        .map(|marked| {
            serde_json::from_value(marked.clone()).with_context(|| {
                format!(
                    "operation `{}`: a `{DEPRECATION}` of its params is no deprecation (ADR 0099)",
                    operation.name
                )
            })
        })
        .transpose()
}

/// The deprecated forms of `operation`'s call, read from its params,
/// `schema`: each optional parameter marked `deprecation`, and each value
/// so marked of a parameter's choice of strings. None for a deprecated
/// operation, whose every call its own marker reports.
fn deprecated_forms(
    layer: &Layer,
    operation: &Operation,
    schema: &Value,
    parameters: &Parameters,
) -> Result<Vec<DeprecatedForm>> {
    if operation.deprecated.is_some() {
        return Ok(Vec::new());
    }
    let mut forms = Vec::new();
    let passed = parameters
        .positional
        .iter()
        .chain(&parameters.optional_positional)
        .chain(&parameters.named)
        .chain(&parameters.optional);
    for param in passed {
        let property = &schema["properties"][param];
        if let Some(deprecation) = deprecation(operation, property)? {
            if !parameters.optional.contains(param)
                && !parameters.optional_positional.contains(param)
            {
                bail!(
                    "operation `{}`: its required parameter `{param}` is deprecated, which every call passes; make it optional (ADR 0099)",
                    operation.name
                );
            }
            forms.push(DeprecatedForm {
                param: param.clone(),
                value: None,
                deprecation,
            });
        }
        let variants = definition_of(layer, property)
            .and_then(|definition| definition["oneOf"].as_array())
            .into_iter()
            .flatten();
        let mut current = false;
        for variant in variants {
            let deprecation = deprecation(operation, variant)?;
            match (variant["const"].as_str(), deprecation) {
                (Some(value), Some(deprecation)) => forms.push(DeprecatedForm {
                    param: param.clone(),
                    value: Some(value.to_owned()),
                    deprecation,
                }),
                (_, None) => current = true,
                (None, Some(_)) => bail!(
                    "operation `{}`: its parameter `{param}` takes a deprecated variant that is no string, which only a choice of strings marks (ADR 0099)",
                    operation.name
                ),
            }
        }
        let deprecated_values = forms
            .iter()
            .any(|form| form.param == *param && form.value.is_some());
        if deprecated_values && !current {
            bail!(
                "operation `{}`: every value of its parameter `{param}` is deprecated, which leaves no call free of it; deprecate the parameter (ADR 0099)",
                operation.name
            );
        }
    }
    Ok(forms)
}

/// The Duration setting `operation`'s own `timeout` sets, which its params
/// type, `schema`, names with `setting`; none when it takes no `timeout`.
fn timeout_setting(operation: &Operation, schema: &Value) -> Result<Option<String>> {
    let Some(timeout) = schema["properties"].get("timeout") else {
        return Ok(None);
    };
    let Some(setting) = timeout.get(SETTING).and_then(Value::as_str) else {
        bail!(
            "operation `{}`: its `timeout` names no `{SETTING}`, the Duration setting it sets for the call alone, which a refusal of `0` names (ADR 0080)",
            operation.name
        );
    };
    Ok(Some(setting.to_owned()))
}

/// Positional string parameters of `operation`'s `schema` marked
/// [`SECRET_FIELD`], mapped to the `catalog_only` optional field carrying the
/// placeholder name on the wire (ADR 0092).
fn secret_params(
    operation: &Operation,
    schema: &Value,
    parameters: &Parameters,
) -> Result<BTreeMap<String, String>> {
    let required = names(schema, "required");
    let mut found = BTreeMap::new();
    for (name, property) in schema["properties"].as_object().into_iter().flatten() {
        let Some(target) = property.get(SECRET_FIELD) else {
            continue;
        };
        if !parameters.positional.contains(name) {
            bail!(
                "operation `{}`: `{name}` is marked `{SECRET_FIELD}`, which only a required positional string parameter may carry (ADR 0092)",
                operation.name
            );
        }
        if property["type"] != "string" {
            bail!(
                "operation `{}`: `{name}` is marked `{SECRET_FIELD}`, so its schema type must be `string` (ADR 0092)",
                operation.name
            );
        }
        let Some(secret_field) = target.as_str() else {
            bail!(
                "operation `{}`: `{name}`'s `{SECRET_FIELD}` must name the optional `catalog_only` string field (ADR 0092)",
                operation.name
            );
        };
        let Some(companion) = schema["properties"].get(secret_field) else {
            bail!(
                "operation `{}`: `{name}` names `{SECRET_FIELD} = {secret_field:?}`, which is no property of its params (ADR 0092)",
                operation.name
            );
        };
        if required.contains(&secret_field.to_owned()) || companion.get(CATALOG_ONLY).is_none() {
            bail!(
                "operation `{}`: `{secret_field}` referenced by `{SECRET_FIELD}` on `{name}` must be optional and marked `{CATALOG_ONLY}` (ADR 0092)",
                operation.name
            );
        }
        found.insert(name.clone(), secret_field.to_owned());
    }
    Ok(found)
}

/// Resolves positional parameters whose schema `$ref` names a value handle's
/// wire type (`handle.id.value == true`, such as `Locator`) to that handle's
/// namespace so SDK members take the handle class instead of the wire struct.
fn resolve_handle_params(layer: &Layer, handles: &mut [Handle<'_>]) {
    let value_handles: BTreeMap<String, &'static str> = handles
        .iter()
        .filter(|handle| handle.id.value)
        .map(|handle| (handle.id.type_name.clone(), handle.namespace))
        .collect();
    if value_handles.is_empty() {
        return;
    }
    for handle in handles {
        let members = handle.members.iter_mut().chain(
            handle
                .sub_objects
                .iter_mut()
                .flat_map(|sub| &mut sub.members),
        );
        for member in members {
            let Some(schema) = layer.definitions.get(&member.operation.params.0) else {
                continue;
            };
            for param in &member.parameters.positional {
                if let Some(type_name) = referenced(&schema["properties"][param])
                    && let Some(&namespace) = value_handles.get(type_name)
                {
                    member.handle_params.insert(param.clone(), namespace);
                }
            }
        }
    }
}

/// Marks optional parameters whose schema references `PauseUntil` (directly or
/// alongside `null`) when the catalog carries composed locators, so SDKs
/// accept a `Locator`, `UrlMatcher`, URL glob, regex, or wire `PauseUntil`
/// (ADRs 0092 and 0099).
fn resolve_pause_until_params(layer: &Layer, handles: &mut [Handle<'_>]) {
    if !has_composed_locators(layer, handles) || !layer.definitions.contains_key("PauseUntil") {
        return;
    }
    for handle in handles {
        let members = handle.members.iter_mut().chain(
            handle
                .sub_objects
                .iter_mut()
                .flat_map(|sub| &mut sub.members),
        );
        for member in members {
            let Some(schema) = layer.definitions.get(&member.operation.params.0) else {
                continue;
            };
            for param in &member.parameters.optional {
                if nullable_referenced(&schema["properties"][param]) == Some("PauseUntil") {
                    member.pause_until_params.insert(param.clone());
                }
            }
        }
    }
}
fn form(operation: &Operation, name: &str, schema: &Value) -> Result<Option<Form>> {
    Ok(match operation.kind {
        Kind::RoundTrip => Some(
            name.strip_prefix("new_")
                .map_or(Form::RoundTrip, |opened| Form::Opens(opened.to_owned())),
        ),
        Kind::Query => {
            if schema["properties"].get("timeout").is_some() {
                bail!(
                    "operation `{}`: a query never waits, so it declares no `timeout` (ADR 0099)",
                    operation.name
                );
            }
            Some(Form::Query)
        }
        Kind::Waiter => Some(Form::Waiter),
        Kind::Read | Kind::Opener | Kind::Sequence | Kind::Followed | Kind::Event => None,
    })
}

/// `operation`, the `on` of `namespace`, as its listener: it gets one
/// event for each value of its one required parameter but the handle's ID,
/// the event listened to, which names the event `<namespace>.<value>`.
fn listener<'a>(
    layer: &Layer,
    namespace: &str,
    operation: &'a Operation,
    schema: &Value,
) -> Result<Listener<'a>> {
    let id = format!("{namespace}_id");
    let required = names(schema, "required");
    let [event] = required
        .iter()
        .filter(|name| **name != id)
        .collect::<Vec<_>>()[..]
    else {
        bail!(
            "operation `{}`: a listener's `on` takes one required parameter but its handle's ID, the event listened to (ADR 0081)",
            operation.name
        );
    };
    let event_type = referenced(&schema["properties"][event]);
    let values = event_type
        .and_then(|type_name| layer.definitions.get(type_name))
        .and_then(|definition| definition["oneOf"].as_array())
        .and_then(|variants| {
            variants
                .iter()
                .map(|variant| variant["const"].as_str())
                .collect::<Option<Vec<_>>>()
        });
    let (Some(event_type), Some(values)) = (event_type, values.filter(|values| !values.is_empty()))
    else {
        bail!(
            "operation `{}`: its `{event}` is a type of its own whose values name the events listened to (ADR 0081)",
            operation.name
        );
    };
    let events = values
        .into_iter()
        .map(|wire| {
            let name = format!("{namespace}.{wire}");
            let Some(found) = layer.events.iter().find(|held| held.name == name) else {
                bail!(
                    "operation `{}`: its `{event}` `{wire}` names the event `{name}`, which the catalog lacks (ADR 0081)",
                    operation.name
                );
            };
            Ok(Listened {
                wire: wire.to_owned(),
                payload: found.payload.0.clone(),
                description: found.description.clone(),
                builds: opened_by(layer, &found.payload.0),
                holds: false,
                stability: found.stability,
                deprecated: found.deprecated.clone(),
                opens: opened_value(layer, namespace, wire, &found.payload.0)
                    .with_context(|| format!("operation `{}`: its event `{name}`", operation.name))?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Listener {
        operation,
        param: event.clone(),
        event_type: event_type.to_owned(),
        events,
    })
}

/// `operation`, the `on` of `namespace` in [`OPEN_LISTENERS`], as its open
/// string-named event listener (ADR 0085): its one required parameter beside
/// the handle's ID is a free string, and its call carries one catalog event
/// whose `params` field reaches callers directly as JSON.
fn open_listener<'a>(
    layer: &'a Layer,
    namespace: &str,
    operation: &'a Operation,
    schema: &Value,
) -> Result<OpenListener<'a>> {
    let id = format!("{namespace}_id");
    let required = names(schema, "required");
    let [event_param] = required
        .iter()
        .filter(|name| **name != id)
        .collect::<Vec<_>>()[..]
    else {
        bail!(
            "operation `{}`: an open listener's `on` takes one required parameter beside its handle's ID, the event listened to (ADR 0085)",
            operation.name
        );
    };
    let param_schema = &schema["properties"][event_param];
    if param_schema["type"] != "string"
        || referenced(param_schema).is_some()
        || param_schema.get("oneOf").is_some()
        || param_schema.get("enum").is_some()
    {
        bail!(
            "operation `{}`: an open listener's `{event_param}` must be a plain string (ADR 0085)",
            operation.name
        );
    }
    let [event_name] = operation.events.as_slice() else {
        bail!(
            "operation `{}`: an open listener carries exactly one catalog event (ADR 0085)",
            operation.name
        );
    };
    let Some(event) = layer.events.iter().find(|held| held.name == *event_name) else {
        bail!(
            "operation `{}`: its event `{event_name}` is missing from the catalog (ADR 0085)",
            operation.name
        );
    };
    let unwrap_field = "params".to_owned();
    let has_params = layer
        .definitions
        .get(&event.payload.0)
        .and_then(|definition| definition["properties"].as_object())
        .is_some_and(|properties| properties.contains_key(&unwrap_field));
    if !has_params {
        bail!(
            "operation `{}`: its event `{}` payload `{}` lacks `{unwrap_field}` (ADR 0085)",
            operation.name,
            event.name,
            event.payload.0
        );
    }
    Ok(OpenListener {
        operation,
        param: event_param.clone(),
        event,
        unwrap_field,
    })
}

/// The value the event `wire` of `namespace`'s listener opens, whose
/// `payload` carries it, if the catalog has events of that value's own,
/// named `<wire>.<name>` (ADR 0081). Each of those, and `payload`, names
/// the value by `<wire>_id`; a payload that opens a handle opens no value.
fn opened_value(
    layer: &Layer,
    namespace: &str,
    wire: &str,
    payload: &str,
) -> Result<Option<Opens>> {
    let prefix = format!("{wire}.");
    let own = layer
        .events
        .iter()
        .filter_map(|event| Some((event.name.strip_prefix(&prefix)?, event)))
        .collect::<Vec<_>>();
    if own.is_empty() || opened_by(layer, payload).is_some() {
        return Ok(None);
    }
    let id = format!("{wire}_id");
    let properties = |type_name: &str| {
        layer
            .definitions
            .get(type_name)
            .and_then(|definition| definition["properties"].as_object())
    };
    for type_name in
        std::iter::once(payload).chain(own.iter().map(|(_, event)| event.payload.0.as_str()))
    {
        if !properties(type_name).is_some_and(|held| held.contains_key(&id)) {
            bail!(
                "`{type_name}` lacks `{id}`, which names the value whose own events are the catalog's `{prefix}*` (ADR 0081)"
            );
        }
    }
    let handle_id = format!("{namespace}_id");
    let fields = properties(payload)
        .into_iter()
        .flatten()
        .filter(|(name, _)| **name != handle_id)
        .map(|(name, property)| {
            let description = property["description"].as_str().unwrap_or_default();
            (name.clone(), description.to_owned())
        })
        .collect();
    let events = own
        .into_iter()
        .map(|(name, event)| Listened {
            wire: name.to_owned(),
            payload: event.payload.0.clone(),
            description: event.description.clone(),
            builds: None,
            holds: false,
            opens: None,
            stability: event.stability,
            deprecated: event.deprecated.clone(),
        })
        .collect();
    Ok(Some(Opens {
        namespace: wire.to_owned(),
        id,
        fields,
        events,
    }))
}

/// The namespace of the handle whose opener answers `payload`, a round trip
/// named `new_<namespace>` of a namespace in [`HANDLES`], if one does.
fn opened_by(layer: &Layer, payload: &str) -> Option<&'static str> {
    layer.operations().find_map(|operation| {
        let (_, name) = operation.name.rsplit_once('.')?;
        let opened = name.strip_prefix("new_")?;
        let namespace = HANDLES.into_iter().find(|handle| *handle == opened)?;
        (operation.kind == Kind::RoundTrip && operation.result.0 == payload).then_some(namespace)
    })
}

/// Fails unless each event of `listener`, whose events the engine
/// publishes on its event stream, names its handle by `id` in its payload,
/// which is how a listener tells its own handle's events from another's.
fn names_its_handle(layer: &Layer, listener: &Listener<'_>, id: &HandleId) -> Result<()> {
    for listened in &listener.events {
        let named = layer
            .definitions
            .get(&listened.payload)
            .is_some_and(|payload| payload["properties"].get(&id.param).is_some());
        if !named {
            bail!(
                "operation `{}`: its event `{}`'s payload `{}` names no `{}`, which tells its handle's events on the event stream from another's (ADR 0081)",
                listener.operation.name,
                listened.wire,
                listened.payload,
                id.param
            );
        }
    }
    Ok(())
}

/// The handles of `layer`'s operations, in [`HANDLES`]' order; a namespace
/// with no member has none.
pub(super) fn handles(layer: &Layer) -> Result<Vec<Handle<'_>>> {
    let mut handles: Vec<Handle<'_>> = Vec::new();
    for namespace in HANDLES {
        handles.extend(handle_of_namespace(layer, namespace)?);
    }
    check_opened_values(layer, &handles)?;
    reads::check_opened(&handles)?;
    let builders = builders(layer, &handles)?;
    for (parent, builder) in builders {
        handles[parent].builders.push(builder);
    }
    holdings::holdings(layer, &mut handles)?;
    resolve_handle_params(layer, &mut handles);
    resolve_pause_until_params(layer, &mut handles);
    Ok(handles)
}

fn handle_of_namespace<'a>(
    layer: &'a Layer,
    namespace: &'static str,
) -> Result<Option<Handle<'a>>> {
    let mut found: Option<Handle<'a>> = None;
    for operation in layer.operations() {
        let Some((path, name)) = operation.name.rsplit_once('.') else {
            continue;
        };
        let (owner, sub_object) = match path.split_once('.') {
            None => (path, None),
            Some((owner, sub_object)) => (owner, Some(sub_object)),
        };
        if owner != namespace {
            continue;
        }
        check_prefix(operation, name)?;
        let schema = layer
            .definitions
            .get(&operation.params.0)
            .with_context(|| format!("operation `{}` has no params type", operation.name))?;
        let Some(id) = handle_id(namespace, operation, schema)? else {
            continue;
        };
        if operation.kind == Kind::Event && sub_object.is_none() && name == "on" {
            if LISTENERS.contains(&namespace) {
                let listener = listener(layer, namespace, operation, schema)?;
                if let Some(built) = listener
                    .events
                    .iter()
                    .find(|listened| listened.builds.is_some())
                {
                    bail!(
                        "operation `{}`: its event `{}` opens a handle, which only a listener whose events the engine publishes builds; add `{namespace}` to `PUBLISHED_LISTENERS` (ADR 0081)",
                        operation.name,
                        built.wire
                    );
                }
                found
                    .get_or_insert_with(|| Handle::of(namespace, id))
                    .listener = Some(listener);
                continue;
            }
            if PUBLISHED_LISTENERS.contains(&namespace) {
                let listener = listener(layer, namespace, operation, schema)?;
                names_its_handle(layer, &listener, &id)?;
                found
                    .get_or_insert_with(|| Handle::of(namespace, id))
                    .published_listener = Some(listener);
                continue;
            }
            if OPEN_LISTENERS.contains(&namespace) {
                let listener = open_listener(layer, namespace, operation, schema)?;
                found
                    .get_or_insert_with(|| Handle::of(namespace, id))
                    .open_listener = Some(listener);
                continue;
            }
        }
        if operation.kind == Kind::Read {
            let (opened, read) =
                reads::read(layer, namespace, operation, name, sub_object, schema, &id)?;
            found
                .get_or_insert_with(|| Handle::of(namespace, id))
                .push_read(opened, read);
            continue;
        }
        let Some(member) = build_member(layer, operation, name, sub_object, schema, &id)? else {
            continue;
        };
        found
            .get_or_insert_with(|| Handle::of(namespace, id))
            .push(sub_object, member);
    }
    if namespace == "session"
        && let Some(handle) = found.as_mut()
    {
        handle.explains = explain_operation(layer, &handle.id.param);
    }
    Ok(found)
}

/// Builds a non-read, non-listener handle member for `operation`, or `None` when
/// its shape is not a handle member form.
fn build_member<'a>(
    layer: &'a Layer,
    operation: &'a Operation,
    name: &'a str,
    sub_object: Option<&'a str>,
    schema: &'a Value,
    id: &HandleId,
) -> Result<Option<Member<'a>>> {
    let Some(form) = form(operation, name, schema)? else {
        return Ok(None);
    };
    let owner = format!("operation `{}`", operation.name);
    let parameters = parameters(&owner, schema, &id.param)?;
    let typed_by = typed_by(layer, operation, &form, &parameters)?;
    let timeout_setting = timeout_setting(operation, schema)?;
    // A handle's own `close` that takes nothing a caller must pass
    // and cannot be cancelled is how its program closes it.
    let closes = sub_object.is_none()
        && name == "close"
        && form == Form::RoundTrip
        && !operation.cancellable
        && parameters.positional.is_empty()
        && parameters.named.is_empty();
    let form = if closes { Form::Closes } else { form };
    let unwrapped = unwrapped(layer, operation, &form, typed_by.as_ref())?;
    let wrapped = wrapped_kind(layer, operation, &form, unwrapped.as_ref());
    let secret_params = secret_params(operation, schema, &parameters)?;
    Ok(Some(Member {
        operation,
        name,
        wrapped,
        form,
        deprecated_forms: deprecated_forms(layer, operation, schema, &parameters)?,
        parameters,
        typed_by,
        timeout_setting,
        unwrapped,
        holding: None,
        secret_params,
        handle_params: BTreeMap::new(),
        pause_until_params: BTreeSet::new(),
    }))
}

/// `config.explain` if the catalog includes it and its params schema accepts
/// `id_param` (such as `session_id`; ADR 0083, issue #3082).
fn explain_operation<'a>(layer: &'a Layer, id_param: &str) -> Option<&'a Operation> {
    let operation = layer
        .operations()
        .find(|operation| operation.name == "config.explain")?;
    let schema = layer.definitions.get(&operation.params.0)?;
    schema["properties"]
        .as_object()?
        .contains_key(id_param)
        .then_some(operation)
}

/// Fails when a `new_<value>` member opens no handle, or its result does
/// not carry the value's ID.
fn check_opened_values(layer: &Layer, handles: &[Handle<'_>]) -> Result<()> {
    let members = handles.iter().flat_map(|handle| {
        handle
            .members
            .iter()
            .chain(handle.sub_objects.iter().flat_map(|held| &held.members))
    });
    for member in members {
        let Form::Opens(opened) = &member.form else {
            continue;
        };
        let carried = layer
            .definitions
            .get(&member.operation.result.0)
            .is_some_and(|result| names(result, "required").contains(&format!("{opened}_id")));
        let held = handles
            .iter()
            .any(|handle| handle.namespace == opened && !handle.id.value);
        if !carried || !held {
            bail!(
                "operation `{}`: `new_` opens a value the caller closes (ADR 0099), so `{opened}` is a handle and the result carries its `{opened}_id`",
                member.operation.name
            );
        }
    }
    Ok(())
}

/// Each value a handle builds without a call, with the index of the handle
/// that builds it: the one whose ID the value holds.
fn builders(layer: &Layer, handles: &[Handle<'_>]) -> Result<Vec<(usize, Builder)>> {
    let mut builders = Vec::new();
    for built in handles.iter().filter(|handle| handle.id.value) {
        let schema = layer
            .definitions
            .get(&built.id.type_name)
            .with_context(|| format!("the bundle has no type `{}`", built.id.type_name))?;
        let required = names(schema, "required");
        let Some(parent) = handles
            .iter()
            .position(|handle| !handle.id.value && required.contains(&handle.id.param))
        else {
            bail!(
                "the value `{}` of the `{}` operations holds no handle's ID, so no handle builds it",
                built.id.type_name,
                built.namespace
            );
        };
        builders.push((
            parent,
            Builder {
                builds: built.namespace.to_owned(),
                type_name: built.id.type_name.clone(),
                description: schema["description"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                parameters: parameters(
                    &format!("the value `{}`", built.id.type_name),
                    schema,
                    &handles[parent].id.param,
                )?,
            },
        ));
    }
    Ok(builders)
}

/// Whether `layer` and `handles` carry the composed locator protocol types and
/// `locator.count` required by the hand-written `PageLocators` and
/// `LocatorMethods` mixins (ADR 0085). Minimal synthetic catalogs (such as
/// `codegen-forms`) declare a plain `Locator` value handle without composed
/// locators and keep `Handle` as the base class.
pub(super) fn has_composed_locators(layer: &Layer, handles: &[Handle<'_>]) -> bool {
    layer.definitions.contains_key("LocatorBy")
        && layer.definitions.contains_key("LocatorStep")
        && layer.definitions.contains_key("AriaRole")
        && handles.iter().any(|handle| handle.namespace == "page")
        && handles.iter().any(|handle| {
            handle.namespace == "locator"
                && handle
                    .members
                    .iter()
                    .any(|member| member.operation.name == "locator.count")
        })
}
