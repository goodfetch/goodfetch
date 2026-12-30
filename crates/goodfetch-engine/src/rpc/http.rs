//! Stateless HTTP listener RPC (`POST /v1/rpc`) and Records
//! (`GET /v1/runs/<run>/datasets/<dataset>/records`) carriage (ADRs 0027 and
//! 0140's E1).

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, OnceLock};

use futures_util::FutureExt as _;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{Form, HELLO, HelloParams, PanicEnded, Surface};
use goodfetch_protocol::foxhound_names;
use goodfetch_protocol::jsonrpc::{ProtocolFailure, RequestId, TraceContext};
use serde_json::Map;
use tokio::sync::{mpsc, oneshot};

use super::connection::{
    CallOrigin, Dispatch, MAX_IN_FLIGHT, Message, OUTGOING_LINES, Session, Told, Writing,
    collie_recipe_operation_error, engine_panicked, write_lines,
};
use super::{cancelled_by_client, failure_line, handshake, not_in_product, record};
use crate::accounts::{Carriage, Principal};
use crate::call_error::CallError;
use crate::client::Client;
use crate::composition::{
    CallNotifier, CallStream, ConnectionContext, DaemonSide, Handler, RecordsCollector,
};
use crate::crash_report;
use crate::engine_context::EngineContext;
use crate::events::{Credits, Events};
use crate::framing::decode;
use crate::log::ConnectionLog;
use crate::mask::{Masks, Scope};
use crate::product::Requested;
use crate::runs::Runs;
use crate::tasks::{OwnerKind, TaskOwner};
use crate::trace;
use crate::transition::engine::ConnectionEffect;

/// The most Records one `GET /v1/runs/<run>/datasets/<dataset>/records` answer
/// carries (ADR 0027; spec #611, issue 1525).
pub(crate) const MAX_RECORDS_PER_ANSWER: u64 = 1_000;

/// One `GET /v1/runs/<run>/datasets/<dataset>/records?from=<n>&to=<m>` request
/// handed to `rpc` by the Daemon's HTTP listener (ADR 0027; ADR 0140's E1).
pub(crate) struct HttpRecordsRequest {
    pub(crate) hello: Option<HelloParams>,
    pub(crate) run_id: goodfetch_protocol::run::RunId,
    pub(crate) dataset: String,
    pub(crate) from: u64,
    pub(crate) to: Option<u64>,
    pub(crate) fallback_trace: Option<TraceContext>,
}

/// One `POST /v1/rpc` request handed to `rpc` by the Daemon's HTTP listener
/// (ADR 0027; ADR 0140's E1): its `hello` fields from the HTTP headers, its
/// raw JSON-RPC body, and any W3C Trace Context from HTTP headers.
pub(crate) struct HttpRequest {
    pub(crate) hello: HelloParams,
    pub(crate) body: Vec<u8>,
    pub(crate) fallback_trace: Option<TraceContext>,
}

/// What HTTP status category `rpc` answered an HTTP listener request with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HttpStatus {
    /// A JSON payload (`result`, application `error`, or Records range) was produced.
    Ok,
    /// A JSON-RPC notification was accepted with no reply body.
    Accepted,
    /// The `hello` headers, JSON syntax, or JSON-RPC framing were refused.
    BadRequest,
    /// The named Run or Dataset was not found.
    NotFound,
    /// An internal server error or panic occurred while serving the request.
    InternalServerError,
    /// The Daemon is stopping and cannot accept the request.
    ServiceUnavailable,
}

/// The single answer to a `POST /v1/rpc` request.
pub(crate) struct HttpAnswer {
    pub(crate) status: HttpStatus,
    pub(crate) body: Option<Vec<u8>>,
}

/// What a Daemon's HTTP listener hands `rpc` to serve one `POST /v1/rpc`
/// request.
pub(crate) struct HttpContext {
    pub(crate) dispatch: Arc<Dispatch>,
    pub(crate) runs: Runs,
    pub(crate) events: Events,
    pub(crate) daemon: Arc<dyn DaemonSide>,
    pub(crate) exposed: bool,
    pub(crate) engine: EngineContext,
}

/// Encodes `error` as a single JSON-RPC `ErrorResponse` body for an HTTP 4xx
/// refusal, masked against every live Run's resolved values and counted once
/// on `work`. If the engine's masks were interrupted (ADR 0148), falls back to
/// a static `engine_panicked` error with no caller-provided text so neither an
/// unmasked value nor a secondary panic escapes.
pub(crate) fn http_error_bytes(
    error: &CallError,
    form: Form,
    masks: &Masks,
    work: &CountedWork,
) -> Vec<u8> {
    work.count(Row::MessageEncodes);
    let mut bytes = masks
        .apply_json_line_if_live(failure_line(None, error, form), Scope::Returned)
        .unwrap_or_else(|| {
            let safe = CallError::new(
                &goodfetch_protocol::connection::ENGINE_PANICKED,
                "The engine stopped on a bug in Goodfetch",
                &goodfetch_protocol::connection::EnginePanickedDetails {
                    ended: PanicEnded::Engine,
                    id: None,
                    crash_report: None,
                },
            );
            failure_line(None, &safe, form)
        });
    if bytes.ends_with(b"\n") {
        bytes.pop();
    }
    bytes
}

/// Validates `hello` fields carried on HTTP headers through `handshake::answer`
/// (ADRs 0027, 0030 and 0140), returning the accepted handshake or recording
/// and returning the protocol refusal error.
async fn accept_http_hello(
    dispatch: &Dispatch,
    events: &Events,
    daemon: &dyn DaemonSide,
    hello: &HelloParams,
) -> Result<handshake::Accepted, CallError> {
    match handshake::answer(&dispatch.identity, events, hello, handshake::Role::Engine) {
        Ok(accepted) => Ok(accepted),
        Err(refusal) => {
            let handover = if refusal.by_product_or_version() {
                daemon.refusing().await
            } else {
                false
            };
            let error = refusal.into_error(handover);
            record(HELLO, Some(error.code()));
            Err(error)
        }
    }
}

/// Validates `hello` fields carried on HTTP headers through `handshake::answer`
/// (ADRs 0027, 0030 and 0140), returning the protocol refusal error if rejected.
pub(crate) async fn check_http_hello(
    dispatch: &Dispatch,
    events: &Events,
    daemon: &dyn DaemonSide,
    hello: &HelloParams,
) -> Result<(), CallError> {
    accept_http_hello(dispatch, events, daemon, hello)
        .await
        .map(|_| ())
}

/// Serves one `GET /v1/runs/<run>/datasets/<dataset>/records?from=<n>&to=<m>`
/// request by dispatching `run.records` ONCE through `composition` with a
/// direct [`RecordsCollector`] stream so each Record is encoded once straight
/// into the HTTP response bytes (ADRs 0027 and 0140's E1/F2; spec #611, issue
/// 1525).
///
/// # Cancel safety
///
/// Dropping the future leaves the call's task to `owner`, which stops it.
pub(crate) async fn serve_http_records(
    context: HttpContext,
    request: HttpRecordsRequest,
    owner: &TaskOwner,
) -> HttpAnswer {
    let form = request
        .hello
        .as_ref()
        .and_then(|hello| hello.form)
        .unwrap_or(Surface::HttpListener.form());
    let metrics = context.dispatch.metrics.clone();
    let masks = context.dispatch.masks.clone();
    let work = context.dispatch.work().clone();
    let serving = serve_http_records_inner(context, request, form, owner);
    if let Ok(answer) = AssertUnwindSafe(serving).catch_unwind().await {
        answer
    } else {
        metrics.panicked(PanicEnded::Connection);
        tracing::error!(
            owner = OwnerKind::Connection.as_str(),
            crash_report = crash_report::take_written().as_deref(),
            "the task that serves an HTTP Records request panicked"
        );
        HttpAnswer {
            status: HttpStatus::InternalServerError,
            body: Some(http_error_bytes(
                &engine_panicked(&metrics),
                form,
                &masks,
                &work,
            )),
        }
    }
}

/// Fallback operation name checked against `foxhound_names::OPERATIONS` when
/// no contribution registers an HTTP Records route operation, so a Collie
/// engine answers `not_in_product` cleanly (ADR 0096).
const FALLBACK_HTTP_RECORDS_OPERATION: &str = "run.records";

#[derive(serde::Serialize)]
struct RecordsQuery<'a> {
    run_id: &'a goodfetch_protocol::run::RunId,
    dataset: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    after: Option<u64>,
    through: u64,
}

async fn resolve_http_records_setup(
    context: &HttpContext,
    hello: Option<&HelloParams>,
    form: Form,
) -> Result<(handshake::Accepted, Handler, &'static str), HttpAnswer> {
    let accepted = match hello {
        Some(hello) => {
            match accept_http_hello(
                &context.dispatch,
                &context.events,
                context.daemon.as_ref(),
                hello,
            )
            .await
            {
                Ok(accepted) => {
                    record(HELLO, None);
                    Some(accepted)
                }
                Err(error) => {
                    return Err(http_error_answer(
                        context,
                        HttpStatus::BadRequest,
                        &error,
                        form,
                    ));
                }
            }
        }
        None => None,
    };

    let operation = context
        .dispatch
        .http_records_operation
        .unwrap_or(FALLBACK_HTTP_RECORDS_OPERATION);
    let Some(handler) = context
        .dispatch
        .http_records_operation
        .and_then(|name| context.dispatch.handlers.get(name).cloned())
    else {
        let error = if !context
            .dispatch
            .identity
            .product
            .contains(Product::Foxhound)
            && foxhound_names::OPERATIONS.contains(&operation)
        {
            not_in_product(
                &context.dispatch.identity,
                Requested::Name(operation),
                Product::Foxhound,
                accepted.as_ref().is_some_and(|a| a.behind_gateway),
            )
        } else {
            CallError::protocol(
                ProtocolFailure::MethodNotFound,
                format!("no Product carries the operation `{operation}`"),
            )
        };
        record(operation, Some(error.code()));
        return Err(http_error_answer(
            context,
            HttpStatus::BadRequest,
            &error,
            form,
        ));
    };

    let accepted = accepted.unwrap_or_else(|| {
        let default_hello = HelloParams {
            protocol_version: goodfetch_protocol::catalog::PROTOCOL_VERSION,
            surface: Surface::HttpListener,
            client_surface: None,
            needs: Some(context.dispatch.identity.product),
            product_version: context.dispatch.identity.product_version.clone(),
            token: None,
            form: Some(form),
            log_level: None,
            settings: Map::new(),
            handlers: BTreeMap::new(),
            keep_daemon_alive: false,
        };
        handshake::answer(
            &context.dispatch.identity,
            &context.events,
            &default_hello,
            handshake::Role::Engine,
        )
        .ok()
        .expect("invariant: default HTTP listener hello matches this engine")
    });
    Ok((accepted, handler, operation))
}

fn finish_http_records_outcome(
    context: &HttpContext,
    operation: &'static str,
    collector: RecordsCollector,
    requested_to: Option<u64>,
    form: Form,
    span: tracing::Span,
    outcome: Result<crate::composition::Answered, CallError>,
) -> HttpAnswer {
    match outcome {
        Ok(_answered) => {
            record(operation, None);
            drop(span);
            match collector.finish(requested_to) {
                Ok(bytes) => {
                    context.dispatch.work().count(Row::MessageEncodes);
                    let masked = context
                        .dispatch
                        .masks
                        .apply_json_line(bytes, Scope::Returned);
                    HttpAnswer {
                        status: HttpStatus::Ok,
                        body: Some(masked),
                    }
                }
                Err(detail) => {
                    let error = CallError::protocol(ProtocolFailure::InternalError, detail);
                    http_error_answer(context, HttpStatus::InternalServerError, &error, form)
                }
            }
        }
        Err(error) => {
            record(operation, Some(error.code()));
            trace::record_failure(&span, error.code(), error.wire_code());
            drop(span);
            let status = match error.code() {
                "run_not_found" | "dataset_unknown" => HttpStatus::NotFound,
                "engine_panicked" => HttpStatus::InternalServerError,
                _ => HttpStatus::BadRequest,
            };
            http_error_answer(context, status, &error, form)
        }
    }
}

fn http_error_answer(
    context: &HttpContext,
    status: HttpStatus,
    error: &CallError,
    form: Form,
) -> HttpAnswer {
    HttpAnswer {
        status,
        body: Some(http_error_bytes(
            error,
            form,
            &context.dispatch.masks,
            context.dispatch.work(),
        )),
    }
}

async fn serve_http_records_inner(
    context: HttpContext,
    request: HttpRecordsRequest,
    form: Form,
    owner: &TaskOwner,
) -> HttpAnswer {
    let (accepted, handler, operation) =
        match resolve_http_records_setup(&context, request.hello.as_ref(), form).await {
            Ok(setup) => setup,
            Err(answer) => return answer,
        };

    if let Some(error) = collie_recipe_operation_error(
        &context.runs,
        &context.dispatch.identity,
        accepted.behind_gateway,
        operation,
        std::slice::from_ref(&request.run_id),
    )
    .await
    {
        record(operation, Some(error.code()));
        return http_error_answer(&context, HttpStatus::BadRequest, &error, form);
    }

    let _opened_client = context.daemon.opened(accepted.surface, accepted.holding);
    if let Some(error) = context.daemon.closing().error() {
        record(operation, Some(error.code()));
        return http_error_answer(&context, HttpStatus::ServiceUnavailable, &error, form);
    }
    let connection = http_connection_context(&context, &accepted, form).await;

    let lookahead = request.from.saturating_add(MAX_RECORDS_PER_ANSWER);
    let through = request.to.map_or(lookahead, |to| to.min(lookahead));
    let after = (request.from > 1).then_some(request.from - 1);
    let params_json = serde_json::to_string(&RecordsQuery {
        run_id: &request.run_id,
        dataset: &request.dataset,
        after,
        through,
    })
    .expect("invariant: RecordsQuery always encodes");

    let collector = RecordsCollector::new(&request.dataset, request.from, MAX_RECORDS_PER_ANSWER);
    let credits = Credits::new();
    credits.grant(u32::try_from(MAX_RECORDS_PER_ANSWER + 1).unwrap_or(u32::MAX));
    let id = RequestId::Number(1);
    let notifier = CallNotifier::for_records(id.clone(), collector.clone());
    let stream = CallStream::new(notifier, credits);
    let token = owner.token().child_token();
    let origin = CallOrigin::HttpRecords {
        connection,
        stream,
        fallback_trace: request.fallback_trace.as_ref(),
    };
    let (watch, span) = match context
        .dispatch
        .start_call(&handler, &id, &token, Some(&params_json), origin)
        .await
    {
        Ok(started) => (started.answer, started.span),
        Err(error) => {
            record(operation, Some(error.code()));
            return http_error_answer(&context, HttpStatus::BadRequest, &error, form);
        }
    };
    let closing = context.daemon.closing().clone();
    let outcome = tokio::select! {
        biased;
        outcome = watch => outcome,
        () = token.cancelled() => Err(closing.error().unwrap_or_else(cancelled_by_client)),
        () = closing.closed() => Err(closing.error().unwrap_or_else(cancelled_by_client)),
    };
    finish_http_records_outcome(
        &context, operation, collector, request.to, form, span, outcome,
    )
}

/// Serves one `POST /v1/rpc` request as a single-request Connection carriage
/// (ADR 0027; ADR 0140's E1): checks `hello` through [`handshake::answer`],
/// decodes the body once through `framing`, dispatches through `composition`,
/// and encodes the answer once through `write_lines`.
///
/// # Cancel safety
///
/// Dropping the future leaves the call's task to `owner`, which stops it.
pub(crate) async fn serve_http_request(
    context: HttpContext,
    request: HttpRequest,
    owner: &TaskOwner,
) -> HttpAnswer {
    let form = request.hello.form.unwrap_or(Surface::HttpListener.form());
    let metrics = context.dispatch.metrics.clone();
    let masks = context.dispatch.masks.clone();
    let work = context.dispatch.work().clone();
    let serving = serve_http_inner(context, request, form, owner);
    if let Ok(answer) = AssertUnwindSafe(serving).catch_unwind().await {
        answer
    } else {
        metrics.panicked(PanicEnded::Connection);
        tracing::error!(
            owner = OwnerKind::Connection.as_str(),
            crash_report = crash_report::take_written().as_deref(),
            "the task that serves an HTTP RPC request panicked"
        );
        let error = engine_panicked(&metrics);
        HttpAnswer {
            status: HttpStatus::Ok,
            body: Some(http_error_bytes(&error, form, &masks, &work)),
        }
    }
}

async fn serve_http_inner(
    context: HttpContext,
    request: HttpRequest,
    form: Form,
    owner: &TaskOwner,
) -> HttpAnswer {
    let accepted = match accept_http_hello(
        &context.dispatch,
        &context.events,
        context.daemon.as_ref(),
        &request.hello,
    )
    .await
    {
        Ok(accepted) => accepted,
        Err(error) => {
            return http_error_answer(&context, HttpStatus::BadRequest, &error, form);
        }
    };
    record(HELLO, None);
    if request.body.iter().all(u8::is_ascii_whitespace) {
        let error = CallError::protocol(ProtocolFailure::ParseError, "the request body is empty");
        return http_error_answer(&context, HttpStatus::BadRequest, &error, form);
    }
    let opened_client = context.daemon.opened(accepted.surface, accepted.holding);
    if let Some(error) = context.daemon.closing().error() {
        return http_error_answer(&context, HttpStatus::ServiceUnavailable, &error, form);
    }
    let (reply_tx, reply_rx) = oneshot::channel();
    let (outgoing, lines) = mpsc::channel(OUTGOING_LINES);
    owner.spawn(write_lines(
        Writing::Single(Some(reply_tx)),
        lines,
        context.dispatch.masks.clone(),
        context.dispatch.work().clone(),
    ));
    let (completed, completions) = mpsc::channel(MAX_IN_FLIGHT);
    let (panicked, telling) = (owner.panicked(), completed.clone());
    owner.spawn(async move {
        tokio::select! {
            () = panicked => {
                let _ = telling.send(Told::OwnTaskPanicked).await;
            }
            () = telling.closed() => {}
        }
    });
    let connection = http_connection_context(&context, &accepted, form).await;
    let mut session = Session::new_http(
        context.dispatch,
        owner,
        outgoing,
        completed,
        completions,
        connection,
        opened_client,
        context.daemon,
        request.fallback_trace,
    );
    let status = run_http_single(&mut session, request.body).await;
    session.cancel_in_flight();
    drop(session);
    owner.wait().await;
    HttpAnswer {
        status,
        body: reply_rx.await.ok(),
    }
}

async fn http_connection_context(
    context: &HttpContext,
    accepted: &handshake::Accepted,
    form: Form,
) -> Arc<ConnectionContext> {
    let (client, _requests) = Client::new();
    let carriage = if context.exposed || accepted.behind_gateway {
        Carriage::Remote
    } else {
        Carriage::Local
    };
    let connection_id = context.engine.next_connection_id();
    let connection = Arc::new(ConnectionContext {
        connection_id,
        identity: Arc::clone(&context.dispatch.identity),
        client: client.clone(),
        surface: OnceLock::from(accepted.surface),
        principal: OnceLock::from(Principal::of(carriage)),
        form: OnceLock::from(form),
        behind_gateway: OnceLock::from(accepted.behind_gateway),
        settings: OnceLock::from(Map::new()),
        registered: OnceLock::from(Map::new()),
        sdk_handlers: OnceLock::from(BTreeMap::new()),
        drivers: Arc::clone(&context.dispatch.drivers),
        attempt_stagings: Arc::clone(&context.dispatch.attempt_stagings),
        runs_of_calls: Arc::clone(&context.dispatch.runs_of_calls),
        runs: context
            .runs
            .for_client(client)
            .with_behind_gateway(accepted.behind_gateway),
        events: context.events.clone(),
        engine: context.engine.clone(),
        daemon: Some(Arc::clone(&context.daemon)),
        exposed: context.exposed,
        browser_host: false,
        log: ConnectionLog::none(),
    });
    if accepted.surface.runs_outlive_connection() {
        connection.runs.outlive_connection().await;
    }
    connection
}

/// Decodes and dispatches one `POST /v1/rpc` body in an already-open session,
/// waiting until its single call (if any) finishes or the Daemon closes.
async fn run_http_single(session: &mut Session<'_>, body: Vec<u8>) -> HttpStatus {
    let incoming = decode(body);
    let message = Message::of(incoming);
    let status = match &message {
        Message::Unreadable(_) | Message::Hello(..) | Message::Reply { .. } => {
            HttpStatus::BadRequest
        }
        Message::Notification(_) => HttpStatus::Accepted,
        Message::Request(..) => HttpStatus::Ok,
    };
    let effect = match session.transition(message.event()) {
        Ok(effect) => effect,
        Err(refused) => {
            let _ = session.refuse_transition(refused, message).await;
            return status;
        }
    };
    match (effect, message) {
        (ConnectionEffect::Serve, Message::Request(id, call)) => {
            let _ = session.request(id, &call).await;
        }
        (ConnectionEffect::Serve, Message::Notification(notification)) => {
            session.notification(notification);
        }
        (ConnectionEffect::Serve, Message::Reply { id, .. }) => {
            let failure = CallError::protocol(
                ProtocolFailure::InvalidRequest,
                "a JSON-RPC reply is not a request",
            );
            let _ = session
                .send(failure_line(Some(id), &failure, session.form()))
                .await;
        }
        (ConnectionEffect::Answer, Message::Unreadable(error)) => {
            let failure = CallError::protocol(error.failure, error.detail);
            let _ = session
                .send(failure_line(error.id, &failure, session.form()))
                .await;
        }
        _ => {}
    }
    session.wait_in_flight().await;
    status
}
