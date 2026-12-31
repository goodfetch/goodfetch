//! Daemon group call routing, Run/Session ID fast-path extraction, placement
//! hint extraction, trace-context propagation, and streaming ownership guards
//! (ADRs 0055, 0056, 0132 and 0140).

use std::borrow::Cow;
use std::sync::Arc;

use goodfetch_protocol::connection::Form;
use goodfetch_protocol::group::PlacementRequest;
use goodfetch_protocol::jsonrpc::{RequestId, TraceContext};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::session_source::SessionSource;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use super::super::{Line, cancelled_by_client, failure_line, record};
use super::{CallOrigin, Dispatch, trace_for};
use crate::composition::{
    CallChannels, CallStream, Closing, ConnectionContext, Handler, RunOfCall,
};
use crate::engine_context::{ForwardedCall, GroupRouter, RoutedCall};
use crate::trace;

/// Deserializes a JSON string as `Some(Cow<'de, str>)` without allocating on
/// unescaped strings, while cleanly consuming and ignoring any non-string JSON
/// value (`null`, bool, number, array, object) so `MapAccess` stays synchronized.
struct StrOrIgnore<'de>(Option<Cow<'de, str>>);

impl<'de> serde::Deserialize<'de> for StrOrIgnore<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};

        struct StrOrIgnoreVisitor;
        impl<'de> Visitor<'de> for StrOrIgnoreVisitor {
            type Value = Option<Cow<'de, str>>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E> {
                Ok(Some(Cow::Borrowed(value)))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(Some(Cow::Owned(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(Some(Cow::Owned(value)))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }

        deserializer.deserialize_any(StrOrIgnoreVisitor).map(Self)
    }
}

/// Two optional borrowed/owned top-level string fields extracted by
/// [`extract_two_string_fields`].
struct TwoStringFields<'de> {
    primary: Option<Cow<'de, str>>,
    secondary: Option<Cow<'de, str>>,
}

/// Zero-copy top-level scan of raw JSON object `text` for two named string
/// fields without allocating a `serde_json::Value` tree or counting
/// `MessageDecodes` (E1).
fn extract_two_string_fields<'de>(
    text: &'de str,
    primary_key: &'static str,
    secondary_key: &'static str,
) -> Option<TwoStringFields<'de>> {
    use serde::Deserializer as _;
    use serde::de::{IgnoredAny, MapAccess, Visitor};

    struct TwoFieldVisitor {
        primary_key: &'static str,
        secondary_key: &'static str,
    }
    impl<'de> Visitor<'de> for TwoFieldVisitor {
        type Value = TwoStringFields<'de>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut primary = None;
            let mut secondary = None;
            while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                if key == self.primary_key {
                    primary = map.next_value::<StrOrIgnore<'de>>()?.0;
                } else if key == self.secondary_key {
                    secondary = map.next_value::<StrOrIgnore<'de>>()?.0;
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(TwoStringFields { primary, secondary })
        }
    }

    let mut de = serde_json::Deserializer::from_str(text);
    de.deserialize_map(TwoFieldVisitor {
        primary_key,
        secondary_key,
    })
    .ok()
}

/// Zero-copy top-level scan of raw JSON `params` for `"run_id"`, falling back
/// to `"export_id"` resolved through `runs_of_calls` (covering `export.stream`,
/// `export.save_as`, and `static_export.save_as`), without allocating a
/// `serde_json::Value` tree or counting `MessageDecodes` (E1).
pub(super) fn extract_streaming_run_id_fast(
    params: Option<&str>,
    runs_of_calls: &[Arc<dyn RunOfCall>],
) -> Option<RunId> {
    let text = params?;
    let TwoStringFields {
        primary: raw_run,
        secondary: raw_export,
    } = extract_two_string_fields(text, "run_id", "export_id")?;
    if let Some(raw) = raw_run
        && let Ok(run_id) = RunId::parse(&raw)
    {
        return Some(run_id);
    }
    let export_id = raw_export?;
    runs_of_calls
        .iter()
        .find_map(|runs| runs.export_run(&export_id))
}

/// Zero-copy top-level scan of raw JSON `params` for `"run_id"`, falling back
/// to `"session_id"` resolved through `runs_of_calls`, without allocating a
/// `serde_json::Value` tree or counting `MessageDecodes` (E1).
pub(super) fn extract_run_id_or_session_fast(
    params: Option<&str>,
    runs_of_calls: &[Arc<dyn RunOfCall>],
) -> Option<RunId> {
    let text = params?;
    let TwoStringFields {
        primary: raw_run,
        secondary: raw_session,
    } = extract_two_string_fields(text, "run_id", "session_id")?;
    if let Some(raw) = raw_run
        && let Ok(run_id) = RunId::parse(&raw)
    {
        return Some(run_id);
    }
    let session = raw_session?;
    runs_of_calls
        .iter()
        .find_map(|runs| runs.session_run(&session))
}

/// Zero-copy top-level scan of raw JSON `params` for `"run_id"` and `"runs"`
/// entries (used by `dataset.query` and `record.search`) without allocating a
/// `serde_json::Value` tree or counting `MessageDecodes` (E1).
pub(super) fn extract_run_ids_fast(params: Option<&str>) -> Vec<RunId> {
    use serde::Deserializer as _;
    use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};

    struct RunsSeqVisitor<'a>(&'a mut Vec<RunId>);
    impl<'de> Visitor<'de> for RunsSeqVisitor<'_> {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an array of run IDs")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while let Some(item) = seq.next_element::<Option<String>>()? {
                if let Some(raw) = item
                    && let Ok(run_id) = RunId::parse(&raw)
                {
                    self.0.push(run_id);
                }
            }
            Ok(())
        }
    }

    struct RunsField<'a>(&'a mut Vec<RunId>);
    impl<'de> serde::de::DeserializeSeed<'de> for RunsField<'_> {
        type Value = ();

        fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
            de.deserialize_seq(RunsSeqVisitor(self.0))
        }
    }

    struct RunIdsVisitor;
    impl<'de> Visitor<'de> for RunIdsVisitor {
        type Value = Vec<RunId>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut found = Vec::new();
            while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                if key == "run_id" {
                    if let Ok(Some(raw)) = map.next_value::<Option<String>>()
                        && let Ok(run_id) = RunId::parse(&raw)
                    {
                        found.push(run_id);
                    }
                } else if key == "runs" {
                    let _ = map.next_value_seed(RunsField(&mut found));
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(found)
        }
    }

    let Some(text) = params else {
        return Vec::new();
    };
    let mut de = serde_json::Deserializer::from_str(text);
    de.deserialize_map(RunIdsVisitor).unwrap_or_default()
}

#[derive(serde::Deserialize, Default)]
struct RawTraceContext {
    #[serde(default)]
    traceparent: Option<String>,
    #[serde(default)]
    tracestate: Option<String>,
    #[serde(default)]
    form: Option<Form>,
    #[serde(default)]
    acting_for_model: bool,
}

#[derive(serde::Deserialize, Default)]
struct RawMetaOnly {
    #[serde(rename = "_meta", default)]
    meta: Option<RawTraceContext>,
}

pub(super) fn inject_trace_meta(params_raw: Option<&str>, context: &TraceContext) -> String {
    let mut obj = params_raw
        .and_then(|raw| serde_json::from_str::<Map<String, Value>>(raw).ok())
        .unwrap_or_default();
    let meta = obj
        .entry(goodfetch_protocol::jsonrpc::META.to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(meta_obj) = meta {
        match &context.traceparent {
            Some(tp) => {
                meta_obj.insert("traceparent".to_owned(), Value::String(tp.clone()));
            }
            None => {
                meta_obj.remove("traceparent");
            }
        }
        match &context.tracestate {
            Some(ts) => {
                meta_obj.insert("tracestate".to_owned(), Value::String(ts.clone()));
            }
            None => {
                meta_obj.remove("tracestate");
            }
        }
    }
    serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".to_owned())
}

/// Extracts placement hints (`group_member` pin, `session.source`,
/// `egress.local_addresses`, required browsers and plugins) from a
/// start/resume call's raw JSON params.
pub(super) fn extract_placement_request(
    params: Option<&str>,
    connection_settings: Option<&Map<String, Value>>,
    receiving_member: String,
) -> PlacementRequest {
    #[derive(serde::Deserialize, Default)]
    struct RawHint {
        #[serde(default)]
        group_member: Option<String>,
        #[serde(default)]
        settings: Map<String, Value>,
    }

    let hint = params
        .and_then(|text| serde_json::from_str::<RawHint>(text).ok())
        .unwrap_or_default();
    let session_source = setting_value(&hint.settings, connection_settings, "session", "source")
        .and_then(|v| serde_json::from_value::<SessionSource>(v.clone()).ok());
    let session_sources = lookup_session_pool_sources(&hint.settings, connection_settings)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value::<SessionSource>(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    let required_local_addresses = setting_value(
        &hint.settings,
        connection_settings,
        "egress",
        "local_addresses",
    )
    .and_then(Value::as_array)
    .map(|items| {
        items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    })
    .unwrap_or_default();
    let mut required_browsers = Vec::new();
    if let Some(exe) = setting_value(
        &hint.settings,
        connection_settings,
        "browser",
        "executable_path",
    )
    .and_then(Value::as_str)
    {
        let lower = exe.to_ascii_lowercase();
        for name in ["chrome", "chromium", "edge", "brave", "firefox", "safari"] {
            if lower.contains(name) {
                required_browsers.push(name.to_owned());
            }
        }
    }
    let required_plugins = setting_value(&hint.settings, connection_settings, "plugins", "enabled")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    PlacementRequest {
        receiving_member,
        group_member: hint.group_member,
        session_source,
        session_sources,
        required_browsers,
        required_plugins,
        required_local_addresses,
        ..PlacementRequest::default()
    }
}

fn lookup_session_pool_sources<'a>(
    run: &'a Map<String, Value>,
    connection: Option<&'a Map<String, Value>>,
) -> Option<&'a Value> {
    let lookup = |map: &'a Map<String, Value>| {
        map.get("session.pool.sources")
            .or_else(|| map.get("session.pool").and_then(|v| v.get("sources")))
            .or_else(|| {
                map.get("session").and_then(Value::as_object).and_then(|s| {
                    s.get("pool.sources")
                        .or_else(|| s.get("pool").and_then(|p| p.get("sources")))
                })
            })
    };
    lookup(run).or_else(|| connection.and_then(lookup))
}

#[expect(
    clippy::too_many_arguments,
    reason = "group-routing dispatch helper carrying trace spans and local fallback"
)]
pub(super) async fn route_or_run_locally(
    router: Arc<dyn GroupRouter>,
    mut forwarded: ForwardedCall,
    run_id: Option<RunId>,
    placement: Option<PlacementRequest>,
    dispatch: &Dispatch,
    connection: Arc<ConnectionContext>,
    handler: &Handler,
    id: &RequestId,
    token: &CancellationToken,
    params_raw: Option<&str>,
    closing: Option<&Closing>,
    form: Form,
    fallback_trace: Option<&TraceContext>,
) -> Line {
    let operation = handler.operation();
    let ids: trace::Ids<'_> = [run_id.as_ref().map(|r| Cow::Borrowed(r.as_str())), None];
    let raw_meta = params_raw
        .and_then(|raw| serde_json::from_str::<RawMetaOnly>(raw).ok())
        .and_then(|m| m.meta);
    let mut effective_form = form;
    if let Some(ref meta) = raw_meta {
        if meta.acting_for_model {
            forwarded.acting_for_model = true;
            forwarded.answers_as_a_person = false;
        }
        if let Some(override_form) = meta.form {
            forwarded.form = override_form;
            effective_form = override_form;
        }
    }
    let incoming_meta = raw_meta.map(|m| TraceContext {
        traceparent: m.traceparent,
        tracestate: m.tracestate,
    });
    let effective_meta = trace_for(incoming_meta.as_ref(), fallback_trace);
    let server_span = trace::server_span(operation.name, id, &ids, effective_meta);
    let client_span = server_span.in_scope(|| trace::client_span(operation.name));
    if let Some(sent_ctx) = trace::sent(&client_span) {
        forwarded.params_raw = Some(inject_trace_meta(
            forwarded.params_raw.as_deref(),
            &sent_ctx,
        ));
    } else if incoming_meta.is_none()
        && let Some(fallback) = fallback_trace
    {
        forwarded.params_raw = Some(inject_trace_meta(forwarded.params_raw.as_deref(), fallback));
    }
    let call_future = router
        .route_unary(forwarded, run_id, placement)
        .instrument(client_span)
        .instrument(server_span);
    let outcome = if operation.cancellable {
        tokio::select! {
            biased;
            outcome = call_future => outcome,
            () = token.cancelled() => Err(closing
                .and_then(Closing::error)
                .unwrap_or_else(cancelled_by_client)),
        }
    } else {
        call_future.await
    };
    match outcome {
        Ok(RoutedCall::Forwarded(bytes)) => {
            record(operation.name, None);
            Line::copying(bytes)
        }
        Ok(RoutedCall::Local) => {
            let origin = CallOrigin::GroupLocal {
                connection,
                fallback_trace,
            };
            match dispatch
                .start_call(handler, id, token, params_raw, origin)
                .await
            {
                Ok(started) => {
                    let local_form = started.form.unwrap_or(effective_form);
                    started
                        .into_line(operation.name, id, token, closing, local_form)
                        .await
                        .into()
                }
                Err(error) => {
                    record(operation.name, Some(error.code()));
                    failure_line(Some(id.clone()), &error, effective_form).into()
                }
            }
        }
        Err(error) => {
            record(operation.name, Some(error.code()));
            failure_line(Some(id.clone()), &error, effective_form).into()
        }
    }
}

pub(super) struct StreamingGuardCall {
    pub(super) router: Arc<dyn GroupRouter>,
    pub(super) run_id: RunId,
    pub(super) stream: CallStream,
    pub(super) dispatch: Arc<Dispatch>,
    pub(super) connection: Arc<ConnectionContext>,
    pub(super) handler: Handler,
    pub(super) id: RequestId,
    pub(super) token: CancellationToken,
    pub(super) params_raw: Option<String>,
    pub(super) closing: Option<Closing>,
    pub(super) form: Form,
    pub(super) fallback_trace: Option<TraceContext>,
}

pub(super) async fn verify_and_run_streaming_locally(call: StreamingGuardCall) -> Vec<u8> {
    let StreamingGuardCall {
        router,
        run_id,
        stream,
        dispatch,
        connection,
        handler,
        id,
        token,
        params_raw,
        closing,
        form,
        fallback_trace,
    } = call;
    let operation = handler.operation();
    let check = if operation.cancellable {
        tokio::select! {
            biased;
            res = router.verify_streaming_run_ownership(run_id) => res,
            () = token.cancelled() => Err(closing
                .as_ref()
                .and_then(Closing::error)
                .unwrap_or_else(cancelled_by_client)),
        }
    } else {
        router.verify_streaming_run_ownership(run_id).await
    };
    if let Err(error) = check {
        record(operation.name, Some(error.code()));
        return failure_line(Some(id), &error, form);
    }
    let origin = CallOrigin::Client {
        connection: &connection,
        closing: closing.as_ref(),
        fallback_trace: fallback_trace.as_ref(),
        channels: Some(CallChannels::new(Some(stream), None)),
    };
    match dispatch
        .start_call(&handler, &id, &token, params_raw.as_deref(), origin)
        .await
    {
        Ok(started) => {
            let call_form = started.form.unwrap_or(form);
            started
                .into_line(operation.name, &id, &token, closing.as_ref(), call_form)
                .await
        }
        Err(error) => {
            record(operation.name, Some(error.code()));
            failure_line(Some(id), &error, form)
        }
    }
}

fn setting_value<'a>(
    run: &'a Map<String, Value>,
    connection: Option<&'a Map<String, Value>>,
    section: &str,
    key: &str,
) -> Option<&'a Value> {
    let dotted = format!("{section}.{key}");
    let lookup = |map: &'a Map<String, Value>| {
        map.get(&dotted).or_else(|| {
            map.get(section)
                .and_then(Value::as_object)
                .and_then(|s| s.get(key))
        })
    };
    lookup(run).or_else(|| connection.and_then(lookup))
}
