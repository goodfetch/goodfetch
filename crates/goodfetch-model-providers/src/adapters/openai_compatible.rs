//! OpenAI-compatible Chat Completions adapter built on `async-openai`
//! (ADRs 0012, 0041, 0042, 0059, 0065, 0127 and 0129).
//!
//! Replaces `async-openai`'s built-in retry middleware with Goodfetch's own
//! Tower layer ([`AttemptLayer`]) that reserves against the Run's Limits via
//! [`RunCharging::reserve`] (journaled in `run.sqlite` before sending every
//! HTTP attempt), captures HTTP status and `Retry-After` / request-ID headers
//! for the translation point, and delegates retries to
//! [`crate::driver::ModelDriver`].

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_openai::Client;
use async_openai::config::Config;
use async_openai::error::{ApiErrorResponse, OpenAIError};
use async_openai::middleware::{HttpRequestFactory, ReqwestService};
use async_openai::types::chat::{
    ChatCompletionMessageToolCall, ChatCompletionMessageToolCalls,
    ChatCompletionRequestAssistantMessage, ChatCompletionRequestAssistantMessageContent,
    ChatCompletionRequestMessage, ChatCompletionRequestMessageContentPartImage,
    ChatCompletionRequestMessageContentPartText, ChatCompletionRequestSystemMessage,
    ChatCompletionRequestSystemMessageContent, ChatCompletionRequestToolMessage,
    ChatCompletionRequestToolMessageContent, ChatCompletionRequestUserMessage,
    ChatCompletionRequestUserMessageContent, ChatCompletionRequestUserMessageContentPart,
    ChatCompletionStreamOptions, ChatCompletionTool, ChatCompletionToolChoiceOption,
    ChatCompletionTools, CompletionUsage, CreateChatCompletionRequest,
    CreateChatCompletionResponse, FinishReason, FunctionCall, FunctionObject, ImageUrl,
    ResponseFormat, ResponseFormatJsonSchema, ToolChoiceOptions,
};
use futures_util::stream::{self, BoxStream, StreamExt as _};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::ledger::{ChargeError, Refusal, Reservation, RunCharging};
use goodfetch_engine::retry_after::{self, RetryAfter};
use goodfetch_engine::sync::Mutex;
use goodfetch_engine::tls::Trust;
use goodfetch_model_provider::{CallContext, ModelProvider};
use goodfetch_protocol::model::{
    ModelContent, ModelMessage, ModelReference, ModelRequest, ModelResponse, ModelResponsePart,
    ModelTokens, ModelTool, ModelToolCall, ModelToolChoice, ModelUnavailableReason,
};
use goodfetch_protocol::usage::{MODEL_CALLS, MODEL_TOKENS};
use http::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::sync::CancellationToken;
use tower_layer::Layer;
use tower_service::Service;

use crate::classify::{ModelFailure, PartyText};
use crate::usage::estimate_worst_case_tokens;

/// Endpoint configuration for an OpenAI-compatible provider (ADR 0065 / 0101):
/// holds the declared `base_url` and already-resolved Secret credentials as
/// [`SecretString`], never reading ambient environment variables.
#[derive(Clone)]
pub struct EndpointConfig {
    base_url: String,
    api_key: Option<SecretString>,
    empty_key: SecretString,
    headers: BTreeMap<String, SecretString>,
}

impl fmt::Debug for EndpointConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EndpointConfig")
            .field("base_url", &self.base_url)
            .field("has_api_key", &self.api_key.is_some())
            .field("header_names", &self.headers.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl EndpointConfig {
    /// Creates an endpoint config targeting `base_url` with optional resolved
    /// `api_key` and extra secret `headers`.
    #[must_use]
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<SecretString>,
        headers: BTreeMap<String, SecretString>,
    ) -> Self {
        let trimmed = base_url.into().trim_end_matches('/').to_owned();
        Self {
            base_url: trimmed,
            api_key,
            empty_key: SecretString::from(String::new()),
            headers,
        }
    }

    /// The provider's base URL with any trailing slash trimmed.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl Config for EndpointConfig {
    fn headers(&self) -> HeaderMap {
        let mut map = HeaderMap::new();
        if let Some(api_key) = &self.api_key
            && let Ok(value) = HeaderValue::from_str(&format!("Bearer {}", api_key.expose_secret()))
        {
            map.insert(AUTHORIZATION, value);
        }
        for (name, secret) in &self.headers {
            if let (Ok(header_name), Ok(header_value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(secret.expose_secret()),
            ) {
                map.insert(header_name, header_value);
            }
        }
        map
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    fn api_base(&self) -> &str {
        &self.base_url
    }

    fn api_key(&self) -> &SecretString {
        self.api_key.as_ref().unwrap_or(&self.empty_key)
    }

    fn query(&self) -> Vec<(&str, &str)> {
        Vec::new()
    }
}

/// Captured metadata from one HTTP attempt's response headers.
#[derive(Clone, Debug, Default)]
struct AttemptMeta {
    status: Option<u16>,
    retry_after: Option<String>,
    date: Option<String>,
    request_id: Option<String>,
}

/// Active reservations taken by the Tower layer before one HTTP attempt was
/// sent, settled once the response completes or fails.
struct ActiveReservations {
    calls: Reservation,
    tokens: Reservation,
}

/// Shared state between one call of [`OpenAiCompatibleAdapter`] and its
/// per-attempt [`AttemptService`] Tower layer.
struct AttemptState {
    charging: Option<RunCharging>,
    worst_tokens: u64,
    cancellation: CancellationToken,
    meta: Mutex<AttemptMeta>,
    reservations: Mutex<Option<ActiveReservations>>,
}

/// Errors raised inside [`AttemptService`] before the HTTP request is sent.
#[derive(Debug, thiserror::Error)]
enum AttemptError {
    #[error("attempt cancelled before sending")]
    Cancelled,
    #[error("reservation refused: {0}")]
    Charge(ChargeError),
}

impl From<AttemptError> for OpenAIError {
    fn from(error: AttemptError) -> Self {
        Self::Boxed(Box::new(error))
    }
}

/// Tower layer installed on `async-openai`'s HTTP client so every HTTP attempt
/// reserves against the Run's Limits (`RunCharging::reserve`) and journals the
/// reservation in `run.sqlite` BEFORE sending any request bytes (ADRs 0012,
/// 0041 and 0140).
#[derive(Clone)]
struct AttemptLayer {
    state: Arc<AttemptState>,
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
struct AttemptService<S> {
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
            if let Some(charging) = &state.charging {
                let calls = charging
                    .reserve(MODEL_CALLS, None, 1)
                    .await
                    .map_err(AttemptError::Charge)?;
                let tokens = match charging
                    .reserve(MODEL_TOKENS, None, state.worst_tokens)
                    .await
                {
                    Ok(reservation) => reservation,
                    Err(error) => {
                        let _ = charging.settle(calls, 0).await;
                        return Err(AttemptError::Charge(error).into());
                    }
                };
                *state.reservations.lock() = Some(ActiveReservations { calls, tokens });
            }
            let response = inner.call(request).await?;
            let headers = response.headers();
            let header_str = |name: &str| {
                headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
            };
            let meta = AttemptMeta {
                status: Some(response.status().as_u16()),
                retry_after: header_str("retry-after"),
                date: header_str("date"),
                request_id: header_str("x-request-id").or_else(|| header_str("request-id")),
            };
            *state.meta.lock() = meta;
            Ok(response)
        })
    }
}

/// OpenAI-compatible Chat Completions adapter implementing [`ModelProvider`]
/// (ADRs 0012, 0065 and 0129).
pub struct OpenAiCompatibleAdapter {
    config: EndpointConfig,
    http: reqwest::Client,
    clock: Clock,
    charging: Option<RunCharging>,
    streaming: bool,
}

impl fmt::Debug for OpenAiCompatibleAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiCompatibleAdapter")
            .field("config", &self.config)
            .field("streaming", &self.streaming)
            .finish_non_exhaustive()
    }
}

impl OpenAiCompatibleAdapter {
    /// Creates an adapter targeting `config.base_url()`, using Clock-driven
    /// rustls certificate verification (`Trust::default_roots()`) and optional
    /// [`RunCharging`] for per-attempt reservation journaling.
    ///
    /// # Errors
    ///
    /// Returns [`ModelFailure::Internal`] if the underlying HTTP client fails
    /// to initialize.
    pub fn new(
        config: EndpointConfig,
        clock: Clock,
        charging: Option<RunCharging>,
    ) -> Result<Self, ModelFailure> {
        let tls = Trust::default_roots().client_config(clock, None);
        #[expect(
            clippy::disallowed_methods,
            reason = "Model provider adapter builds its own reqwest client with Clock-verified rustls TLS for async-openai (ADRs 0060 and 0065)"
        )]
        let http = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .no_proxy()
            .build()
            .map_err(|error| {
                ModelFailure::Internal(format!("HTTP client build failed: {error}"))
            })?;
        Ok(Self {
            config,
            http,
            clock,
            charging,
            streaming: true,
        })
    }

    /// Configures whether requests stream via SSE (`true`, default) or return a
    /// single JSON completion (`false`).
    #[must_use]
    pub fn with_streaming(mut self, streaming: bool) -> Self {
        self.streaming = streaming;
        self
    }

    /// Executes one non-streamed or streamed Chat Completions attempt, settling
    /// any Tower-layer reservation once the response finishes.
    async fn execute_attempt(
        &self,
        request: &ModelRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<ModelResponsePart>, ModelFailure> {
        let worst_tokens = estimate_worst_case_tokens(request);
        let state = Arc::new(AttemptState {
            charging: self.charging.clone(),
            worst_tokens,
            cancellation: cancellation.clone(),
            meta: Mutex::new(AttemptMeta::default()),
            reservations: Mutex::new(None),
        });
        let service = AttemptLayer {
            state: Arc::clone(&state),
        }
        .layer(ReqwestService::new(self.http.clone()));
        let client =
            Client::build(self.http.clone(), self.config.clone()).with_http_service(service);

        let chat_request = build_chat_request(request, self.streaming);
        let outcome = if self.streaming {
            self.run_streamed(&client, chat_request, &request.model, cancellation)
                .await
        } else {
            self.run_complete(&client, chat_request, &request.model)
                .await
        };

        let meta = state.meta.lock().clone();
        let reservations = state.reservations.lock().take();
        match outcome {
            Ok((parts, tokens)) => {
                settle_reservations(
                    self.charging.as_ref(),
                    reservations,
                    1,
                    tokens.input_tokens.saturating_add(tokens.output_tokens),
                )
                .await;
                Ok(parts)
            }
            Err(error) => {
                // On pre-send refusal `reservations` is None. Once sent, keep
                // 1 call counted and settle tokens to 0 since no completion arrived.
                settle_reservations(self.charging.as_ref(), reservations, 1, 0).await;
                Err(translate_error(error, &request.model, &meta, self.clock))
            }
        }
    }

    async fn run_complete(
        &self,
        client: &Client<EndpointConfig>,
        chat_request: CreateChatCompletionRequest,
        model_ref: &str,
    ) -> Result<(Vec<ModelResponsePart>, ModelTokens), OpenAIError> {
        let response = client.chat().create(chat_request).await?;
        let mapped = map_complete_response(response, model_ref)?;
        let tokens = mapped.usage.clone();
        let mut parts = Vec::new();
        if !mapped.text.is_empty() {
            parts.push(ModelResponsePart::Text {
                text: mapped.text.clone(),
            });
        }
        parts.push(ModelResponsePart::Done { response: mapped });
        Ok((parts, tokens))
    }

    async fn run_streamed(
        &self,
        client: &Client<EndpointConfig>,
        chat_request: CreateChatCompletionRequest,
        _model_ref: &str,
        cancellation: &CancellationToken,
    ) -> Result<(Vec<ModelResponsePart>, ModelTokens), OpenAIError> {
        let mut stream = client.chat().create_stream(chat_request).await?;
        let mut parts = Vec::new();
        let mut full_text = String::new();
        let mut refusal: Option<String> = None;
        let mut finish_reason: Option<String> = None;
        let mut usage = ModelTokens::default();
        let mut tool_calls: BTreeMap<u32, ModelToolCall> = BTreeMap::new();

        loop {
            let next = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(AttemptError::Cancelled.into()),
                item = stream.next() => item,
            };
            let Some(chunk) = next else {
                break;
            };
            let chunk = chunk?;
            if let Some(chunk_usage) = chunk.usage {
                usage = map_usage(&chunk_usage);
            }
            for choice in chunk.choices {
                if let Some(piece) = choice.delta.content
                    && !piece.is_empty()
                {
                    full_text.push_str(&piece);
                    parts.push(ModelResponsePart::Text { text: piece });
                }
                if let Some(refusal_piece) = choice.delta.refusal {
                    refusal
                        .get_or_insert_with(String::new)
                        .push_str(&refusal_piece);
                }
                if let Some(deltas) = choice.delta.tool_calls {
                    for delta in deltas {
                        let entry =
                            tool_calls
                                .entry(delta.index)
                                .or_insert_with(|| ModelToolCall {
                                    id: String::new(),
                                    name: String::new(),
                                    arguments: String::new(),
                                });
                        if let Some(id) = delta.id {
                            entry.id = id;
                        }
                        if let Some(function) = delta.function {
                            if let Some(name) = function.name {
                                entry.name.push_str(&name);
                            }
                            if let Some(arguments) = function.arguments {
                                entry.arguments.push_str(&arguments);
                            }
                        }
                    }
                }
                if let Some(reason) = choice.finish_reason {
                    finish_reason = Some(map_finish_reason(reason).to_owned());
                }
            }
        }

        let Some(finish_reason) = finish_reason else {
            return Err(OpenAIError::StreamError(Box::new(
                async_openai::error::StreamError::EventStream(
                    "stream ended before a finish_reason arrived".to_owned(),
                ),
            )));
        };

        let response = ModelResponse {
            text: full_text,
            tool_calls: tool_calls.into_values().collect(),
            finish_reason,
            refusal,
            usage: usage.clone(),
        };
        parts.push(ModelResponsePart::Done { response });
        Ok((parts, usage))
    }
}

impl ModelProvider for OpenAiCompatibleAdapter {
    fn call<'a>(
        &'a self,
        request: &'a ModelRequest,
        context: CallContext<'a>,
    ) -> BoxStream<'a, Result<ModelResponsePart, Box<dyn Error + Send + Sync>>> {
        let fut = async move {
            match self.execute_attempt(request, context.cancellation).await {
                Ok(parts) => parts.into_iter().map(Ok).collect::<Vec<_>>(),
                Err(failure) => {
                    vec![Err(Box::new(failure) as Box<dyn Error + Send + Sync>)]
                }
            }
        };
        stream::once(fut).flat_map(stream::iter).boxed()
    }
}

async fn settle_reservations(
    charging: Option<&RunCharging>,
    reservations: Option<ActiveReservations>,
    calls: u64,
    tokens: u64,
) {
    let (Some(charging), Some(active)) = (charging, reservations) else {
        return;
    };
    if let Err(error) = charging.settle(active.calls, calls).await {
        tracing::warn!(%error, "could not settle `model_calls` reservation");
    }
    if let Err(error) = charging.settle(active.tokens, tokens).await {
        tracing::warn!(%error, "could not settle `model_tokens` reservation");
    }
}

/// Converts Goodfetch's [`ModelRequest`] into `OpenAI`'s
/// [`CreateChatCompletionRequest`], stripping `<provider>/` so the provider
/// receives its own model identifier verbatim (ADR 0101).
fn build_chat_request(request: &ModelRequest, streaming: bool) -> CreateChatCompletionRequest {
    let wire_model = ModelReference::parse(&request.model)
        .map_or_else(|_| request.model.clone(), |r| r.model_id().to_owned());
    let messages = request.messages.iter().map(map_message).collect();
    let tools = (!request.tools.is_empty()).then(|| request.tools.iter().map(map_tool).collect());
    let tool_choice = if request.tools.is_empty() {
        None
    } else {
        Some(match request.tool_choice {
            ModelToolChoice::Auto => ChatCompletionToolChoiceOption::Mode(ToolChoiceOptions::Auto),
            ModelToolChoice::Required => {
                ChatCompletionToolChoiceOption::Mode(ToolChoiceOptions::Required)
            }
        })
    };
    let response_format =
        request
            .response_schema
            .as_ref()
            .map(|schema| ResponseFormat::JsonSchema {
                json_schema: ResponseFormatJsonSchema {
                    description: None,
                    name: "goodfetch_output".to_owned(),
                    schema: schema.clone(),
                    strict: Some(true),
                },
            });
    let max_completion_tokens = request
        .max_output_tokens
        .map(|value| u32::try_from(value).unwrap_or(u32::MAX));

    CreateChatCompletionRequest {
        model: wire_model,
        messages,
        tools,
        tool_choice,
        response_format,
        max_completion_tokens,
        stream: Some(streaming),
        stream_options: streaming.then_some(ChatCompletionStreamOptions {
            include_usage: Some(true),
            include_obfuscation: None,
        }),
        ..CreateChatCompletionRequest::default()
    }
}

fn map_message(message: &ModelMessage) -> ChatCompletionRequestMessage {
    match message {
        ModelMessage::System { text } => {
            ChatCompletionRequestMessage::System(ChatCompletionRequestSystemMessage {
                content: ChatCompletionRequestSystemMessageContent::Text(text.clone()),
                name: None,
            })
        }
        ModelMessage::User { content } => {
            let mapped = match content.as_slice() {
                [ModelContent::Text { text }] => {
                    ChatCompletionRequestUserMessageContent::Text(text.clone())
                }
                parts => ChatCompletionRequestUserMessageContent::Array(
                    parts
                        .iter()
                        .map(|part| match part {
                            ModelContent::Text { text } => {
                                ChatCompletionRequestUserMessageContentPart::Text(
                                    ChatCompletionRequestMessageContentPartText {
                                        text: text.clone(),
                                        prompt_cache_breakpoint: None,
                                    },
                                )
                            }
                            ModelContent::Image { media_type, data } => {
                                ChatCompletionRequestUserMessageContentPart::ImageUrl(
                                    ChatCompletionRequestMessageContentPartImage {
                                        image_url: ImageUrl {
                                            url: format!("data:{media_type};base64,{data}"),
                                            detail: None,
                                        },
                                        prompt_cache_breakpoint: None,
                                    },
                                )
                            }
                        })
                        .collect(),
                ),
            };
            ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                content: mapped,
                name: None,
            })
        }
        ModelMessage::Assistant { text, tool_calls } => {
            let calls = (!tool_calls.is_empty()).then(|| {
                tool_calls
                    .iter()
                    .map(|call| {
                        ChatCompletionMessageToolCalls::Function(ChatCompletionMessageToolCall {
                            id: call.id.clone(),
                            function: FunctionCall {
                                name: call.name.clone(),
                                arguments: call.arguments.clone(),
                            },
                        })
                    })
                    .collect()
            });
            ChatCompletionRequestMessage::Assistant(ChatCompletionRequestAssistantMessage {
                content: (!text.is_empty())
                    .then(|| ChatCompletionRequestAssistantMessageContent::Text(text.clone())),
                tool_calls: calls,
                ..ChatCompletionRequestAssistantMessage::default()
            })
        }
        ModelMessage::Tool { tool_call_id, text } => {
            ChatCompletionRequestMessage::Tool(ChatCompletionRequestToolMessage {
                content: ChatCompletionRequestToolMessageContent::Text(text.clone()),
                tool_call_id: tool_call_id.clone(),
            })
        }
    }
}

fn map_tool(tool: &ModelTool) -> ChatCompletionTools {
    ChatCompletionTools::Function(ChatCompletionTool {
        function: FunctionObject {
            name: tool.name.clone(),
            description: Some(tool.description.clone()),
            parameters: Some(tool.parameters.clone()),
            strict: None,
        },
    })
}

fn map_complete_response(
    response: CreateChatCompletionResponse,
    _model_ref: &str,
) -> Result<ModelResponse, OpenAIError> {
    let choice = response.choices.into_iter().next().ok_or_else(|| {
        OpenAIError::InvalidArgument("provider response carried no choices".to_owned())
    })?;
    let tool_calls = choice
        .message
        .tool_calls
        .unwrap_or_default()
        .into_iter()
        .filter_map(|call| match call {
            ChatCompletionMessageToolCalls::Function(function) => Some(ModelToolCall {
                id: function.id,
                name: function.function.name,
                arguments: function.function.arguments,
            }),
            ChatCompletionMessageToolCalls::Custom(_) => None,
        })
        .collect();
    let finish_reason = choice
        .finish_reason
        .map_or("stop", map_finish_reason)
        .to_owned();
    let usage = response
        .usage
        .as_ref()
        .map_or_else(ModelTokens::default, map_usage);
    Ok(ModelResponse {
        text: choice.message.content.unwrap_or_default(),
        tool_calls,
        finish_reason,
        refusal: choice.message.refusal,
        usage,
    })
}

fn map_finish_reason(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolCalls | FinishReason::FunctionCall => "tool_calls",
        FinishReason::ContentFilter => "content_filter",
    }
}

fn map_usage(usage: &CompletionUsage) -> ModelTokens {
    let cache_read_tokens = usage
        .prompt_tokens_details
        .as_ref()
        .and_then(|details| details.cached_tokens)
        .map_or(0, u64::from);
    let reasoning_tokens = usage
        .completion_tokens_details
        .as_ref()
        .and_then(|details| details.reasoning_tokens)
        .map_or(0, u64::from);
    ModelTokens {
        input_tokens: u64::from(usage.prompt_tokens),
        cache_read_tokens,
        cache_write_tokens: 0,
        output_tokens: u64::from(usage.completion_tokens),
        reasoning_tokens,
    }
}

/// Translation point (ADR 0127): maps `async-openai`'s errors and HTTP
/// response metadata into [`ModelFailure`]. No other module inspects `OpenAI`'s
/// error text.
fn translate_error(
    error: OpenAIError,
    model: &str,
    meta: &AttemptMeta,
    clock: Clock,
) -> ModelFailure {
    match error {
        OpenAIError::Boxed(boxed) => match boxed.downcast::<AttemptError>() {
            Ok(attempt) => match *attempt {
                AttemptError::Cancelled => ModelFailure::Cancelled,
                AttemptError::Charge(ChargeError::Refused(Refusal::Reached(reached))) => {
                    ModelFailure::LimitReached(reached)
                }
                AttemptError::Charge(ChargeError::Refused(Refusal::NotUnderstood(limit))) => {
                    ModelFailure::LimitNotUnderstood(limit)
                }
                AttemptError::Charge(other) => {
                    ModelFailure::Internal(format!("model reservation failed: {other}"))
                }
            },
            Err(other) => {
                tracing::warn!(model, "unrecognized middleware error in openai_compatible");
                ModelFailure::Unrecognized {
                    model: model.to_owned(),
                    status: meta.status,
                    request_id: meta.request_id.clone(),
                    retryable: true,
                    detail: PartyText::new(other.to_string()),
                }
            }
        },
        OpenAIError::ApiError(api) => classify_api_error(&api, model, meta, clock),
        OpenAIError::Reqwest(_) | OpenAIError::StreamError(_) => ModelFailure::Unavailable {
            model: model.to_owned(),
            reason: ModelUnavailableReason::Unreachable,
            retry_after: None,
            status: meta.status,
            request_id: meta.request_id.clone(),
        },
        OpenAIError::JSONDeserialize(_, _) => {
            tracing::warn!(
                model,
                status = meta.status,
                "malformed or truncated JSON response from openai_compatible provider"
            );
            ModelFailure::Unavailable {
                model: model.to_owned(),
                reason: ModelUnavailableReason::Unreachable,
                retry_after: None,
                status: meta.status,
                request_id: meta.request_id.clone(),
            }
        }
        other => {
            tracing::warn!(model, "unrecognized error in openai_compatible adapter");
            ModelFailure::Unrecognized {
                model: model.to_owned(),
                status: meta.status,
                request_id: meta.request_id.clone(),
                retryable: false,
                detail: PartyText::new(other.to_string()),
            }
        }
    }
}

fn classify_api_error(
    response: &ApiErrorResponse,
    model: &str,
    meta: &AttemptMeta,
    clock: Clock,
) -> ModelFailure {
    let status = response.status_code.as_u16();
    let code = response
        .api_error
        .code
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let kind = response
        .api_error
        .r#type
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let message_lower = response.api_error.message.to_ascii_lowercase();
    let request_id = meta.request_id.clone();
    let retry_after = parsed_retry_after(meta, clock);

    if status == 401 || status == 403 || code == "invalid_api_key" {
        return ModelFailure::Unauthorized {
            model: model.to_owned(),
            status: Some(status),
            request_id,
        };
    }
    if status == 402
        || code == "insufficient_quota"
        || kind == "insufficient_quota"
        || message_lower.contains("insufficient_quota")
        || message_lower.contains("exceeded your current quota")
        || message_lower.contains("credit balance is too low")
        || message_lower.contains("spend limit")
    {
        return ModelFailure::FundsExhausted {
            model: model.to_owned(),
            status: Some(status),
            request_id,
        };
    }
    if status == 429 || code == "rate_limit_exceeded" {
        return ModelFailure::Unavailable {
            model: model.to_owned(),
            reason: ModelUnavailableReason::RateLimited,
            retry_after,
            status: Some(status),
            request_id,
        };
    }
    if status == 404 || code == "model_not_found" {
        return ModelFailure::NotFound {
            model: model.to_owned(),
            status: Some(status),
            request_id,
        };
    }
    if code == "context_length_exceeded"
        || message_lower.contains("maximum context length")
        || message_lower.contains("context length exceeded")
    {
        return ModelFailure::ContextExceeded {
            model: model.to_owned(),
            status: Some(status),
            request_id,
        };
    }
    if (500..=599).contains(&status) {
        return ModelFailure::Unavailable {
            model: model.to_owned(),
            reason: ModelUnavailableReason::ServerError,
            retry_after,
            status: Some(status),
            request_id,
        };
    }
    if status == 400 || status == 422 {
        return ModelFailure::RequestRejected {
            model: model.to_owned(),
            status: Some(status),
            request_id,
            detail: PartyText::new(response.api_error.message.clone()),
        };
    }
    tracing::warn!(
        model,
        status,
        request_id = request_id.as_deref().unwrap_or(""),
        "unrecognized OpenAI-compatible HTTP status"
    );
    ModelFailure::Unrecognized {
        model: model.to_owned(),
        status: Some(status),
        request_id,
        retryable: false,
        detail: PartyText::new(response.api_error.message.clone()),
    }
}

fn parsed_retry_after(meta: &AttemptMeta, clock: Clock) -> Option<Duration> {
    let raw = meta.retry_after.as_deref()?;
    let now = clock.wall();
    match retry_after::read(raw, meta.date.as_deref(), now) {
        RetryAfter::Until(until) => Some(until.duration_since(now).unwrap_or_default()),
        RetryAfter::NoWait => Some(Duration::ZERO),
        RetryAfter::Unparsable => None,
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::doc_markdown,
        reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
    )]

    use std::collections::BTreeMap;
    use std::time::Duration;

    use futures_util::StreamExt as _;
    use goodfetch_engine::ledger::Reservation;
    use goodfetch_model_provider::{CallContext, ModelProvider};
    use goodfetch_protocol::model::{
        ModelContent, ModelMessage, ModelRequest, ModelResponsePart, ModelToolChoice,
        ModelUnavailableReason,
    };
    use httpmock::prelude::*;
    use rstest::rstest;
    use secrecy::SecretString;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::{EndpointConfig, OpenAiCompatibleAdapter};
    use crate::classify::ModelFailure;
    use crate::test_run::with_live_run;

    fn sample_request() -> ModelRequest {
        ModelRequest {
            model: "lab/qwen3".to_owned(),
            messages: vec![
                ModelMessage::System {
                    text: "Follow instructions.".to_owned(),
                },
                ModelMessage::User {
                    content: vec![ModelContent::Text {
                        text: "Find sign-in links.".to_owned(),
                    }],
                },
            ],
            tools: Vec::new(),
            tool_choice: ModelToolChoice::Auto,
            response_schema: Some(json!({
                "type": "object",
                "required": ["candidates"],
                "additionalProperties": false,
                "properties": {
                    "candidates": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["element", "description"],
                            "additionalProperties": false,
                            "properties": {
                                "element": { "type": "string" },
                                "description": { "type": "string" }
                            }
                        }
                    }
                }
            })),
            max_output_tokens: Some(256),
        }
    }

    async fn call_sample(
        config: EndpointConfig,
        streaming: bool,
    ) -> Vec<Result<ModelResponsePart, Box<dyn std::error::Error + Send + Sync>>> {
        with_live_run(BTreeMap::new(), json!({}), move |run| async move {
            let adapter = OpenAiCompatibleAdapter::new(config, run.identity.clock(), None)
                .unwrap()
                .with_streaming(streaming);
            let reservation = Reservation::default();
            let cancel = CancellationToken::new();
            let request = sample_request();
            adapter
                .call(
                    &request,
                    CallContext {
                        run: &run.identity,
                        reservation: &reservation,
                        deadline: None,
                        cancellation: &cancel,
                    },
                )
                .collect::<Vec<_>>()
                .await
        })
        .await
    }

    /// Adapter test against `httpmock` at the declared provider's `base_url`
    /// verifying request shape (verbatim model ID, auth header, custom header,
    /// `response_format: json_schema`, `max_completion_tokens`) and a
    /// non-streamed reply.
    /// Covers: story:9-76, story:9-78
    #[test]
    fn non_streamed_request_shape_and_reply_against_httpmock() {
        goodfetch_test_support::runtime().block_on(async {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1/chat/completions")
                    .header("authorization", "Bearer test-secret-key")
                    .header("x-tenant", "acme")
                    .is_true(|req| {
                        let Ok(body) =
                            serde_json::from_slice::<serde_json::Value>(req.body().as_ref())
                        else {
                            return false;
                        };
                        body["model"] == "qwen3"
                            && body["stream"] == false
                            && body["max_completion_tokens"] == 256
                            && body["response_format"]["type"] == "json_schema"
                            && body["response_format"]["json_schema"]["name"] == "goodfetch_output"
                            && body["response_format"]["json_schema"]["strict"] == true
                    });
                then.status(200)
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "id": "chatcmpl-1",
                        "object": "chat.completion",
                        "created": 1_760_000_000_u64,
                        "model": "qwen3",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": r#"{"candidates":[{"element":"e1","description":"Sign in"}]}"#
                            },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 42,
                            "completion_tokens": 18,
                            "total_tokens": 60,
                            "prompt_tokens_details": { "cached_tokens": 5 },
                            "completion_tokens_details": { "reasoning_tokens": 3 }
                        }
                    }));
            })
            .await;

        let mut headers = BTreeMap::new();
        headers.insert("x-tenant".to_owned(), SecretString::from("acme"));
        let config = EndpointConfig::new(
            format!("{}/v1", server.base_url()),
            Some(SecretString::from("test-secret-key")),
            headers,
        );
        let parts = call_sample(config, false).await;

        mock.assert_calls_async(1).await;
        assert_eq!(parts.len(), 2);
        let Some(Ok(ModelResponsePart::Done { response })) = parts.last() else {
            panic!("expected Done part, got {parts:?}");
        };
        assert_eq!(
            response.text,
            r#"{"candidates":[{"element":"e1","description":"Sign in"}]}"#
        );
        assert_eq!(response.finish_reason, "stop");
        assert_eq!(response.usage.input_tokens, 42);
        assert_eq!(response.usage.cache_read_tokens, 5);
        assert_eq!(response.usage.output_tokens, 18);
        assert_eq!(response.usage.reasoning_tokens, 3);
        });
    }

    /// Adapter test against `httpmock` verifying SSE streamed replies assemble
    /// text deltas and trailing usage chunk cleanly.
    /// Covers: story:9-76, story:9-78
    #[test]
    fn streamed_reply_assembles_chunks_and_usage_against_httpmock() {
        goodfetch_test_support::runtime().block_on(async {
        let server = MockServer::start_async().await;
        let sse = concat!(
            "data: {\"id\":\"chatcmpl-s1\",\"object\":\"chat.completion.chunk\",\"created\":1760000000,\"model\":\"qwen3\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"{\\\"candidates\\\":\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-s1\",\"object\":\"chat.completion.chunk\",\"created\":1760000000,\"model\":\"qwen3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"[]}\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-s1\",\"object\":\"chat.completion.chunk\",\"created\":1760000000,\"model\":\"qwen3\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"chatcmpl-s1\",\"object\":\"chat.completion.chunk\",\"created\":1760000000,\"model\":\"qwen3\",\"choices\":[],\"usage\":{\"prompt_tokens\":30,\"completion_tokens\":7,\"total_tokens\":37}}\n\n",
            "data: [DONE]\n\n"
        );
        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1/chat/completions")
                    .is_true(|req| {
                        let Ok(body) =
                            serde_json::from_slice::<serde_json::Value>(req.body().as_ref())
                        else {
                            return false;
                        };
                        body["model"] == "qwen3"
                            && body["stream"] == true
                            && body["stream_options"]["include_usage"] == true
                    });
                then.status(200)
                    .header("content-type", "text/event-stream")
                    .body(sse);
            })
            .await;

        let config = EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new());
        let parts = call_sample(config, true).await;

        mock.assert_calls_async(1).await;
        assert_eq!(parts.len(), 3);
        let Some(Ok(ModelResponsePart::Done { response })) = parts.last() else {
            panic!("expected Done part, got {parts:?}");
        };
        assert_eq!(response.text, r#"{"candidates":[]}"#);
        assert_eq!(response.finish_reason, "stop");
        assert_eq!(response.usage.input_tokens, 30);
        assert_eq!(response.usage.output_tokens, 7);
        });
    }

    /// Translation-point table test (ADR 0127): maps HTTP statuses, OpenAI
    /// error types/codes/messages and `Retry-After` into `ModelFailure`,
    /// proving `async-openai`'s internal retry layer is replaced (exactly 1
    /// HTTP attempt per adapter call).
    #[rstest]
    #[case::unauthorized(
        401,
        "invalid_api_key",
        "invalid_request_error",
        "Incorrect API key",
        None,
        "unauthorized"
    )]
    #[case::funds_exhausted_429(
        429,
        "insufficient_quota",
        "insufficient_quota",
        "You exceeded your current quota",
        None,
        "funds_exhausted"
    )]
    #[case::rate_limited_with_retry_after(
        429,
        "rate_limit_exceeded",
        "requests",
        "Rate limit reached",
        Some("3"),
        "rate_limited"
    )]
    #[case::model_not_found(
        404,
        "model_not_found",
        "invalid_request_error",
        "The model does not exist",
        None,
        "not_found"
    )]
    #[case::context_exceeded(
        400,
        "context_length_exceeded",
        "invalid_request_error",
        "maximum context length exceeded",
        None,
        "context_exceeded"
    )]
    #[case::request_rejected(
        400,
        "invalid_request",
        "invalid_request_error",
        "Unknown parameter",
        None,
        "request_rejected"
    )]
    #[case::server_error_503(503, "", "server_error", "Service overloaded", None, "server_error")]
    #[case::unrecognized_418(418, "teapot", "weird_error", "I am a teapot", None, "unrecognized")]
    fn translation_point_maps_provider_errors_in_one_http_attempt(
        #[case] status: u16,
        #[case] code: &str,
        #[case] err_type: &str,
        #[case] message: &str,
        #[case] retry_after_hdr: Option<&str>,
        #[case] expected: &str,
    ) {
        goodfetch_test_support::runtime().block_on(async {
            let server = MockServer::start_async().await;
            let code_val = if code.is_empty() {
                serde_json::Value::Null
            } else {
                json!(code)
            };
            let body = json!({
                "error": {
                    "message": message,
                    "type": err_type,
                    "param": null,
                    "code": code_val
                }
            });
            let mock = server
                .mock_async(|when, then| {
                    when.method(POST).path("/v1/chat/completions");
                    let then = then
                        .status(status)
                        .header("content-type", "application/json")
                        .header("x-request-id", "req-test-123")
                        .json_body(body);
                    if let Some(hdr) = retry_after_hdr {
                        let _ = then.header("retry-after", hdr);
                    }
                })
                .await;

            let config =
                EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new());
            let parts = call_sample(config, false).await;

            // Proves async-openai's built-in retry layer is replaced: 1 attempt!
            mock.assert_calls_async(1).await;
            let Some(Err(err)) = parts.into_iter().next() else {
                panic!("expected error");
            };
            let failure = err
                .downcast::<ModelFailure>()
                .expect("adapter emits ModelFailure");
            match (expected, &*failure) {
                (
                    "unauthorized",
                    ModelFailure::Unauthorized {
                        status: Some(401), ..
                    },
                )
                | (
                    "funds_exhausted",
                    ModelFailure::FundsExhausted {
                        status: Some(429), ..
                    },
                )
                | (
                    "not_found",
                    ModelFailure::NotFound {
                        status: Some(404), ..
                    },
                )
                | (
                    "context_exceeded",
                    ModelFailure::ContextExceeded {
                        status: Some(400), ..
                    },
                )
                | (
                    "request_rejected",
                    ModelFailure::RequestRejected {
                        status: Some(400), ..
                    },
                )
                | (
                    "server_error",
                    ModelFailure::Unavailable {
                        reason: ModelUnavailableReason::ServerError,
                        status: Some(503),
                        ..
                    },
                )
                | (
                    "unrecognized",
                    ModelFailure::Unrecognized {
                        status: Some(418),
                        retryable: false,
                        ..
                    },
                ) => {}
                (
                    "rate_limited",
                    ModelFailure::Unavailable {
                        reason: ModelUnavailableReason::RateLimited,
                        retry_after: Some(wait),
                        status: Some(429),
                        request_id: Some(req_id),
                        ..
                    },
                ) => {
                    assert_eq!(*wait, Duration::from_secs(3));
                    assert_eq!(req_id, "req-test-123");
                }
                other => panic!("unexpected classification: {other:?}"),
            }
        });
    }

    /// The Tower `AttemptLayer` reserves `model_calls` and `model_tokens`
    /// against `RunCharging` BEFORE sending HTTP bytes: the first call within
    /// a Limit of 1 succeeds and settles, while a second call is refused with
    /// `ModelFailure::LimitReached` and sends ZERO HTTP requests (ADRs 0012
    /// and 0041; issue 829).
    /// Covers: story:9-76, error:limit_reached
    #[test]
    fn tower_layer_reserves_and_refuses_before_sending_http_request() {
        goodfetch_test_support::runtime().block_on(async {
            let server = MockServer::start_async().await;
            let mock = server
                .mock_async(|when, then| {
                    when.method(POST).path("/v1/chat/completions");
                    then.status(200)
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "id": "chatcmpl-lim-1",
                        "object": "chat.completion",
                        "created": 1_760_000_000_u64,
                        "model": "qwen3",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": r#"{"candidates":[]}"# },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 12,
                            "completion_tokens": 8,
                            "total_tokens": 20
                        }
                    }));
                })
                .await;

            let config =
                EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new());
            let start_params = json!({
                "limits": [
                    { "usage_kind": "model_calls", "amount": 1 },
                    { "usage_kind": "model_tokens", "amount": 2000 }
                ]
            });

            let (first_ok, second_err) =
                with_live_run(BTreeMap::new(), start_params, move |run| async move {
                    let adapter = OpenAiCompatibleAdapter::new(
                        config,
                        run.identity.clock(),
                        Some(run.charging),
                    )
                    .unwrap()
                    .with_streaming(false);
                    let reservation = Reservation::default();
                    let cancel = CancellationToken::new();
                    let request = sample_request();

                    let first: Vec<_> = adapter
                        .call(
                            &request,
                            CallContext {
                                run: &run.identity,
                                reservation: &reservation,
                                deadline: None,
                                cancellation: &cancel,
                            },
                        )
                        .collect()
                        .await;
                    let second: Vec<_> = adapter
                        .call(
                            &request,
                            CallContext {
                                run: &run.identity,
                                reservation: &reservation,
                                deadline: None,
                                cancellation: &cancel,
                            },
                        )
                        .collect()
                        .await;
                    (
                        first
                            .iter()
                            .any(|p| matches!(p, Ok(ModelResponsePart::Done { .. }))),
                        second.into_iter().next().unwrap().unwrap_err(),
                    )
                })
                .await;

            assert!(first_ok);
            let failure = second_err
                .downcast::<ModelFailure>()
                .expect("refusal emits ModelFailure");
            assert!(matches!(*failure, ModelFailure::LimitReached(_)));
            // Crucial: only 1 HTTP request reached the server; the second was stopped pre-send!
            mock.assert_calls_async(1).await;
        });
    }
}
