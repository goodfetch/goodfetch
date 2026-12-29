//! A handle's listener in the Python handles (ADR 0081): the map that
//! names each event by its wire name under Playwright's name, with the
//! model of what its listener gets, and the `on` member, overloaded once
//! per type its listener gets when there are several, that registers a
//! listener and returns its `Subscription`. A page's events come on its
//! `on` call; a Session's, which the engine publishes on its event stream,
//! on the Connection's own Subscription, and a payload that opened a handle
//! reaches the listener as that handle. TypeScript's `listeners.rs` is its
//! twin.

use std::fmt::Write as _;

use anyhow::{Context as _, Result, bail};
use goodfetch_protocol::connection::Form;

use super::super::super::Method;
use super::super::super::handles::{Handle, Listened, Listener, OpenListener, Opens};
use super::super::super::layer::Layer;
use super::super::super::naming::{pascal, snake};
use super::super::{deprecated_decorator, docstring, warnings};
use super::{ASYNC, Imports, Mode, WARN_ENTRY, Wrapped, annotation, wrapped};

/// The name of the map that names each of a handle's events: `_PAGE_EVENTS`
/// for `page`.
fn events_constant(namespace: &str) -> String {
    format!("_{}_EVENTS", snake(namespace).to_uppercase())
}

/// The name of the map that names each opened value a handle's `on` builds
/// in `mode`: `_ASYNC_PAGE_EVENTS_OPENS` or `_PAGE_EVENTS_OPENS` for `page`.
fn opens_constant(handle: &Handle<'_>, mode: Mode) -> String {
    let prefix = if mode.prefix == ASYNC.prefix {
        "ASYNC_"
    } else {
        ""
    };
    format!(
        "_{prefix}{}_EVENTS_OPENS",
        snake(handle.namespace).to_uppercase()
    )
}

/// What `handle`'s listener writes before its classes in `mode`, if it has
/// one whose events come on its own call: the shared event maps (in async
/// mode, which comes first), each opened value's class in `mode`, and the
/// map of opened values for `mode`.
pub(super) fn declarations(
    layer: &Layer,
    handle: &Handle<'_>,
    mode: Mode,
    imports: &mut Imports,
) -> Result<String> {
    let Some(listener) = &handle.listener else {
        return Ok(String::new());
    };
    let mut text = String::new();
    for listened in &listener.events {
        if let Some(opens) = &listened.opens {
            if mode.prefix == ASYNC.prefix {
                text.push_str(&opened_events_map(opens, imports));
            }
            text.push_str(&opened_class(
                layer, handle, listened, opens, mode, imports,
            )?);
        }
    }
    if mode.prefix == ASYNC.prefix {
        imports.base_model = true;
        imports.generated.insert("models");
        let _ = write!(
            text,
            "\n\n{}: dict[str, tuple[str, str]] = {{\n",
            events_constant(handle.namespace)
        );
        for listened in &listener.events {
            let _ = writeln!(
                text,
                "    {:?}: ({:?}, {:?}),",
                listened.spelled(Form::Python),
                listened.wire,
                listened.payload
            );
        }
        let _ = writeln!(
            text,
            "}}\n\"\"\"Each event `{}` listens to, under Playwright's name (ADR 0081): its name on the wire, and the model name of what its listener gets.\"\"\"",
            listener.operation.name
        );
    }
    text.push_str(&opens_map(handle, listener, mode, imports));
    Ok(text)
}

/// The shared map of an opened value's own events, under Playwright's names:
/// each entry maps to the full wire event name and its payload model.
fn opened_events_map(opens: &Opens, imports: &mut Imports) -> String {
    imports.base_model = true;
    imports.generated.insert("models");
    let value = pascal(&opens.namespace);
    let constant = events_constant(&opens.namespace);
    let mut text = format!("\n\n{constant}: dict[str, tuple[str, str]] = {{\n");
    for own in &opens.events {
        let _ = writeln!(
            text,
            "    {:?}: (\"{}.{}\", {:?}),",
            own.spelled(Form::Python),
            opens.namespace,
            own.wire,
            own.payload
        );
    }
    let _ = writeln!(
        text,
        "}}\n\"\"\"Each event a `{value}` listens to with `on`, under Playwright's name (ADR 0081): its name as the engine names it, and the model name of what its listener gets.\"\"\""
    );
    text
}

/// The class of the value `listened` opens in `mode` (ADR 0081): its
/// opening payload's fields as properties, and its own `on`, overloaded
/// once per payload model.
fn opened_class(
    layer: &Layer,
    handle: &Handle<'_>,
    listened: &Listened,
    opens: &Opens,
    mode: Mode,
    imports: &mut Imports,
) -> Result<String> {
    let class = format!("{}{}", mode.prefix, pascal(&opens.namespace));
    let parent = format!("{}{}", mode.prefix, pascal(handle.namespace));
    let events_type = if mode.prefix == ASYNC.prefix {
        "AsyncOpenedEvents"
    } else {
        "OpenedEvents"
    };
    let listens = if mode.prefix == ASYNC.prefix {
        "AsyncListener"
    } else {
        "Listener"
    };
    imports
        .handle
        .extend([events_type, listens, "Subscription"]);
    imports.markers.insert(WARN_ENTRY);
    let payload_model = imports.model(&listened.payload);
    let schema = layer.definitions.get(&listened.payload).with_context(|| {
        format!(
            "event `{}`: the bundle has no type `{}`",
            listened.wire, listened.payload
        )
    })?;
    let mut text = format!("\n\nclass {class}:\n");
    text.push_str(&docstring(
        "    ",
        &format!(
            "What a `{parent}`'s `{}` listener gets (ADR 0081). {}\n\nIts own events come on the `{parent}`'s `on` call that opened it, until that call ends.",
            listened.spelled(Form::Python),
            listened.description
        ),
        listened.stability,
        listened.deprecated.as_ref(),
    ));
    let _ = write!(
        text,
        "\n    def __init__(self, payload: {payload_model}, events: {events_type}) -> None:\n        \"\"\"Takes the opening payload and its own events; a program never constructs one.\"\"\"\n        self._payload = payload\n        self._events = events\n"
    );
    for (name, description) in &opens.fields {
        let property = &schema["properties"][name];
        let Some(returns) = annotation(property, &layer.definitions, imports) else {
            bail!(
                "event `{}`: no Python annotation for `{}`'s `{name}`",
                listened.wire,
                listened.payload
            );
        };
        let _ = writeln!(text, "\n    @property\n    def {name}(self) -> {returns}:");
        text.push_str(&docstring(
            "        ",
            description,
            listened.stability,
            None,
        ));
        let _ = writeln!(text, "        return self._payload.{name}");
    }
    text.push('\n');
    imports.typing.insert("Literal");
    let groups = by_gets(&opens.events, |own| imports.model(&own.payload));
    if let [(got, names)] = groups.as_slice() {
        let _ = writeln!(
            text,
            "    def on(self, event: Literal[{}], listener: {listens}[{got}]) -> Subscription:",
            names.join(", ")
        );
    } else {
        imports.typing.extend(["Any", "overload"]);
        for (got, names) in &groups {
            let _ = write!(
                text,
                "    @overload\n    def on(self, event: Literal[{}], listener: {listens}[{got}]) -> Subscription: ...\n\n",
                names.join(", ")
            );
        }
        let _ = writeln!(
            text,
            "    def on(self, event: str, listener: {listens}[Any]) -> Subscription:"
        );
    }
    text.push_str(&docstring(
        "        ",
        &format!(
            "Registers `listener` for one of its own events (ADR 0081), which it gets one at a time, in order, each awaited before the next, until the `Subscription` returned closes or the call that opened it ends; one that throws is removed, and the next call on the `{parent}` raises `listener_failed`.\n\n{}",
            event_list(&opens.events)
        ),
        listened.stability,
        listened.deprecated.as_ref(),
    ));
    let _ = writeln!(
        text,
        "        listened, payload_name = {}[event]\n        payload: type[BaseModel] = getattr(models, payload_name)\n        warn_entry(listened, EXPERIMENTAL_EVENTS, DEPRECATED_EVENTS)\n        return self._events.listen(listened, payload, listener)",
        events_constant(&opens.namespace),
    );
    Ok(text)
}

/// The map of opened values a handle's `on` builds in `mode`; empty when no
/// event opens one.
fn opens_map(
    handle: &Handle<'_>,
    listener: &Listener<'_>,
    mode: Mode,
    imports: &mut Imports,
) -> String {
    let opened = listener
        .events
        .iter()
        .filter_map(|listened| Some((listened, listened.opens.as_ref()?)))
        .collect::<Vec<_>>();
    if opened.is_empty() {
        return String::new();
    }
    let opens_type = if mode.prefix == ASYNC.prefix {
        "AsyncOpens"
    } else {
        "Opens"
    };
    imports.handle.insert(opens_type);
    imports.typing.insert("Any");
    let constant = opens_constant(handle, mode);
    let mut text = format!("\n\n{constant}: dict[str, {opens_type}[Any, Any]] = {{\n");
    for (listened, opens) in opened {
        let _ = writeln!(
            text,
            "    {:?}: {opens_type}({:?}, {:?}, {}{}),",
            listened.spelled(Form::Python),
            opens.namespace,
            opens.id,
            mode.prefix,
            pascal(&opens.namespace),
        );
    }
    let _ = writeln!(
        text,
        "}}\n\"\"\"Each event of `{}` that opens a value in `{}{}`, and the namespace and ID its own events name it by (ADR 0081).\"\"\"",
        listener.operation.name,
        mode.prefix,
        pascal(handle.namespace)
    );
    text
}

/// A handle's `on` in `mode` (ADR 0081), if it has a listener: the method
/// that warns of the markers of the event listened to, once per process
/// (ADR 0030), registers `listener` and returns the `Subscription` that
/// removes it, overloaded once per type its listener gets when there are
/// several.
pub(super) fn member(
    layer: &Layer,
    handle: &Handle<'_>,
    mode: Mode,
    imports: &mut Imports,
) -> Result<String> {
    if let Some(listener) = &handle.listener {
        let (method, event) = head(layer, listener, mode, imports)?;
        let mut text = method.source;
        imports.markers.insert(WARN_ENTRY);
        let opens = if listener.opens() {
            format!(", {}.get(event)", opens_constant(handle, mode))
        } else {
            String::new()
        };
        let _ = writeln!(
            text,
            "        listened, payload_name = {}[event]\n        payload: type[BaseModel] = getattr(models, payload_name)\n        warn_entry(f\"{namespace}.{{listened}}\", EXPERIMENTAL_EVENTS, DEPRECATED_EVENTS)\n        return self._host.listen({:?}, {}({}=self._host.id, {}={event}(listened)), f\"{}.{{listened}}\", payload, listener{opens})",
            events_constant(handle.namespace),
            listener.operation.name,
            imports.model(&listener.operation.params.0),
            handle.id.param,
            listener.param,
            handle.namespace,
            namespace = handle.namespace,
        );
        return Ok(text);
    }
    if let Some(listener) = &handle.published_listener {
        return published_member(layer, handle, listener, mode, imports);
    }
    if let Some(open) = &handle.open_listener {
        return open_listener_member(layer, handle, open, mode, imports);
    }
    Ok(String::new())
}

/// A handle's `on` whose events the engine publishes on its event stream
/// (ADR 0081): it warns of the markers of the event listened to, once per
/// process (ADR 0030), registers `listener` on the Connection's own
/// Subscription for the events whose payload names the handle, sends the
/// call that arms it, and returns the `Subscription` that removes it. A
/// payload an opener
/// of another handle answers reaches the listener as that handle, built in
/// `mode`.
fn published_member(
    layer: &Layer,
    handle: &Handle<'_>,
    listener: &Listener<'_>,
    mode: Mode,
    imports: &mut Imports,
) -> Result<String> {
    let (method, event) = head(layer, listener, mode, imports)?;
    let mut text = method.source;
    let operation = listener.operation;
    let params = imports.model(&operation.params.0);
    let Some((last, others)) = listener.events.split_last() else {
        bail!(
            "operation `{}`: a listener listens to at least one event (ADR 0081)",
            operation.name
        );
    };
    imports.markers.insert(WARN_ENTRY);
    let listen = |listened: &Listened, indent: &str, imports: &mut Imports| {
        let heard = listened.builds.map_or_else(
            || "listener".to_owned(),
            |namespace| {
                // A value that holds the listening handle is built with it
                // (ADR 0078), as a Session's page is.
                let held = if listened.holds { ", self" } else { "" };
                format!(
                    "lambda opened: listener({}{}(self._host.child(opened.{namespace}_id){held}))",
                    mode.prefix,
                    pascal(namespace)
                )
            },
        );
        format!(
            "{indent}warn_entry(\"{}.{}\", EXPERIMENTAL_EVENTS, DEPRECATED_EVENTS)\n{indent}return self._host.listen_published({:?}, {params}({id}=self._host.id, {}={event}({:?})), \"{}.{}\", {id:?}, {}, {heard})",
            handle.namespace,
            listened.wire,
            operation.name,
            listener.param,
            listened.wire,
            handle.namespace,
            listened.wire,
            imports.model(&listened.payload),
            id = handle.id.param,
        )
    };
    for listened in others {
        let _ = writeln!(
            text,
            "        if event == {:?}:\n{}",
            listened.spelled(Form::Python),
            listen(listened, "            ", imports)
        );
    }
    let _ = writeln!(text, "{}", listen(last, "        ", imports));
    Ok(text)
}

/// What a listener gets of `listened` in `mode`: the handle or value its
/// payload opened, or its payload.
fn gets(listened: &Listened, mode: Mode, imports: &mut Imports) -> String {
    match (listened.builds, &listened.opens) {
        (Some(namespace), _) => format!("{}{}", mode.prefix, pascal(namespace)),
        (None, Some(opens)) => format!("{}{}", mode.prefix, pascal(&opens.namespace)),
        (None, None) => imports.model(&listened.payload),
    }
}

pub(in crate::codegen) fn listener_declaration(
    layer: &Layer,
    listener: &Listener<'_>,
) -> Result<String> {
    let (method, _) = head(layer, listener, ASYNC, &mut Imports::default())?;
    Ok(method.declaration)
}

pub(in crate::codegen) fn open_listener_declaration(
    layer: &Layer,
    open: &OpenListener<'_>,
) -> Result<String> {
    let mut imports = Imports::default();
    let payload_type = open_payload_annotation(layer, open, &mut imports)?;
    Ok(format!(
        "def on(self, {}: str, listener: AsyncListener[{payload_type}]) -> Subscription",
        open.param
    ))
}

fn open_payload_annotation(
    layer: &Layer,
    open: &OpenListener<'_>,
    imports: &mut Imports,
) -> Result<String> {
    let property = layer
        .definitions
        .get(&open.event.payload.0)
        .map(|schema| &schema["properties"][&open.unwrap_field])
        .with_context(|| {
            format!(
                "operation `{}`: event `{}` payload `{}` is missing from the bundle",
                open.operation.name, open.event.name, open.event.payload.0
            )
        })?;
    annotation(property, &layer.definitions, imports).with_context(|| {
        format!(
            "operation `{}`: no Python annotation for `{}`'s `{}`",
            open.operation.name, open.event.payload.0, open.unwrap_field
        )
    })
}

/// A handle's `on` for an open string-named event (such as raw CDP events on
/// `CDPSession`, ADR 0085): warns of the operation's and event's markers,
/// registers `listener` receiving the event's raw JSON params, and returns
/// the `Subscription` that removes it.
fn open_listener_member(
    layer: &Layer,
    handle: &Handle<'_>,
    open: &OpenListener<'_>,
    mode: Mode,
    imports: &mut Imports,
) -> Result<String> {
    let operation = open.operation;
    let payload_type = open_payload_annotation(layer, open, imports)?;
    let listens = if mode.prefix == ASYNC.prefix {
        "AsyncListener"
    } else {
        "Listener"
    };
    imports
        .handle
        .extend(["AsyncListener", "Listener", "Subscription"]);
    imports.markers.insert(WARN_ENTRY);
    let params_model = imports.model(&operation.params.0);
    let payload_model = imports.model(&open.event.payload.0);
    let mut text = String::new();
    if let Some(deprecated) = &operation.deprecated {
        imports.deprecated = true;
        text.push_str(&deprecated_decorator(deprecated));
    }
    let _ = writeln!(
        text,
        "    def on(self, {}: str, listener: {listens}[{payload_type}]) -> Subscription:",
        open.param
    );
    text.push_str(&docstring(
        "        ",
        &operation.description,
        operation.stability,
        operation.deprecated.as_ref(),
    ));
    text.push_str(&warnings(
        &operation.name,
        operation.stability,
        operation.deprecated.as_ref(),
        &mut imports.markers,
    ));
    let (forward_ret, forward_body) = if mode.prefix == ASYNC.prefix {
        imports.collections_abc.insert("Awaitable");
        (
            "Awaitable[None] | None",
            format!("return listener(payload.{})", open.unwrap_field),
        )
    } else {
        ("None", format!("listener(payload.{})", open.unwrap_field))
    };
    let _ = write!(
        text,
        "        warn_entry({event:?}, EXPERIMENTAL_EVENTS, DEPRECATED_EVENTS)\n\n        def _forward(payload: {payload_model}) -> {forward_ret}:\n            {forward_body}\n\n        return self._host.listen({op:?}, {params_model}({id}=self._host.id, {param}={param}), {event:?}, {payload_model}, _forward)\n",
        event = open.event.name,
        op = operation.name,
        id = handle.id.param,
        param = open.param,
    );
    Ok(text)
}

/// The part of a handle's `on` both kinds of listener share: its
/// signature, one overload per type its listener gets when there are
/// several, as `gets` names each, its docstring and its markers' warnings.
/// Also the model of the event parameter's choice of strings.
fn head(
    layer: &Layer,
    listener: &Listener<'_>,
    mode: Mode,
    imports: &mut Imports,
) -> Result<(Method, String)> {
    let operation = listener.operation;
    let params = &operation.params.0;
    let Some(Wrapped { model: event, .. }) = layer.definitions.get(params).and_then(|schema| {
        wrapped(
            &schema["properties"][&listener.param],
            layer,
            imports,
            |_| true,
        )
    }) else {
        bail!(
            "operation `{}`: the Python handles take the event listened to as one of a choice of strings, but its parameter `{}` is not one (ADR 0081)",
            operation.name,
            listener.param
        );
    };
    let listens = if mode.prefix == ASYNC.prefix {
        "AsyncListener"
    } else {
        "Listener"
    };
    imports.typing.insert("Literal");
    imports
        .handle
        .extend(["AsyncListener", "Listener", "Subscription"]);
    let mut text = String::new();
    let decorator = operation
        .deprecated
        .as_ref()
        .map_or_else(String::new, |deprecated| {
            imports.deprecated = true;
            deprecated_decorator(deprecated)
        });
    let groups = by_gets(&listener.events, |listened| gets(listened, mode, imports));
    let declaration = if let [(got, names)] = groups.as_slice() {
        let signature = format!(
            "def on(self, event: Literal[{}], listener: {listens}[{got}]) -> Subscription",
            names.join(", ")
        );
        let _ = writeln!(text, "{decorator}    {signature}:");
        signature
    } else {
        imports.typing.extend(["Any", "overload"]);
        // PEP 702 marks each overload, after its `@overload`.
        for (got, names) in &groups {
            let _ = write!(
                text,
                "    @overload\n{decorator}    def on(self, event: Literal[{}], listener: {listens}[{got}]) -> Subscription: ...\n\n",
                names.join(", ")
            );
        }
        // Only overloads are callable. Keep the broad implementation
        // signature out of the public reference.
        let overloads = text.trim().replace("\n    ", "\n");
        let _ = writeln!(
            text,
            "    def on(self, event: str, listener: {listens}[Any]) -> Subscription:"
        );
        overloads
    };
    text.push_str(&docstring(
        "        ",
        &format!(
            "{}\n\n{}",
            operation.description,
            event_list(&listener.events)
        ),
        operation.stability,
        operation.deprecated.as_ref(),
    ));
    text.push_str(&warnings(
        &operation.name,
        operation.stability,
        operation.deprecated.as_ref(),
        &mut imports.markers,
    ));
    Ok((
        Method {
            declaration,
            source: text,
        },
        event,
    ))
}

/// `events` by what their listener gets, as `gets` names it, in the order
/// each first appears, each event under Playwright's name, quoted.
fn by_gets(
    events: &[Listened],
    mut gets: impl FnMut(&Listened) -> String,
) -> Vec<(String, Vec<String>)> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for listened in events {
        let name = format!("{:?}", listened.spelled(Form::Python));
        let got = gets(listened);
        match groups.iter_mut().find(|(known, _)| *known == got) {
            Some((_, names)) => names.push(name),
            None => groups.push((got, vec![name])),
        }
    }
    groups
}

/// The docstring paragraph that lists `events` under Playwright's names,
/// each with its description.
fn event_list(events: &[Listened]) -> String {
    let mut text = String::from("Its events, under Playwright's names (ADR 0081):\n");
    for listened in events {
        let _ = write!(
            text,
            "\n- `{}`: {}",
            listened.spelled(Form::Python),
            listened.description.trim_end()
        );
    }
    text
}
