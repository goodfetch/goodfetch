//! A handle's listener in the Rust handles (ADR 0081): Rust reads events by
//! meaning, so a handle's `on` is its `events` member, which takes the
//! marker type of one event and returns the crate's `EventStream` of its
//! payloads, and the `events` module holds the markers, one unit struct for
//! each event, with the trait that names what each carries.
//!
//! A marker is the event's name in upper camel case, such as `Console`; an
//! event whose name would end in `Error`, the suffix of ADR 0079's error
//! types, takes its payload's name instead, so `page_error` is `WebError`,
//! Playwright's own name for it. `goodfetch_protocol::naming` holds that
//! rule, which the engine names the event by in its messages.
//!
//! A listener whose events the engine publishes on its event stream, such
//! as a Session's, reads them from the Connection's own Subscription: its
//! `events` joins it with the handle's ID, which each payload names, and
//! its trait builds what the stream hands of a payload, the handle an
//! event tells of, such as a `Page` for `session.page`, or the payload
//! itself, and its blocking twin.
//!
//! A listener one of whose events opens a value with events of its own,
//! which the same call carries, such as a page's `web_socket`, hands that
//! value in place of its payload: a struct named after it, such as
//! `WebSocket`, with the opening payload's fields but the handle's ID and
//! an `events` that hands its own events, as an enum such as
//! `WebSocketEvent`, its close last. Each of the listener's markers then
//! sends its call itself, and builds the blocking twin of what its stream
//! hands.

use std::fmt::Write as _;

use anyhow::{Context as _, Result};

use super::super::Method;
use super::super::handles::{Handle, Listened, Listener, Opens};
use super::super::layer::Stability;
use super::super::naming;
use super::index::Index;
use super::{Twin, doc, field, ident, indent, type_name, warning};

/// The `# Errors` section of an `events` member.
const EVENTS_ERRORS: &str = "# Errors\n\nIts stream hands `closed` when its handle or the Connection is closed, the engine's error, such as `page_events_lost`, and `internal` for an event that does not fit its type.";

/// The `# Errors` section of an `events` member whose events the engine
/// publishes.
const PUBLISHED_ERRORS: &str = "# Errors\n\nIts stream hands `closed` when its handle or the Connection is closed, the engine's error, and `internal` for an event that does not fit its type.";

/// A handle's listener, resolved against the protocol crate.
pub(super) struct ListenerModel {
    /// The handle whose inherent listener lives alongside its markers.
    handle: String,
    /// The trait of its events' markers, such as `PageEvent`.
    trait_name: String,
    /// The operation, such as `page.on`.
    method: String,
    /// Its params type.
    params: String,
    /// Its params' field the handle's ID goes in.
    id_field: String,
    /// Its handle's ID type.
    id_type: String,
    /// Its params' field the event goes in.
    event_field: String,
    /// The type of that field.
    event_type: String,
    doc: String,
    stability: Stability,
    warning: Option<String>,
    markers: Vec<Marker>,
    /// Whether the engine publishes events on its event stream.
    published: bool,
    /// Whether an event opens a value with its own events.
    opening: bool,
}

/// A handle's `on` for an open string-named event (such as raw CDP events on
/// `CdpSession`, ADR 0085), resolved against the protocol crate.
pub(super) struct OpenListenerModel {
    method: String,
    params: String,
    id_field: String,
    event_field: String,
    event_name: String,
    payload: String,
    unwrap_field: String,
    unwrap_type: String,
    doc: String,
    deprecated: Option<String>,
    warning: Option<String>,
    event_warning: Option<String>,
}

impl OpenListenerModel {
    /// `handle`'s open listener, if it has one.
    pub(super) fn new(index: &Index, handle: &Handle<'_>) -> Result<Option<Self>> {
        let Some(open) = &handle.open_listener else {
            return Ok(None);
        };
        let operation = open.operation;
        let owner = format!("operation `{}`", operation.name);
        let fields = index.fields(&operation.params.0)?;
        let payload_fields = index.fields(&open.event.payload.0)?;
        let unwrap = field(&payload_fields, &open.unwrap_field, &owner)?;
        let description = format!(
            "{}\n\nIn Rust, the returned stream (blocking: iterator), already sent, hands each matching event's JSON parameters in order; dropping it cancels the call without blocking and without a warning.",
            operation.description.trim()
        );
        Ok(Some(Self {
            method: operation.name.clone(),
            params: index.type_path(&operation.params.0)?,
            id_field: field(&fields, &handle.id.param, &owner)?.ident.clone(),
            event_field: field(&fields, &open.param, &owner)?.ident.clone(),
            event_name: open.event.name.clone(),
            payload: index.type_path(&open.event.payload.0)?,
            unwrap_field: unwrap.ident.clone(),
            unwrap_type: unwrap.ty.clone(),
            doc: doc(
                &description,
                operation.stability,
                operation.deprecated.as_ref(),
                Some(PUBLISHED_ERRORS),
            ),
            deprecated: operation
                .deprecated
                .as_ref()
                .map(super::deprecated_attribute),
            warning: warning(
                &operation.name,
                operation.stability,
                operation.deprecated.as_ref(),
            ),
            event_warning: warning(
                &open.event.name,
                open.event.stability,
                open.event.deprecated.as_ref(),
            ),
        }))
    }

    pub(super) fn declaration(&self) -> (&str, String) {
        (&self.method, self.member(Twin::Async).declaration)
    }

    pub(super) fn member(&self, twin: Twin) -> Method {
        let (returns, body) = match twin {
            Twin::Async => {
                let mut warnings = String::new();
                if let Some(warn) = &self.warning {
                    let _ = writeln!(warnings, "{warn}");
                }
                if let Some(warn) = &self.event_warning {
                    let _ = writeln!(warnings, "{warn}");
                }
                let prefix = warnings.lines().fold(String::new(), |mut text, line| {
                    let _ = write!(text, "{line}\n        ");
                    text
                });
                let body = format!(
                    "{prefix}self.host\n            .listen::<{}, _>(\n                {:?},\n                {} {{\n                    {}: self.host.id().clone(),\n                    {}: event.into(),\n                }},\n                {:?},\n            )\n            .map(|event| event.{})",
                    self.payload,
                    self.method,
                    self.params,
                    self.id_field,
                    self.event_field,
                    self.event_name,
                    self.unwrap_field,
                );
                (format!("crate::EventStream<{}>", self.unwrap_type), body)
            }
            Twin::Blocking => (
                format!("crate::blocking::EventIter<{}>", self.unwrap_type),
                "crate::blocking::EventIter::new(self.inner.on(event), self.inner.host.runtime())"
                    .to_owned(),
            ),
        };
        let declaration = format!("pub fn on(&self, event: impl Into<String>) -> {returns}");
        let mut source = format!("\n{}", indent(&self.doc));
        if let Some(deprecated) = &self.deprecated {
            let _ = write!(source, "    {deprecated}");
            if matches!(twin, Twin::Blocking) {
                source.push_str(
                    "    #[expect(deprecated, reason = \"the twin of a deprecated member calls it\")]\n",
                );
            }
        }
        let _ = write!(source, "    {declaration} {{\n        {body}\n    }}\n");
        Method {
            declaration,
            source,
        }
    }
}

/// The marker of one event.
struct Marker {
    name: String,
    /// The event's value of the listener's event type.
    variant: String,
    /// The event's name on the wire, such as `page.console`.
    event: String,
    /// Its payload's type.
    payload: String,
    /// The handle the event tells of, which a stream hands in place of its
    /// payload.
    builds: Option<Built>,
    /// The value the event opens, which a stream hands in place of its
    /// payload.
    opens: Option<OpenedValue>,
    doc: String,
    /// The warning of the event's own markers, if it has any.
    warning: Option<String>,
}

/// A value an event opens, whose own events its listener's call carries.
struct OpenedValue {
    /// Its type, such as `WebSocket`.
    type_name: String,
    /// The namespace of its own events, such as `web_socket`.
    namespace: String,
    /// The property its events name it by, such as `web_socket_id`.
    id: String,
    /// The semver status of the opening event.
    stability: Stability,
    /// What it holds of the opening payload.
    fields: Vec<ValueField>,
    /// Its own events, in the catalog's order.
    events: Vec<OwnEvent>,
}

/// A field of an [`OpenedValue`], as its opening payload has it.
struct ValueField {
    ident: String,
    ty: String,
    doc: String,
}

/// An event of an [`OpenedValue`]'s own: a variant of its events' enum.
struct OwnEvent {
    /// The variant, such as `FrameSent`.
    variant: String,
    /// The event's name on the wire, such as `web_socket.frame_sent`.
    event: String,
    /// Its payload's type.
    payload: String,
    doc: String,
}

/// A handle an event's payload names, as a stream hands it.
struct Built {
    /// Its type, such as `Page`.
    type_name: String,
    /// The payload's field its ID is in, such as `page_id`.
    id_field: String,
    /// Its field that holds the listening handle, such as a page's
    /// `session`, when it holds that handle (ADR 0078).
    holder: Option<String>,
}

impl ListenerModel {
    /// `handle`'s listener, if it has one.
    pub(super) fn new(index: &Index, handle: &Handle<'_>) -> Result<Option<Self>> {
        let (listener, published) = match (&handle.listener, &handle.published_listener) {
            (Some(listener), _) => (listener, false),
            (None, Some(listener)) => (listener, true),
            (None, None) => return Ok(None),
        };
        let operation = listener.operation;
        let owner = format!("operation `{}`", operation.name);
        let fields = index.fields(&operation.params.0)?;
        let markers = markers(index, handle.namespace, listener)?;
        let (reads, errors) = if published {
            (
                "In Rust, the marker type of `event`, from [`crate::events`], names the event read, and the stream answered, its call already sent, hands its events in order. It reads them from the Connection's own Subscription, which the first such stream sends before its call and the last one dropped cancels; an event it has not read holds one of the Subscription's credits. Dropping the stream cancels its call without blocking and without a warning.",
                PUBLISHED_ERRORS,
            )
        } else {
            (
                "In Rust, the marker type of `event`, from [`crate::events`], names the event read, and the stream answered, already sent, hands its events in order; dropping the stream cancels the call without blocking and without a warning.",
                EVENTS_ERRORS,
            )
        };
        let opened = if listener.opens() {
            " An event that opens a value hands that value, whose own `events` hand the events of its own the same call carries, in order, its close last; dropping that stream passes over them, and the call goes on."
        } else {
            ""
        };
        let description = format!("{}\n\n{reads}{opened}", operation.description.trim());
        let handle_type = type_name(handle.namespace)?;
        Ok(Some(Self {
            trait_name: format!("{handle_type}Event"),
            handle: handle_type,
            method: operation.name.clone(),
            params: index.type_path(&operation.params.0)?,
            id_field: field(&fields, &handle.id.param, &owner)?.ident.clone(),
            id_type: index.type_path(&handle.id.type_name)?,
            event_field: field(&fields, &listener.param, &owner)?.ident.clone(),
            event_type: index.type_path(&listener.event_type)?,
            doc: doc(
                &description,
                operation.stability,
                operation.deprecated.as_ref(),
                Some(errors),
            ),
            stability: operation.stability,
            warning: warning(
                &operation.name,
                operation.stability,
                operation.deprecated.as_ref(),
            ),
            markers,
            published,
            opening: listener.opens(),
        }))
    }

    /// The struct and events' enum of each value the listener's events
    /// open, in `twin`: the blocking twin's struct hands its events through
    /// a blocking iterator, of the same enum.
    pub(super) fn values(&self, twin: Twin) -> String {
        let mut text = String::new();
        for value in self
            .markers
            .iter()
            .filter_map(|marker| marker.opens.as_ref())
        {
            text.push_str(&value_text(value, twin));
        }
        text
    }

    pub(super) fn declaration(&self) -> (&str, String) {
        (&self.method, self.member(Twin::Async).declaration)
    }

    /// The handle's `events` member in `twin`, which warns of the markers
    /// of the listener and of the event read, once per process (ADR 0030);
    /// the blocking twin calls the async one.
    pub(super) fn member(&self, twin: Twin) -> Method {
        let trait_name = &self.trait_name;
        let sealed = format!("<E as crate::events::sealed::{trait_name}>");
        let blocking_sealed = format!("<E as crate::blocking::events::sealed::{trait_name}>");
        let (bound, returns, body) = match twin {
            Twin::Async => {
                let warning = format!(
                    "{}{sealed}::warn();\n        ",
                    self.warning
                        .as_ref()
                        .map_or_else(String::new, |warning| format!("{warning}\n        "))
                );
                let params = format!(
                    "{} {{ {}: self.host.id().clone(), {}: {sealed}::EVENT }}",
                    self.params, self.id_field, self.event_field
                );
                let body = if self.published {
                    format!(
                        "{warning}let host = self.host.clone();\n        self.host.listen_published({:?}, {params}, {sealed}::NAME, {:?}, move |data| {sealed}::build(&host, data))",
                        self.method, self.id_field
                    )
                } else if self.opening {
                    format!("{warning}{sealed}::listen(&self.host, {params})")
                } else {
                    format!(
                        "{warning}self.host.listen({:?}, {params}, {sealed}::NAME)",
                        self.method
                    )
                };
                (
                    format!("crate::events::{trait_name}"),
                    "crate::EventStream<E::Data>".to_owned(),
                    body,
                )
            }
            Twin::Blocking if self.published => (
                format!("crate::blocking::events::{trait_name}"),
                "crate::blocking::EventIter<E::BlockingData>".to_owned(),
                format!(
                    "crate::blocking::EventIter::new(self.inner.events(event).map({blocking_sealed}::blocking), self.inner.host.runtime())"
                ),
            ),
            Twin::Blocking if self.opening => (
                format!("crate::blocking::events::{trait_name}"),
                "crate::blocking::EventIter<E::BlockingData>".to_owned(),
                format!(
                    "let runtime = self.inner.host.runtime();\n        crate::blocking::EventIter::new(self.inner.events(event).map(move |data| {blocking_sealed}::blocking(data, &runtime)), self.inner.host.runtime())"
                ),
            ),
            Twin::Blocking => (
                format!("crate::events::{trait_name}"),
                "crate::blocking::EventIter<E::Data>".to_owned(),
                "crate::blocking::EventIter::new(self.inner.events(event), self.inner.host.runtime())".to_owned(),
            ),
        };
        let event = match twin {
            Twin::Async => "_event",
            Twin::Blocking => "event",
        };
        let declaration = format!("pub fn events<E: {bound}>(&self, {event}: E) -> {returns}");
        let source = format!(
            "\n{}    {declaration} {{\n        {body}\n    }}\n",
            indent(&self.doc)
        );
        Method {
            declaration,
            source,
        }
    }
}

/// The marker of each event `listener` listens to.
fn markers(index: &Index, namespace: &str, listener: &Listener<'_>) -> Result<Vec<Marker>> {
    listener
        .events
        .iter()
        .map(|listened| {
            Ok(Marker {
                name: marker_name(listened)?,
                variant: type_name(&listened.wire)?,
                event: format!("{namespace}.{}", listened.wire),
                payload: index
                    .type_path(&listened.payload)
                    .with_context(|| format!("the payload of `{namespace}.{}`", listened.wire))?,
                builds: listened
                    .builds
                    .map(|built| {
                        Ok::<_, anyhow::Error>(Built {
                            type_name: type_name(built)?,
                            id_field: format!("{built}_id"),
                            holder: listened
                                .holds
                                .then(|| {
                                    ident(
                                        namespace,
                                        &format!("event `{namespace}.{}`", listened.wire),
                                    )
                                })
                                .transpose()?,
                        })
                    })
                    .transpose()?,
                opens: listened
                    .opens
                    .as_ref()
                    .map(|opens| opened_value(index, listened, opens))
                    .transpose()?,
                doc: doc(
                    &listened.description,
                    listened.stability,
                    listened.deprecated.as_ref(),
                    None,
                ),
                warning: warning(
                    &format!("{namespace}.{}", listened.wire),
                    listened.stability,
                    listened.deprecated.as_ref(),
                ),
            })
        })
        .collect()
}

/// The value `listened` opens as `opens` says, resolved against the
/// protocol crate.
fn opened_value(index: &Index, listened: &Listened, opens: &Opens) -> Result<OpenedValue> {
    let owner = format!("the payload of `{}`", listened.wire);
    let held = index.fields(&listened.payload).context(owner.clone())?;
    let fields = opens
        .fields
        .iter()
        .map(|(wire, description)| {
            let found = field(&held, wire, &owner)?;
            Ok(ValueField {
                ident: found.ident.clone(),
                ty: found.ty.clone(),
                doc: doc(description, listened.stability, None, None),
            })
        })
        .collect::<Result<_>>()?;
    let events = opens
        .events
        .iter()
        .map(|own| {
            let event = format!("{}.{}", opens.namespace, own.wire);
            let variant_stability = if listened.stability == Stability::Experimental
                || own.stability == Stability::Experimental
            {
                Stability::Experimental
            } else {
                Stability::Stable
            };
            Ok(OwnEvent {
                variant: type_name(&own.wire)?,
                payload: index
                    .type_path(&own.payload)
                    .with_context(|| format!("the payload of `{event}`"))?,
                event,
                doc: doc(
                    &own.description,
                    variant_stability,
                    own.deprecated.as_ref(),
                    None,
                ),
            })
        })
        .collect::<Result<_>>()?;
    Ok(OpenedValue {
        type_name: type_name(&opens.namespace)?,
        namespace: opens.namespace.clone(),
        id: opens.id.clone(),
        stability: listened.stability,
        fields,
        events,
    })
}

/// `value`'s struct, its events' enum in the async twin, and their impls.
fn value_text(value: &OpenedValue, twin: Twin) -> String {
    let name = &value.type_name;
    let fields = value.fields.iter().fold(String::new(), |mut text, field| {
        let _ = writeln!(
            text,
            "{}    pub {}: {},",
            indent(&field.doc),
            field.ident,
            field.ty
        );
        text
    });
    // Each field's ident, each before a comma, as a struct pattern lists
    // them before `events`.
    let idents = value.fields.iter().fold(String::new(), |mut text, field| {
        let _ = write!(text, "{}, ", field.ident);
        text
    });
    match twin {
        Twin::Async => {
            let struct_doc = doc(
                &format!(
                    "A `{}` an event opened (ADR 0081): what that event told of it,\nand its own events, which the same call carries.",
                    value.namespace
                ),
                value.stability,
                None,
                None,
            );
            let events_method_doc = indent(&doc(
                "Its own events, in order, each once, its close last, after which\nthe stream ends; the stream also ends with the call that opened it.\nDropping the stream passes over the events it has not read, and\nthe call's other streams go on. The call stays lossless: events\nheld unread keep their credits, so once the engine waits on them,\nthe call's other streams wait too.",
                value.stability,
                None,
                None,
            ));
            let enum_doc = doc(
                &format!("An event of a [`{name}`]'s own."),
                value.stability,
                None,
                None,
            );
            let mut text = format!(
                "\n{struct_doc}#[derive(Debug)]\npub struct {name} {{\n{fields}    pub(crate) events: crate::EventStream<{name}Event>,\n}}\n\nimpl {name} {{\n{events_method_doc}    pub fn events(self) -> crate::EventStream<{name}Event> {{\n        self.events\n    }}\n}}\n\n{enum_doc}#[derive(Clone, Debug, ::serde::Deserialize)]\n#[serde(tag = \"event\", content = \"data\")]\n#[non_exhaustive]\npub enum {name}Event {{\n",
            );
            for event in &value.events {
                let _ = writeln!(
                    text,
                    "{}    #[serde(rename = {:?})]\n    {}({}),",
                    indent(&event.doc),
                    event.event,
                    event.variant,
                    event.payload
                );
            }
            text.push_str("}\n");
            text
        }
        Twin::Blocking => {
            let struct_doc = doc(
                &format!(
                    "The blocking twin of a [`crate::{name}`], whose own events a blocking\niterator hands."
                ),
                value.stability,
                None,
                None,
            );
            let events_method_doc = indent(&doc(
                "Its own events, in order, each once, its close last, after which\nthe iterator ends; it also ends with the call that opened it.\nDropping the iterator passes over the events it has not read, and\nthe call's other streams go on. The call stays lossless: events\nheld unread keep their credits, so once the engine waits on them,\nthe call's other streams wait too.",
                value.stability,
                None,
                None,
            ));
            format!(
                "\n{struct_doc}#[derive(Debug)]\npub struct {name} {{\n{fields}    events: crate::blocking::EventIter<crate::{name}Event>,\n}}\n\nimpl {name} {{\n    /// The blocking twin of `value`, whose events are read on `runtime`.\n    pub(crate) fn new(value: crate::{name}, runtime: &crate::connection::BlockingRuntime) -> Self {{\n        let crate::{name} {{ {idents}events }} = value;\n        Self {{ {idents}events: crate::blocking::EventIter::new(events, runtime.clone()) }}\n    }}\n\n{events_method_doc}    pub fn events(self) -> crate::blocking::EventIter<crate::{name}Event> {{\n        self.events\n    }}\n}}\n"
            )
        }
    }
}

/// The marker type of `listened`, by the rule the engine names it by in
/// its messages (ADR 0099).
fn marker_name(listened: &Listened) -> Result<String> {
    naming::event_marker(&listened.wire, &listened.payload)
        .with_context(|| format!("`{}` is no Rust type name", listened.wire))
}

/// The `events` module: the trait of each listener's markers, and the
/// markers.
pub(super) fn module(header: &str, listeners: &[ListenerModel]) -> String {
    let mut text = format!(
        "{header}\n//! The events a program reads by meaning (ADR 0081): a marker type for each, which a handle's `events` takes, and a trait for each handle's that names what each carries.\n"
    );
    if listeners.is_empty() {
        return text;
    }
    text.push_str(
        "#![expect(\n    private_interfaces,\n    reason = \"sealed listener traits live in a pub(crate) module; Host stays crate-internal\"\n)]\n",
    );
    text.push_str(
        "\n/// What the markers' traits build on, which only the crate implements:\n/// the value that names each event to the engine, its name in the\n/// engine's batches, and what a stream builds of an event the engine\n/// publishes.\npub(crate) mod sealed {\n",
    );
    for (index, listener) in listeners.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        listener.write_sealed_trait(&mut text);
    }
    text.push_str("}\n");
    for listener in listeners {
        listener.write_public_trait(&mut text);
        let _ = write!(
            text,
            "\nimpl super::handles::{} {{\n{}}}\n",
            listener.handle,
            listener.member(Twin::Async).source
        );
    }
    text
}

/// The `events` submodule of `generated/blocking.rs`: blocking conversions
/// for the event markers whose async streams hand handles or opened values,
/// kept inside `blocking` so `generated/events.rs` never imports `blocking`
/// (ADR 0126).
pub(super) fn blocking_module(listeners: &[ListenerModel]) -> String {
    let wrapped: Vec<&ListenerModel> = listeners
        .iter()
        .filter(|listener| listener.needs_blocking_wrapper())
        .collect();
    if wrapped.is_empty() {
        return String::new();
    }
    let mut text = String::from(
        "\n/// Blocking faces of the event markers in [`crate::events`], implemented\n/// only for this crate's markers.\n#[expect(\n    private_interfaces,\n    reason = \"sealed blocking event traits live in a pub(super) module; BlockingRuntime stays crate-internal\"\n)]\npub mod events {\n    pub(super) mod sealed {\n",
    );
    for (index, listener) in wrapped.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        listener.write_blocking_sealed_trait(&mut text);
    }
    text.push_str("    }\n");
    for listener in wrapped {
        listener.write_blocking_impls(&mut text);
    }
    text.push_str("}\n");
    text
}

impl ListenerModel {
    fn needs_blocking_wrapper(&self) -> bool {
        self.published || self.opening
    }

    fn write_sealed_trait(&self, text: &mut String) {
        let trait_name = &self.trait_name;
        let _ = write!(
            text,
            "    /// What a `{trait_name}` names its event by.\n    pub trait {trait_name} {{\n        /// The value the call names it by.\n        const EVENT: {};\n        /// Its name in the engine's batches.\n        const NAME: &'static str;\n\n        /// Warns of its markers, once per process (ADR 0030).\n        fn warn() {{}}\n",
            self.event_type
        );
        if self.published {
            let _ = write!(
                text,
                "\n        /// What a stream hands of the event.\n        type Built: Send + 'static;\n\n        /// What a stream of `host`'s events hands of the event's\n        /// `data`.\n        ///\n        /// # Errors\n        ///\n        /// `internal` when `data` does not fit the event's payload.\n        fn build(\n            host: &crate::host::Host<{}>,\n            data: ::serde_json::Value,\n        ) -> Result<Self::Built, crate::Error>;\n",
                self.id_type
            );
        }
        if self.opening {
            let _ = write!(
                text,
                "\n        /// What a stream hands of the event.\n        type Built: Send + 'static;\n\n        /// The stream of what `host`'s call with `params`, sent now,\n        /// hands of the event.\n        fn listen(\n            host: &crate::host::Host<{}>,\n            params: {},\n        ) -> crate::EventStream<Self::Built>;\n",
                self.id_type, self.params
            );
        }
        text.push_str("    }\n");
    }

    fn write_public_trait(&self, text: &mut String) {
        let trait_name = &self.trait_name;
        let (sealed_bound, carries) = if self.published {
            (
                format!("sealed::{trait_name}<Built = Self::Data>"),
                "    /// What a stream hands of the event: the handle it tells of, or\n    /// its payload.\n    type Data: Send + 'static;\n",
            )
        } else if self.opening {
            (
                format!("sealed::{trait_name}<Built = Self::Data>"),
                "    /// What a stream hands of the event: the value it opens, or its\n    /// payload.\n    type Data: Send + 'static;\n",
            )
        } else {
            (
                format!("sealed::{trait_name}"),
                "    /// What the event carries.\n    type Data: ::serde::de::DeserializeOwned + Send + 'static;\n",
            )
        };
        let trait_doc = doc(
            &format!(
                "An event a handle's `events` reads by its marker, such as\n[`{}`]; only this module's markers implement it.",
                self.markers
                    .first()
                    .map_or(trait_name.as_str(), |marker| marker.name.as_str())
            ),
            self.stability,
            None,
            None,
        );
        let _ = write!(
            text,
            "\n{trait_doc}pub trait {trait_name}: {sealed_bound} + Copy + Send + Sync + 'static {{\n{carries}}}\n",
        );
        for marker in &self.markers {
            text.push_str(&self.marker_text(marker));
        }
    }

    fn write_blocking_sealed_trait(&self, text: &mut String) {
        let trait_name = &self.trait_name;
        if self.published {
            let _ = write!(
                text,
                "        /// Blocking twin conversion for a `{trait_name}`.\n        pub trait {trait_name}: crate::events::{trait_name} {{\n            /// What a blocking iterator hands of it.\n            type BlockingBuilt: Send + 'static;\n\n            /// The blocking twin of what a stream hands.\n            fn blocking(data: Self::Data) -> Self::BlockingBuilt;\n        }}\n"
            );
        } else {
            let _ = write!(
                text,
                "        /// Blocking twin conversion for a `{trait_name}`.\n        pub trait {trait_name}: crate::events::{trait_name} {{\n            /// What a blocking iterator hands of it.\n            type BlockingBuilt: Send + 'static;\n\n            /// The blocking twin of what a stream hands, whose own events are\n            /// read on `runtime`.\n            fn blocking(\n                data: Self::Data,\n                runtime: &crate::connection::BlockingRuntime,\n            ) -> Self::BlockingBuilt;\n        }}\n"
            );
        }
    }

    fn write_blocking_impls(&self, text: &mut String) {
        let trait_name = &self.trait_name;
        let blocking_trait_doc = indent(&doc(
            &format!(
                "Blocking face of [`crate::events::{trait_name}`]; only this crate's\nmarkers implement it."
            ),
            self.stability,
            None,
            None,
        ));
        let _ = write!(
            text,
            "\n{blocking_trait_doc}    pub trait {trait_name}:\n        crate::events::{trait_name} + sealed::{trait_name}<BlockingBuilt = Self::BlockingData>\n    {{\n        /// What a blocking iterator hands of the event.\n        type BlockingData: Send + 'static;\n    }}\n"
        );
        for marker in &self.markers {
            let name = &marker.name;
            let payload = &marker.payload;
            if self.published {
                let (data, blocking_data, blocking) = match &marker.builds {
                    Some(built) => (
                        format!("crate::{}", built.type_name),
                        format!("crate::blocking::{}", built.type_name),
                        format!("crate::blocking::{} {{ inner: data }}", built.type_name),
                    ),
                    None => (payload.clone(), payload.clone(), "data".to_owned()),
                };
                let _ = write!(
                    text,
                    "\n    impl {trait_name} for crate::events::{name} {{\n        type BlockingData = {blocking_data};\n    }}\n\n    impl sealed::{trait_name} for crate::events::{name} {{\n        type BlockingBuilt = {blocking_data};\n\n        fn blocking(data: {data}) -> {blocking_data} {{\n            {blocking}\n        }}\n    }}\n"
                );
            } else {
                let (data, blocking_data, blocking, runtime) = match &marker.opens {
                    Some(value) => (
                        format!("crate::{}", value.type_name),
                        format!("crate::blocking::{}", value.type_name),
                        format!("crate::blocking::{}::new(data, runtime)", value.type_name),
                        "runtime",
                    ),
                    None => (
                        payload.clone(),
                        payload.clone(),
                        "data".to_owned(),
                        "_runtime",
                    ),
                };
                let _ = write!(
                    text,
                    "\n    impl {trait_name} for crate::events::{name} {{\n        type BlockingData = {blocking_data};\n    }}\n\n    impl sealed::{trait_name} for crate::events::{name} {{\n        type BlockingBuilt = {blocking_data};\n\n        fn blocking(\n            data: {data},\n            {runtime}: &crate::connection::BlockingRuntime,\n        ) -> {blocking_data} {{\n            {blocking}\n        }}\n    }}\n"
                );
            }
        }
    }

    /// `marker`'s struct, and its impls of this listener's traits.
    fn marker_text(&self, marker: &Marker) -> String {
        let (trait_name, name) = (&self.trait_name, &marker.name);
        let mut text = format!(
            "\n{}#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]\npub struct {name};\n",
            marker.doc
        );
        let warn = marker.warning.as_ref().map_or_else(String::new, |warning| {
            format!("\n    fn warn() {{\n        {warning}\n    }}\n")
        });
        let constants = format!(
            "    const EVENT: {} = {}::{};\n    const NAME: &'static str = {:?};\n{warn}",
            self.event_type, self.event_type, marker.variant, marker.event
        );
        if self.opening {
            text.push_str(&self.opening_impls(marker, &constants));
            return text;
        }
        if !self.published {
            let _ = write!(
                text,
                "\nimpl {trait_name} for {name} {{\n    type Data = {};\n}}\n\nimpl sealed::{trait_name} for {name} {{\n{constants}}}\n",
                marker.payload
            );
            return text;
        }
        let handle = &self.handle;
        let payload = &marker.payload;
        let id_type = &self.id_type;
        let (data, build) = match &marker.builds {
            Some(built) => (
                format!("crate::{}", built.type_name),
                format!(
                    "let payload: {payload} = ::serde_json::from_value(data).map_err(crate::Error::shape)?;\n        Ok(crate::{} {{ host: host.reached(payload.{}){} }})",
                    built.type_name,
                    built.id_field,
                    built
                        .holder
                        .as_ref()
                        .map_or_else(String::new, |holder| format!(
                            ", {holder}: crate::{handle} {{ host: host.clone() }}"
                        ))
                ),
            ),
            None => (
                payload.clone(),
                "::serde_json::from_value(data).map_err(crate::Error::shape)".to_owned(),
            ),
        };
        let unused = if marker.builds.is_some() {
            "host"
        } else {
            "_host"
        };
        let _ = write!(
            text,
            "\nimpl {trait_name} for {name} {{\n    type Data = {data};\n}}\n\nimpl sealed::{trait_name} for {name} {{\n{constants}\n    type Built = {data};\n\n    fn build({unused}: &crate::host::Host<{id_type}>, data: ::serde_json::Value) -> Result<{data}, crate::Error> {{\n        {build}\n    }}\n}}\n"
        );
        text
    }

    /// `marker`'s impls of this listener's traits when one of its events opens
    /// a value: the marker sends the call, and the opening event's builds the
    /// value with its own stream.
    fn opening_impls(&self, marker: &Marker, constants: &str) -> String {
        let (trait_name, name, payload) = (&self.trait_name, &marker.name, &marker.payload);
        let params = &self.params;
        let method = &self.method;
        let id_type = &self.id_type;
        let (data, listen) = match &marker.opens {
            Some(value) => {
                let value_name = &value.type_name;
                let idents = value.fields.iter().fold(String::new(), |mut text, field| {
                    let _ = write!(text, "{0}: opened.{0}, ", field.ident);
                    text
                });
                let own = value.events.iter().fold(String::new(), |mut text, event| {
                    let _ = write!(text, "{:?}, ", event.event);
                    text
                });
                (
                    format!("crate::{value_name}"),
                    format!(
                        "let opens = crate::event_stream::Opens {{ opener: Self::NAME, namespace: {:?}, id: {:?}, events: &[{own}] }};\n        host.listen_opening({method:?}, params, opens, |opened: {payload}, events| crate::{value_name} {{ {idents}events }})",
                        value.namespace, value.id
                    ),
                )
            }
            None => (
                payload.clone(),
                format!("host.listen({method:?}, params, Self::NAME)"),
            ),
        };
        format!(
            "\nimpl {trait_name} for {name} {{\n    type Data = {data};\n}}\n\nimpl sealed::{trait_name} for {name} {{\n{constants}\n    type Built = {data};\n\n    fn listen(host: &crate::host::Host<{id_type}>, params: {params}) -> crate::EventStream<{data}> {{\n        {listen}\n    }}\n}}\n"
        )
    }
}

#[cfg(test)]
mod tests;
