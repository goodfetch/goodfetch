//! OpenAI-compatible Chat Completions adapter built on `async-openai`
//! (ADRs 0012, 0017, 0041, 0042, 0043, 0059, 0065, 0127 and 0129).
//!
//! Replaces `async-openai`'s built-in retry middleware with Goodfetch's own
//! Tower layer ([`transport::AttemptLayer`]) that enforces
//! [`goodfetch_engine::model_endpoint::ModelEndpoint`] egress/SSRF policy,
//! reserves against the Run's Limits via [`RunCharging::reserve`] before
//! sending every HTTP attempt, disables redirects, caps response/SSE sizes,
//! captures HTTP status and `Retry-After` / request-ID headers without logging
//! raw response bodies, and delegates retries to
//! [`crate::driver::ModelDriver`].
//!
//! Size: one concern, translating Goodfetch's provider-agnostic model request,
//! structured-output, tool-call, SSE streaming, usage, and error contract onto
//! `async-openai`'s Chat Completions wire types without splitting tightly
//! coupled wire conversions across extra files.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_openai::Client;
use async_openai::config::Config;
use async_openai::error::{ApiErrorResponse, OpenAIError};
use async_openai::middleware::ReqwestService;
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
use goodfetch_engine::deadline::{Deadline, safe_end};
use goodfetch_engine::ledger::{ChargeError, Refusal, RunCharging};
use goodfetch_engine::model_endpoint::ModelEndpoint;
use goodfetch_engine::retry_after::{self, RetryAfter};
use goodfetch_engine::sync::Mutex;
use goodfetch_model_provider::{CallContext, ModelProvider};
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::model::{
    ModelContent, ModelMessage, ModelReference, ModelRequest, ModelResponse, ModelResponsePart,
    ModelTokens, ModelTool, ModelToolCall, ModelToolChoice, ModelUnavailableReason,
    is_forbidden_provider_header,
};
use goodfetch_protocol::usage::MODEL_TOKENS;
use http::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::oneshot;
use tower_layer::Layer as _;

use crate::classify::{ModelFailure, PartyText};
use crate::usage::{
    DEFAULT_MAX_OUTPUT_TOKENS, MAX_RESERVABLE_TOKENS, estimate_bytes_tokens, estimate_input_tokens,
    estimate_output_tokens, estimate_worst_case_tokens,
};

mod transport;

#[cfg(test)]
mod tests;

use transport::{
    ActiveReservations, AttemptError, AttemptLayer, AttemptLifecycle, AttemptMeta, AttemptState,
    MAX_RESPONSE_BODY_BYTES, ParsedHttpError, build_http_client,
};

/// Maximum distinct tool calls accumulated in one streamed reply.
const MAX_TOOL_CALLS: usize = 256;

/// Endpoint configuration for an OpenAI-compatible provider (ADR 0065 / 0101):
/// holds the declared `base_url` and already-resolved Secret credentials as
/// validated, sensitivity-marked HTTP headers, never reading ambient
/// environment variables.
#[derive(Clone)]
pub struct EndpointConfig {
    base_url: String,
    api_key: Option<SecretString>,
    empty_key: SecretString,
    header_names: Vec<String>,
    validated_headers: HeaderMap,
}

impl fmt::Debug for EndpointConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EndpointConfig")
            .field("base_url", &self.base_url)
            .field("has_api_key", &self.api_key.is_some())
            .field("header_names", &self.header_names)
            .finish_non_exhaustive()
    }
}

impl EndpointConfig {
    /// Creates a validated endpoint config targeting `base_url` with optional
    /// resolved `api_key` and extra secret `headers`.
    ///
    /// # Errors
    ///
    /// Returns [`ModelFailure::SettingInvalid`] if `api_key` or any custom
    /// header contains invalid HTTP header bytes (such as CR/LF), if a header
    /// name is invalid, or if `headers` attempts to override `Authorization`,
    /// `Host`, or `Content-Length`. Never echoes rejected secret values.
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<SecretString>,
        headers: BTreeMap<String, SecretString>,
    ) -> Result<Self, ModelFailure> {
        let trimmed = base_url.into().trim_end_matches('/').to_owned();
        let mut validated_headers = HeaderMap::new();
        if let Some(key) = &api_key {
            let mut value = HeaderValue::from_str(&format!("Bearer {}", key.expose_secret()))
                .map_err(|_| ModelFailure::SettingInvalid {
                    key: "ai.providers.api_key".to_owned(),
                    reason: "resolved API key contains characters disallowed in HTTP headers (such as CR/LF)".to_owned(),
                    fix: Some("Trim whitespace and newlines from the stored API key secret.".to_owned()),
                })?;
            value.set_sensitive(true);
            validated_headers.insert(AUTHORIZATION, value);
        }
        let mut header_names = Vec::with_capacity(headers.len());
        for (name, secret) in headers {
            if is_forbidden_provider_header(&name) {
                return Err(ModelFailure::SettingInvalid {
                    key: format!("ai.providers.headers.{name}"),
                    reason: format!("header `{name}` may not be overridden by provider `headers`"),
                    fix: Some(
                        "Pass API credentials via `api_key` and omit reserved framing headers."
                            .to_owned(),
                    ),
                });
            }
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                ModelFailure::SettingInvalid {
                    key: format!("ai.providers.headers.{name}"),
                    reason: format!("`{name}` is not a valid HTTP header name"),
                    fix: None,
                }
            })?;
            let mut header_value =
                HeaderValue::from_str(secret.expose_secret()).map_err(|_| {
                    ModelFailure::SettingInvalid {
                        key: format!("ai.providers.headers.{name}"),
                        reason: format!(
                            "resolved value for header `{name}` contains characters disallowed in HTTP headers (such as CR/LF)"
                        ),
                        fix: Some(
                            "Trim whitespace and newlines from the stored header secret.".to_owned(),
                        ),
                    }
                })?;
            header_value.set_sensitive(true);
            validated_headers.insert(header_name, header_value);
            header_names.push(name);
        }
        Ok(Self {
            base_url: trimmed,
            api_key,
            empty_key: SecretString::from(String::new()),
            header_names,
            validated_headers,
        })
    }

    /// The provider's base URL with any trailing slash trimmed.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl Config for EndpointConfig {
    fn headers(&self) -> HeaderMap {
        self.validated_headers.clone()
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

/// One completed attempt's single-copy response plus text-delta offsets for
/// streaming out [`ModelResponsePart::Text`] slices without 2× buffering.
struct CompletedAttempt {
    response: ModelResponse,
    chunk_ends: Vec<usize>,
}

/// OpenAI-compatible Chat Completions adapter implementing [`ModelProvider`]
/// (ADRs 0012, 0017, 0042, 0043, 0065 and 0129).
pub struct OpenAiCompatibleAdapter {
    config: EndpointConfig,
    endpoint: ModelEndpoint,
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
    /// Creates an adapter targeting `config.base_url()`, routing TCP/DNS
    /// through `endpoint` (`ConfiguredKind::ModelProvider`), verifying TLS
    /// against `endpoint.trust()` (`tls.trusted_cas`) on `clock`, disabling
    /// HTTP redirects, bounding connect/read timeouts, and optionally
    /// journaling per-attempt reservations through `charging`.
    ///
    /// # Errors
    ///
    /// Returns [`ModelFailure::Internal`] if the underlying HTTP client fails
    /// to initialize.
    pub fn new(
        config: EndpointConfig,
        endpoint: ModelEndpoint,
        clock: Clock,
        charging: Option<RunCharging>,
    ) -> Result<Self, ModelFailure> {
        let http = build_http_client(&endpoint, clock)?;
        Ok(Self {
            config,
            endpoint,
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
    /// every Tower-layer reservation cooperatively on completion, error,
    /// timeout, cancellation, or external drop (never leaking `MODEL_CALLS` or
    /// `MODEL_TOKENS`).
    async fn execute_attempt(
        &self,
        request: &ModelRequest,
        context: CallContext<'_>,
    ) -> Result<CompletedAttempt, ModelFailure> {
        let input_tokens_estimate = estimate_input_tokens(request);
        let worst_tokens = estimate_worst_case_tokens(request);
        let started = self.clock.now();
        let attempt_end = context
            .deadline
            .and_then(|deadline| safe_end(started, deadline.duration()));
        let state = Arc::new(AttemptState {
            base_url: self.config.base_url().to_owned(),
            endpoint: self.endpoint.clone(),
            streaming: self.streaming,
            charging: self.charging.clone(),
            owner: context.run.owner().clone(),
            input_tokens_estimate,
            worst_tokens,
            cancellation: context.cancellation.clone(),
            meta: Mutex::new(AttemptMeta::default()),
            lifecycle: Mutex::new(AttemptLifecycle::default()),
        });
        let guard = ReservationGuard {
            state: Arc::clone(&state),
        };
        let service = AttemptLayer {
            state: Arc::clone(&state),
        }
        .layer(ReqwestService::new(self.http.clone()));
        let client =
            Client::build(self.http.clone(), self.config.clone()).with_http_service(service);

        let chat_request = build_chat_request(request, self.streaming);
        let work = async {
            if self.streaming {
                self.run_streamed(&client, chat_request, &request.model, &state)
                    .await
            } else {
                self.run_complete(&client, chat_request, request).await
            }
        };

        let outcome = match attempt_end {
            Some(end) => {
                tokio::select! {
                    biased;
                    () = context.cancellation.cancelled() => Err(AttemptError::Cancelled.into()),
                    res = work => res,
                    () = self.clock.sleep_until(end) => Err(AttemptError::TimedOut.into()),
                }
            }
            None => {
                tokio::select! {
                    biased;
                    () = context.cancellation.cancelled() => Err(AttemptError::Cancelled.into()),
                    res = work => res,
                }
            }
        };

        let meta = state.meta.lock().clone();
        match outcome {
            Ok(completed) => {
                let tokens = &completed.response.usage;
                let total_tokens = tokens
                    .input_tokens
                    .saturating_add(tokens.output_tokens)
                    .min(MAX_RESERVABLE_TOKENS);
                settle_via_owner(&state, 1, total_tokens).await;
                drop(guard);
                Ok(completed)
            }
            Err(error) => {
                let (calls_cost, tokens_cost) = fallback_settlement(&state);
                settle_via_owner(&state, calls_cost, tokens_cost).await;
                drop(guard);
                if matches!(&error, OpenAIError::Boxed(b) if matches!(b.downcast_ref::<AttemptError>(), Some(AttemptError::TimedOut)))
                {
                    let elapsed = self.clock.now().saturating_duration_since(started);
                    let deadline = context.deadline.cloned().unwrap_or_else(|| {
                        Deadline::declared(&goodfetch_protocol::settings::TIMEOUT_MODEL)
                    });
                    return Err(ModelFailure::DeadlineExceeded(Box::new(
                        deadline.exceeded(WaitedFor::ANSWER, elapsed),
                    )));
                }
                Err(translate_error(error, &request.model, &meta, self.clock))
            }
        }
    }

    async fn run_complete(
        &self,
        client: &Client<EndpointConfig>,
        chat_request: CreateChatCompletionRequest,
        request: &ModelRequest,
    ) -> Result<CompletedAttempt, OpenAIError> {
        let response = client.chat().create(chat_request).await?;
        let mapped = map_complete_response(response, request)?;
        let chunk_ends = if mapped.text.is_empty() {
            Vec::new()
        } else {
            vec![mapped.text.len()]
        };
        Ok(CompletedAttempt {
            response: mapped,
            chunk_ends,
        })
    }

    async fn run_streamed(
        &self,
        client: &Client<EndpointConfig>,
        chat_request: CreateChatCompletionRequest,
        _model_ref: &str,
        state: &Arc<AttemptState>,
    ) -> Result<CompletedAttempt, OpenAIError> {
        let mut stream = client.chat().create_stream(chat_request).await?;
        let mut full_text = String::new();
        let mut chunk_ends: Vec<usize> = Vec::new();
        let mut refusal: Option<String> = None;
        let mut finish_reason: Option<String> = None;
        let mut usage: Option<ModelTokens> = None;
        let mut tool_calls: BTreeMap<u32, ModelToolCall> = BTreeMap::new();
        let mut accumulated_bytes: usize = 0;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if let Some(chunk_usage) = chunk.usage {
                let mapped = map_usage(&chunk_usage);
                state.lifecycle.lock().observed_usage = Some(mapped.clone());
                usage = Some(mapped);
            }
            for choice in chunk.choices {
                // Only primary choice index 0 belongs to the single completion;
                // never concatenate parallel choices into one reply.
                if choice.index != 0 {
                    continue;
                }
                if let Some(piece) = choice.delta.content
                    && !piece.is_empty()
                {
                    charge_accumulated_bytes(&mut accumulated_bytes, piece.len())?;
                    full_text.push_str(&piece);
                    chunk_ends.push(full_text.len());
                    state.lifecycle.lock().streamed_bytes = accumulated_bytes;
                }
                if let Some(refusal_piece) = choice.delta.refusal {
                    charge_accumulated_bytes(&mut accumulated_bytes, refusal_piece.len())?;
                    refusal
                        .get_or_insert_with(String::new)
                        .push_str(&refusal_piece);
                    state.lifecycle.lock().streamed_bytes = accumulated_bytes;
                }
                if let Some(deltas) = choice.delta.tool_calls {
                    for delta in deltas {
                        if !tool_calls.contains_key(&delta.index)
                            && tool_calls.len() >= MAX_TOOL_CALLS
                        {
                            return Err(AttemptError::ResponseTooLarge.into());
                        }
                        let entry =
                            tool_calls
                                .entry(delta.index)
                                .or_insert_with(|| ModelToolCall {
                                    id: String::new(),
                                    name: String::new(),
                                    arguments: String::new(),
                                });
                        if let Some(id) = delta.id {
                            charge_accumulated_bytes(&mut accumulated_bytes, id.len())?;
                            entry.id = id;
                        }
                        if let Some(function) = delta.function {
                            if let Some(name) = function.name {
                                charge_accumulated_bytes(&mut accumulated_bytes, name.len())?;
                                entry.name.push_str(&name);
                            }
                            if let Some(arguments) = function.arguments {
                                charge_accumulated_bytes(&mut accumulated_bytes, arguments.len())?;
                                entry.arguments.push_str(&arguments);
                            }
                        }
                        state.lifecycle.lock().streamed_bytes = accumulated_bytes;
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

        let tool_calls_vec: Vec<ModelToolCall> = tool_calls.into_values().collect();
        let final_usage = usage.unwrap_or_else(|| ModelTokens {
            input_tokens: state.input_tokens_estimate,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: estimate_output_tokens(&full_text, &tool_calls_vec, refusal.as_deref()),
            reasoning_tokens: 0,
        });

        let response = ModelResponse {
            text: full_text,
            tool_calls: tool_calls_vec,
            finish_reason,
            refusal,
            usage: final_usage,
        };
        Ok(CompletedAttempt {
            response,
            chunk_ends,
        })
    }
}

fn charge_accumulated_bytes(total: &mut usize, added: usize) -> Result<(), OpenAIError> {
    *total = total.saturating_add(added);
    if *total > MAX_RESPONSE_BODY_BYTES {
        return Err(AttemptError::ResponseTooLarge.into());
    }
    Ok(())
}

impl ModelProvider for OpenAiCompatibleAdapter {
    fn call<'a>(
        &'a self,
        request: &'a ModelRequest,
        context: CallContext<'a>,
    ) -> BoxStream<'a, Result<ModelResponsePart, Box<dyn Error + Send + Sync>>> {
        let fut = async move {
            match self.execute_attempt(request, context).await {
                Ok(completed) => emit_completed_parts(completed),
                Err(failure) => stream::once(std::future::ready(Err(
                    Box::new(failure) as Box<dyn Error + Send + Sync>
                )))
                .boxed(),
            }
        };
        stream::once(fut).flatten().boxed()
    }
}

/// Fail-safe drop guard ensuring any unsettled `MODEL_CALLS`/`MODEL_TOKENS`
/// reservation is returned via an owner-tracked task even if `execute_attempt`
/// is dropped externally (for example by an enclosing deadline or `$/cancel`).
struct ReservationGuard {
    state: Arc<AttemptState>,
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        let (active, calls_cost, tokens_cost) = {
            let mut lifecycle = self.state.lifecycle.lock();
            lifecycle.abandoned = true;
            let active = lifecycle.reservations.take();
            let (calls_cost, tokens_cost) = compute_fallback_settlement(&lifecycle, &self.state);
            (active, calls_cost, tokens_cost)
        };
        if let (Some(charging), Some(active)) = (self.state.charging.clone(), active) {
            let worst_tokens = self.state.worst_tokens;
            self.state.owner.spawn(async move {
                settle_reservations(
                    Some(&charging),
                    Some(active),
                    calls_cost,
                    tokens_cost,
                    worst_tokens,
                )
                .await;
            });
        }
    }
}

fn fallback_settlement(state: &Arc<AttemptState>) -> (u64, u64) {
    let lifecycle = state.lifecycle.lock();
    compute_fallback_settlement(&lifecycle, state)
}

fn compute_fallback_settlement(lifecycle: &AttemptLifecycle, state: &AttemptState) -> (u64, u64) {
    if !lifecycle.sent {
        return (0, 0);
    }
    if let Some(usage) = &lifecycle.observed_usage {
        let tokens = usage
            .input_tokens
            .saturating_add(usage.output_tokens)
            .min(MAX_RESERVABLE_TOKENS);
        return (1, tokens);
    }
    if lifecycle.received_2xx && lifecycle.streamed_bytes > 0 {
        let tokens = state
            .input_tokens_estimate
            .saturating_add(estimate_bytes_tokens(lifecycle.streamed_bytes))
            .min(state.worst_tokens);
        return (1, tokens);
    }
    (1, 0)
}

async fn settle_via_owner(state: &Arc<AttemptState>, calls: u64, tokens: u64) {
    let active = {
        let mut lifecycle = state.lifecycle.lock();
        lifecycle.abandoned = true;
        lifecycle.reservations.take()
    };
    let (Some(charging), Some(active)) = (state.charging.clone(), active) else {
        return;
    };
    let worst_tokens = state.worst_tokens;
    let (tx, rx) = oneshot::channel();
    state.owner.spawn(async move {
        settle_reservations(Some(&charging), Some(active), calls, tokens, worst_tokens).await;
        let _ = tx.send(());
    });
    let _ = rx.await;
}

fn emit_completed_parts(
    completed: CompletedAttempt,
) -> BoxStream<'static, Result<ModelResponsePart, Box<dyn Error + Send + Sync>>> {
    struct EmitState {
        response: Option<ModelResponse>,
        chunk_ends: Vec<usize>,
        next_index: usize,
        prev_offset: usize,
    }

    let state = EmitState {
        response: Some(completed.response),
        chunk_ends: completed.chunk_ends,
        next_index: 0,
        prev_offset: 0,
    };

    stream::unfold(state, |mut state| async move {
        if state.next_index < state.chunk_ends.len() {
            let end = state.chunk_ends[state.next_index];
            let start = state.prev_offset;
            state.next_index += 1;
            state.prev_offset = end;
            let text = state
                .response
                .as_ref()
                .map(|response| response.text[start..end].to_owned())
                .unwrap_or_default();
            return Some((Ok(ModelResponsePart::Text { text }), state));
        }
        let response = state.response.take()?;
        Some((Ok(ModelResponsePart::Done { response }), state))
    })
    .boxed()
}

async fn settle_reservations(
    charging: Option<&RunCharging>,
    reservations: Option<ActiveReservations>,
    calls: u64,
    tokens: u64,
    worst_tokens: u64,
) {
    let (Some(charging), Some(active)) = (charging, reservations) else {
        return;
    };
    if let Err(error) = charging.settle(active.calls, calls).await {
        tracing::warn!(%error, "could not settle `model_calls` reservation");
    }
    if let Some(token_res) = active.tokens {
        let capped_tokens = tokens.min(MAX_RESERVABLE_TOKENS);
        if let Err(error) = charging
            .settle(token_res, capped_tokens.min(worst_tokens))
            .await
        {
            tracing::warn!(%error, "could not settle `model_tokens` reservation");
        }
        if let Some(excess) = capped_tokens.checked_sub(worst_tokens)
            && excess > 0
            && let Err(error) = charging.charge(MODEL_TOKENS, excess).await
        {
            tracing::warn!(
                %error,
                excess,
                "could not charge excess `model_tokens` beyond worst-case reservation"
            );
        }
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
    let max_completion_tokens = Some(
        u32::try_from(
            request
                .max_output_tokens
                .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS),
        )
        .unwrap_or(u32::MAX),
    );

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
    request: &ModelRequest,
) -> Result<ModelResponse, OpenAIError> {
    let choice = response.choices.into_iter().next().ok_or_else(|| {
        OpenAIError::InvalidArgument("provider response carried no choices".to_owned())
    })?;
    let tool_calls: Vec<ModelToolCall> = choice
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
    let text = choice.message.content.unwrap_or_default();
    let refusal = choice.message.refusal;
    let usage = response.usage.as_ref().map_or_else(
        || ModelTokens {
            input_tokens: estimate_input_tokens(request),
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: estimate_output_tokens(&text, &tool_calls, refusal.as_deref()),
            reasoning_tokens: 0,
        },
        map_usage,
    );
    Ok(ModelResponse {
        text,
        tool_calls,
        finish_reason,
        refusal,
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
            Ok(attempt) => translate_attempt_error(*attempt, model, meta, clock),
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
            retry_after: parsed_retry_after(meta, clock),
            status: meta.status,
            request_id: meta.request_id.clone(),
        },
        OpenAIError::JSONDeserialize(_, _) => {
            if let Some(status) = meta.status
                && !(200..300).contains(&status)
            {
                return classify_http_error(
                    &ParsedHttpError {
                        status,
                        code: None,
                        kind: None,
                        message: None,
                    },
                    model,
                    meta,
                    clock,
                );
            }
            tracing::warn!(
                model,
                status = meta.status,
                "malformed or truncated JSON response from openai_compatible provider"
            );
            ModelFailure::Unavailable {
                model: model.to_owned(),
                reason: ModelUnavailableReason::Unreachable,
                retry_after: parsed_retry_after(meta, clock),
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

fn translate_attempt_error(
    attempt: AttemptError,
    model: &str,
    meta: &AttemptMeta,
    clock: Clock,
) -> ModelFailure {
    match attempt {
        AttemptError::Cancelled => ModelFailure::Cancelled,
        AttemptError::TimedOut => ModelFailure::DeadlineExceeded(Box::new(
            Deadline::declared(&goodfetch_protocol::settings::TIMEOUT_MODEL)
                .exceeded(WaitedFor::ANSWER, Duration::ZERO),
        )),
        AttemptError::Charge(ChargeError::Refused(Refusal::Reached(reached))) => {
            ModelFailure::LimitReached(reached)
        }
        AttemptError::Charge(ChargeError::Refused(Refusal::NotUnderstood(limit))) => {
            ModelFailure::LimitNotUnderstood(limit)
        }
        AttemptError::Charge(other) => {
            ModelFailure::Internal(format!("model reservation failed: {other}"))
        }
        AttemptError::EgressRefused(refused) => ModelFailure::EgressRefused(refused),
        AttemptError::RedirectRefused(status) => ModelFailure::RequestRejected {
            model: model.to_owned(),
            status: Some(status),
            request_id: meta.request_id.clone(),
            detail: PartyText::new(format!("HTTP {status} redirect refused")),
        },
        AttemptError::HttpError(parsed) => classify_http_error(&parsed, model, meta, clock),
        AttemptError::ResponseTooLarge => ModelFailure::Unrecognized {
            model: model.to_owned(),
            status: meta.status,
            request_id: meta.request_id.clone(),
            retryable: false,
            detail: PartyText::new("provider response exceeded maximum allowed size"),
        },
        AttemptError::MalformedResponse => {
            tracing::warn!(
                model,
                status = meta.status,
                "malformed JSON response from openai_compatible provider"
            );
            ModelFailure::Unavailable {
                model: model.to_owned(),
                reason: ModelUnavailableReason::Unreachable,
                retry_after: parsed_retry_after(meta, clock),
                status: meta.status,
                request_id: meta.request_id.clone(),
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
    classify_http_error(
        &ParsedHttpError {
            status: response.status_code.as_u16(),
            code: response.api_error.code.clone(),
            kind: response.api_error.r#type.clone(),
            message: Some(response.api_error.message.clone()),
        },
        model,
        meta,
        clock,
    )
}

fn classify_http_error(
    error: &ParsedHttpError,
    model: &str,
    meta: &AttemptMeta,
    clock: Clock,
) -> ModelFailure {
    let status = error.status;
    let code = error
        .code
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let kind = error
        .kind
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let message_lower = error
        .message
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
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
            detail: PartyText::new(error.message.clone().unwrap_or_default()),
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
        detail: PartyText::new(error.message.clone().unwrap_or_default()),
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
