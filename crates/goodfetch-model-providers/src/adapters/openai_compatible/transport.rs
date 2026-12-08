//! HTTP transport, egress connector, Tower reservation layer and bounded
//! response/SSE guards for the OpenAI-compatible adapter (ADRs 0012, 0017,
//! 0041, 0042, 0043, 0060 and 0127).

use std::error::Error;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_openai::error::{OpenAIError, WrappedError};
use async_openai::middleware::HttpRequestFactory;
use async_openai::types::chat::{CreateChatCompletionResponse, CreateChatCompletionStreamResponse};
use futures_util::stream::{self, Stream, StreamExt as _};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::egress::Refused as EgressRefused;
use goodfetch_engine::ledger::{ChargeError, Reservation, RunCharging};
use goodfetch_engine::model_endpoint::{ModelEndpoint, ModelEndpointError};
use goodfetch_engine::sync::Mutex;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_protocol::model::ModelTokens;
use goodfetch_protocol::usage::{MODEL_CALLS, MODEL_TOKENS};
use http::header::HeaderMap;
use serde::Deserialize;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tower_layer::Layer;
use tower_service::Service;

use crate::classify::ModelFailure;

/// Maximum time to establish a TCP + TLS connection to a Model provider.
pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum quiet time between response chunks on a Model provider connection.
pub(super) const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum bytes read from a single 2xx completion or SSE stream (8 MiB).
pub(super) const MAX_RESPONSE_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Maximum bytes read from a non-2xx error response body (64 KiB).
pub(super) const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Maximum bytes buffered for one SSE event/line before rejecting (1 MiB).
const MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;

/// Tower TCP connector that routes every Model provider socket through
/// [`ModelEndpoint`], enforcing `egress.offline`, `egress.no_private_endpoints`,
/// `network.resolve`, and Happy Eyeballs strictly on judged addresses.
#[derive(Clone, Debug)]
struct ModelEndpointConnector {
    endpoint: ModelEndpoint,
}

impl ModelEndpointConnector {
    fn new(endpoint: ModelEndpoint) -> Self {
        Self { endpoint }
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "ModelEndpointConnector forwards the TcpStream returned by goodfetch_engine::model_endpoint::ModelEndpoint into reqwest::ClientBuilder::tcp_connector (ADRs 0043 and 0060)"
)]
impl Service<http::Uri> for ModelEndpointConnector {
    type Response = tokio::net::TcpStream;
    type Error = ModelEndpointError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: http::Uri) -> Self::Future {
        let endpoint = self.endpoint.clone();
        Box::pin(async move {
            let Some(raw_host) = uri.host() else {
                return Err(ModelEndpointError::Network);
            };
            let host = raw_host
                .strip_prefix('[')
                .and_then(|value| value.strip_suffix(']'))
                .unwrap_or(raw_host);
            let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
                Some("https") => 443,
                _ => 80,
            });
            let named = uri.to_string();
            endpoint.connect(&named, host, port).await
        })
    }
}

/// Builds the hardened `reqwest::Client` for an OpenAI-compatible provider:
/// - Clock-verified rustls TLS using the Run's [`ModelEndpoint::trust`] (`tls.trusted_cas`)
/// - Egress/SSRF-gated TCP connector (`ModelEndpointConnector`)
/// - Redirects disabled (`Policy::none()` — never forwards secrets/body cross-host)
/// - Bounded connect and read timeouts, no ambient proxy env vars
pub(super) fn build_http_client(
    endpoint: &ModelEndpoint,
    clock: Clock,
) -> Result<reqwest::Client, ModelFailure> {
    let tls = endpoint.trust().client_config(clock, None);
    #[expect(
        clippy::disallowed_methods,
        reason = "OpenAI-compatible adapter builds a reqwest::Client wired with ModelEndpoint's egress TCP connector, Run Trust TLS, no redirects and bounded timeouts for async-openai (ADRs 0012, 0017, 0042, 0043 and 0060)"
    )]
    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .tcp_connector(ModelEndpointConnector::new(endpoint.clone()))
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .no_proxy()
        .build()
        .map_err(|error| ModelFailure::Internal(format!("HTTP client build failed: {error}")))
}

/// Captured metadata from one HTTP attempt's response headers.
#[derive(Clone, Debug, Default)]
pub(super) struct AttemptMeta {
    pub(super) status: Option<u16>,
    pub(super) retry_after: Option<String>,
    pub(super) date: Option<String>,
    pub(super) request_id: Option<String>,
}

/// Active reservations taken by the Tower layer before one HTTP attempt was
/// sent, settled once the response completes, fails, times out or is dropped.
pub(super) struct ActiveReservations {
    pub(super) calls: Reservation,
    pub(super) tokens: Option<Reservation>,
}

/// Cancel-safe per-attempt reservation and progress state guarded by one lock.
#[derive(Default)]
pub(super) struct AttemptLifecycle {
    pub(super) reservations: Option<ActiveReservations>,
    pub(super) abandoned: bool,
    pub(super) sent: bool,
    pub(super) received_2xx: bool,
    pub(super) streamed_bytes: usize,
    pub(super) observed_usage: Option<ModelTokens>,
}

/// Shared state between one call of [`super::OpenAiCompatibleAdapter`] and its
/// per-attempt [`AttemptService`] Tower layer.
pub(super) struct AttemptState {
    pub(super) base_url: String,
    pub(super) endpoint: ModelEndpoint,
    pub(super) streaming: bool,
    pub(super) charging: Option<RunCharging>,
    pub(super) owner: TaskStarter,
    pub(super) input_tokens_estimate: u64,
    pub(super) worst_tokens: u64,
    pub(super) cancellation: CancellationToken,
    pub(super) meta: Mutex<AttemptMeta>,
    pub(super) lifecycle: Mutex<AttemptLifecycle>,
}

/// Structured HTTP error parsed from a non-2xx provider response without
/// logging raw response bodies.
#[derive(Debug)]
pub(super) struct ParsedHttpError {
    pub(super) status: u16,
    pub(super) code: Option<String>,
    pub(super) kind: Option<String>,
    pub(super) message: Option<String>,
}

/// Errors raised inside [`AttemptService`] before sending or while guarding
/// provider responses (bypassing `async-openai`'s unbounded reads and raw
/// response-body `tracing` logs).
#[derive(Debug, thiserror::Error)]
pub(super) enum AttemptError {
    #[error("attempt cancelled before sending")]
    Cancelled,
    #[error("attempt timed out")]
    TimedOut,
    #[error("reservation refused: {0}")]
    Charge(ChargeError),
    #[error("egress refused: {0}")]
    EgressRefused(Box<EgressRefused>),
    #[error("provider returned HTTP {0} redirect, which is refused by policy")]
    RedirectRefused(u16),
    #[error("provider returned HTTP {}", .0.status)]
    HttpError(Box<ParsedHttpError>),
    #[error("provider response exceeded the {MAX_RESPONSE_BODY_BYTES}-byte limit")]
    ResponseTooLarge,
    #[error("provider returned malformed JSON response")]
    MalformedResponse,
}

impl From<AttemptError> for OpenAIError {
    fn from(error: AttemptError) -> Self {
        Self::Boxed(Box::new(error))
    }
}

/// Tower layer installed on `async-openai`'s HTTP client so every HTTP attempt
/// enforces egress policy, reserves against the Run's Limits BEFORE sending,
/// refuses redirects, bounds response sizes, and avoids unredacted body logs
/// (ADRs 0012, 0017, 0041, 0127 and 0140).
#[derive(Clone)]
pub(super) struct AttemptLayer {
    pub(super) state: Arc<AttemptState>,
}

impl<S> Layer<S> for AttemptLayer {
    type Service = AttemptService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AttemptService {
            inner,
            state: Arc::clone(&self.state),
        }
    }
}

/// Tower service built by [`AttemptLayer`].
#[derive(Clone)]
pub(super) struct AttemptService<S> {
    inner: S,
    state: Arc<AttemptState>,
}

impl<S> Service<HttpRequestFactory> for AttemptService<S>
where
    S: Service<HttpRequestFactory, Response = reqwest::Response, Error = OpenAIError>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = reqwest::Response;
    type Error = OpenAIError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: HttpRequestFactory) -> Self::Future {
        let mut inner = self.inner.clone();
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            if state.cancellation.is_cancelled() {
                return Err(AttemptError::Cancelled.into());
            }
            if let Err(refused) = state.endpoint.judge(&state.base_url) {
                return Err(AttemptError::EgressRefused(Box::new(refused)).into());
            }
            if let Some(charging) = state.charging.clone() {
                reserve_via_owner(&state, charging).await?;
            }
            if state.cancellation.is_cancelled() {
                return Err(AttemptError::Cancelled.into());
            }
            state.lifecycle.lock().sent = true;

            let mut response = match inner.call(request).await {
                Ok(response) => response,
                Err(error) => {
                    if let Some(refused) = find_egress_refusal(&error) {
                        return Err(AttemptError::EgressRefused(Box::new(refused)).into());
                    }
                    return Err(error);
                }
            };

            let status = response.status();
            let headers = response.headers().clone();
            capture_meta(&state.meta, status.as_u16(), &headers);

            if status.is_redirection() {
                return Err(AttemptError::RedirectRefused(status.as_u16()).into());
            }
            if !status.is_success() {
                let parsed = read_error_body(&mut response, status.as_u16()).await;
                return Err(AttemptError::HttpError(Box::new(parsed)).into());
            }
            state.lifecycle.lock().received_2xx = true;
            if response
                .content_length()
                .is_some_and(|len| len > MAX_RESPONSE_BODY_BYTES as u64)
            {
                return Err(AttemptError::ResponseTooLarge.into());
            }

            if !state.streaming {
                let bytes = read_bounded_body(&mut response, MAX_RESPONSE_BODY_BYTES).await?;
                if serde_json::from_slice::<CreateChatCompletionResponse>(&bytes).is_err() {
                    return Err(AttemptError::MalformedResponse.into());
                }
                return rebuild_response(status, headers, reqwest::Body::from(bytes));
            }

            let bounded = bounded_sse_stream(response.bytes_stream());
            rebuild_response(status, headers, reqwest::Body::wrap_stream(bounded))
        })
    }
}

/// Reserves `MODEL_CALLS` and `MODEL_TOKENS` inside an owner-tracked task so
/// dropping the caller future mid-reserve never leaks a `Reservation`: if the
/// attempt was already abandoned by the time a reservation completes, the task
/// immediately settles it back to `0`.
async fn reserve_via_owner(
    state: &Arc<AttemptState>,
    charging: RunCharging,
) -> Result<(), OpenAIError> {
    let (tx, rx) = oneshot::channel();
    let state_task = Arc::clone(state);
    state.owner.spawn(async move {
        let outcome = async {
            let calls = charging
                .reserve(MODEL_CALLS, None, 1)
                .await
                .map_err(AttemptError::Charge)?;
            let rejected_calls = {
                let mut lifecycle = state_task.lifecycle.lock();
                if lifecycle.abandoned {
                    Some(calls)
                } else {
                    lifecycle.reservations = Some(ActiveReservations {
                        calls,
                        tokens: None,
                    });
                    None
                }
            };
            if let Some(calls) = rejected_calls {
                let _ = charging.settle(calls, 0).await;
                return Err(AttemptError::Cancelled);
            }
            let tokens = match charging
                .reserve(MODEL_TOKENS, None, state_task.worst_tokens)
                .await
            {
                Ok(reservation) => reservation,
                Err(error) => {
                    let taken = state_task.lifecycle.lock().reservations.take();
                    if let Some(active) = taken {
                        let _ = charging.settle(active.calls, 0).await;
                    }
                    return Err(AttemptError::Charge(error));
                }
            };
            let rejected = {
                let mut lifecycle = state_task.lifecycle.lock();
                if lifecycle.abandoned {
                    Some((lifecycle.reservations.take(), tokens))
                } else if let Some(active) = lifecycle.reservations.as_mut() {
                    active.tokens = Some(tokens);
                    None
                } else {
                    Some((None, tokens))
                }
            };
            if let Some((taken, tokens)) = rejected {
                if let Some(active) = taken {
                    let _ = charging.settle(active.calls, 0).await;
                }
                let _ = charging.settle(tokens, 0).await;
                return Err(AttemptError::Cancelled);
            }
            Ok(())
        }
        .await;
        let _ = tx.send(outcome);
    });
    match rx.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(err.into()),
        Err(_) => Err(AttemptError::Cancelled.into()),
    }
}

fn capture_meta(slot: &Mutex<AttemptMeta>, status: u16, headers: &HeaderMap) {
    let header_str = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    *slot.lock() = AttemptMeta {
        status: Some(status),
        retry_after: header_str("retry-after"),
        date: header_str("date"),
        request_id: header_str("x-request-id").or_else(|| header_str("request-id")),
    };
}

/// Walks an [`OpenAIError`]'s source chain to recover any
/// [`ModelEndpointError::Refused`] emitted by [`ModelEndpointConnector`].
fn find_egress_refusal(error: &OpenAIError) -> Option<EgressRefused> {
    let mut current: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(source) = current {
        if let Some(ModelEndpointError::Refused(refused)) =
            source.downcast_ref::<ModelEndpointError>()
        {
            return Some(refused.clone());
        }
        current = source.source();
    }
    None
}

async fn read_bounded_body(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, OpenAIError> {
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(OpenAIError::Reqwest)? {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(AttemptError::ResponseTooLarge.into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[derive(Deserialize)]
struct FallbackDetailError {
    detail: Option<String>,
    message: Option<String>,
}

async fn read_error_body(response: &mut reqwest::Response, status: u16) -> ParsedHttpError {
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        body.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }

    if let Ok(wrapped) = serde_json::from_slice::<WrappedError>(&body) {
        return ParsedHttpError {
            status,
            code: wrapped.error.code,
            kind: wrapped.error.r#type,
            message: Some(wrapped.error.message),
        };
    }
    if let Ok(fallback) = serde_json::from_slice::<FallbackDetailError>(&body) {
        let message = fallback.detail.or(fallback.message);
        return ParsedHttpError {
            status,
            code: None,
            kind: None,
            message,
        };
    }
    ParsedHttpError {
        status,
        code: None,
        kind: None,
        message: None,
    }
}

fn rebuild_response(
    status: http::StatusCode,
    headers: HeaderMap,
    body: reqwest::Body,
) -> Result<reqwest::Response, OpenAIError> {
    let mut builder = http::Response::builder().status(status);
    if let Some(target_headers) = builder.headers_mut() {
        *target_headers = headers;
    }
    let response = builder.body(body).map_err(|error| {
        OpenAIError::InvalidArgument(format!("response rebuild failed: {error}"))
    })?;
    Ok(reqwest::Response::from(response))
}

/// Wraps a streamed 2xx SSE byte stream to enforce [`MAX_RESPONSE_BODY_BYTES`],
/// [`MAX_SSE_EVENT_BYTES`], and pre-validate each SSE `data:` payload as
/// `[DONE]` or [`CreateChatCompletionStreamResponse`] before `async-openai`'s
/// `eventsource_stream` sees it (preventing OOM and preventing `async-openai`'s
/// unredacted `tracing::error!` deserialization logs).
fn bounded_sse_stream<S, B>(inner: S) -> impl Stream<Item = io::Result<B>> + Send
where
    S: Stream<Item = Result<B, reqwest::Error>> + Unpin + Send + 'static,
    B: AsRef<[u8]> + Send + 'static,
{
    struct State<S> {
        inner: S,
        total_bytes: usize,
        pending: Vec<u8>,
        event_data: String,
        done: bool,
    }

    let initial = State {
        inner,
        total_bytes: 0,
        pending: Vec::new(),
        event_data: String::new(),
        done: false,
    };

    stream::unfold(initial, |mut state| async move {
        if state.done {
            return None;
        }
        match state.inner.next().await {
            Some(Ok(chunk)) => {
                let bytes = chunk.as_ref();
                state.total_bytes = state.total_bytes.saturating_add(bytes.len());
                if state.total_bytes > MAX_RESPONSE_BODY_BYTES {
                    state.done = true;
                    return Some((
                        Err(io::Error::other(format!(
                            "model SSE response exceeded {MAX_RESPONSE_BODY_BYTES} bytes"
                        ))),
                        state,
                    ));
                }
                if let Err(error) =
                    validate_sse_chunk(&mut state.pending, &mut state.event_data, bytes)
                {
                    state.done = true;
                    return Some((Err(error), state));
                }
                Some((Ok(chunk), state))
            }
            Some(Err(error)) => {
                state.done = true;
                Some((Err(io::Error::other(error.to_string())), state))
            }
            None => {
                state.done = true;
                if let Err(error) = finish_sse_validation(&mut state.pending, &mut state.event_data)
                {
                    return Some((Err(error), state));
                }
                None
            }
        }
    })
}

fn validate_sse_chunk(
    pending: &mut Vec<u8>,
    event_data: &mut String,
    chunk: &[u8],
) -> io::Result<()> {
    pending.extend_from_slice(chunk);
    let mut consumed = 0;
    while let Some(rel_nl) = pending[consumed..].iter().position(|&byte| byte == b'\n') {
        let line_end = consumed + rel_nl;
        let line_bytes = pending[consumed..line_end]
            .strip_suffix(b"\r")
            .unwrap_or(&pending[consumed..line_end]);
        process_sse_line(line_bytes, event_data)?;
        consumed = line_end + 1;
    }
    if consumed > 0 {
        pending.drain(..consumed);
    }
    if pending.len() > MAX_SSE_EVENT_BYTES {
        return Err(io::Error::other(
            "model SSE line exceeded maximum allowed size",
        ));
    }
    Ok(())
}

fn finish_sse_validation(pending: &mut Vec<u8>, event_data: &mut String) -> io::Result<()> {
    if !pending.is_empty() {
        let line_bytes = pending.strip_suffix(b"\r").unwrap_or(pending.as_slice());
        process_sse_line(line_bytes, event_data)?;
        pending.clear();
    }
    flush_sse_event(event_data)
}

fn process_sse_line(line_bytes: &[u8], event_data: &mut String) -> io::Result<()> {
    if line_bytes.is_empty() {
        return flush_sse_event(event_data);
    }
    let line = std::str::from_utf8(line_bytes)
        .map_err(|_| io::Error::other("model SSE stream contained invalid UTF-8"))?;
    if let Some(rest) = line.strip_prefix("data:") {
        let piece = rest.strip_prefix(' ').unwrap_or(rest);
        if !event_data.is_empty() {
            event_data.push('\n');
        }
        if event_data.len().saturating_add(piece.len()) > MAX_SSE_EVENT_BYTES {
            return Err(io::Error::other(
                "model SSE event payload exceeded maximum allowed size",
            ));
        }
        event_data.push_str(piece);
    }
    Ok(())
}

fn flush_sse_event(event_data: &mut String) -> io::Result<()> {
    if event_data.is_empty() {
        return Ok(());
    }
    let trimmed = event_data.trim();
    let valid = trimmed.is_empty()
        || trimmed == "[DONE]"
        || serde_json::from_str::<CreateChatCompletionStreamResponse>(trimmed).is_ok();
    event_data.clear();
    if !valid {
        return Err(io::Error::other(
            "model SSE event did not match expected JSON schema",
        ));
    }
    Ok(())
}
