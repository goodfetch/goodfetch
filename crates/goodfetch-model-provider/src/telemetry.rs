//! Streaming latency and prompt-prefix immutability observer around
//! [`ModelProvider`] (spec `#4665`, ticket `#4714`).
//!
//! Captures monotonic `TTFT`, per-chunk `interChunkMs`, `TPOT` (`None`
//! whenever `output_tokens < 2`), `E2EL`, cached input tokens from
//! [`ModelTokens::cache_read_tokens`](goodfetch_protocol::model::ModelTokens::cache_read_tokens),
//! and turn-by-turn SHA-256 prompt-prefix mutations without changing
//! `goodfetch-protocol`.

use std::error::Error;
use std::fmt::{self, Write as _};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{self, BoxStream, StreamExt as _};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::sync::Mutex;
use goodfetch_protocol::model::{ModelMessage, ModelRequest, ModelResponsePart, ModelTool};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::call::{CallContext, ModelProvider};

/// Streaming timing, token-cache, and prompt-prefix telemetry recorded for one
/// [`ModelProvider::call`] invocation.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamTelemetry {
    /// Time from call start to the first streamed part (`Text` or `Done`), in
    /// milliseconds; `None` if the stream failed or ended before any part.
    pub ttft_ms: Option<f64>,
    /// Elapsed milliseconds between consecutive streamed `Text` chunks.
    pub inter_chunk_ms: Vec<f64>,
    /// Time per output token in milliseconds: `(e2el_ms - ttft_ms) / (output_tokens - 1)`.
    /// Always `None` whenever `output_tokens < 2` or `ttft_ms` is `None`.
    pub tpot_ms: Option<f64>,
    /// End-to-end latency from call start to stream completion, in milliseconds.
    pub e2el_ms: f64,
    /// Cached input tokens read from `ModelTokens::cache_read_tokens`.
    pub cached_input_tokens: u64,
    /// Output tokens read from `ModelTokens::output_tokens`.
    pub output_tokens: u64,
    /// Lowercase hex SHA-256 digest of this turn's system-plus-tool prompt prefix.
    pub prompt_prefix_sha256: String,
    /// Cumulative count of prompt-prefix SHA-256 mutations observed through this turn.
    pub prefix_mutations: u64,
}

/// Error returned by [`ObservedModelProvider::assert_zero_prefix_mutations`]
/// when the system-plus-tool prompt prefix mutated between turns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrefixMutationError {
    /// Total prefix mutations observed across the session.
    pub mutations: u64,
    /// 1-based turn index where the first mutation occurred.
    pub first_mutated_turn: usize,
    /// SHA-256 digest of the initial turn's prompt prefix.
    pub expected_sha256: String,
    /// SHA-256 digest observed on `first_mutated_turn`.
    pub actual_sha256: String,
}

impl fmt::Display for PrefixMutationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "prompt prefix mutated {} time(s) (first at turn {}: expected sha256:{}, got sha256:{})",
            self.mutations, self.first_mutated_turn, self.expected_sha256, self.actual_sha256
        )
    }
}

impl Error for PrefixMutationError {}

/// Computes time per output token (`TPOT`) in milliseconds.
///
/// Returns `None` whenever `output_tokens < 2` or `ttft_ms` is `None`.
pub fn compute_tpot_ms(ttft_ms: Option<f64>, e2el_ms: f64, output_tokens: u64) -> Option<f64> {
    if output_tokens < 2 {
        return None;
    }
    let ttft = ttft_ms?;
    let decode_ms = (e2el_ms - ttft).max(0.0);
    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts in model calls fit cleanly in IEEE-754 f64 mantissa (<= 2^53)"
    )]
    let intervals = (output_tokens - 1) as f64;
    Some(decode_ms / intervals)
}

/// Computes the canonical SHA-256 digest of a request's system-plus-tool
/// prompt prefix (`ModelMessage::System` messages and [`ModelTool`] entries).
///
/// Every component is length-prefixed with an explicit tag so altering a
/// single byte in any system message or MCP tool schema changes the digest,
/// while appending user, assistant, or tool-result turns leaves it unchanged.
pub fn prompt_prefix_sha256(request: &ModelRequest) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"goodfetch.prompt_prefix.v1\0");

    let system_messages: Vec<&str> = request
        .messages
        .iter()
        .filter_map(|message| match message {
            ModelMessage::System { text } => Some(text.as_str()),
            ModelMessage::User { .. }
            | ModelMessage::Assistant { .. }
            | ModelMessage::Tool { .. } => None,
        })
        .collect();
    update_len(&mut hasher, system_messages.len());
    for text in system_messages {
        hasher.update(b"sys:");
        update_bytes(&mut hasher, text.as_bytes());
    }

    hasher.update(b"tools:");
    update_len(&mut hasher, request.tools.len());
    for tool in &request.tools {
        hash_tool(&mut hasher, tool);
    }

    hasher.finalize().into()
}

/// Lowercase hexadecimal SHA-256 digest of a request's system-plus-tool
/// prompt prefix.
pub fn prompt_prefix_sha256_hex(request: &ModelRequest) -> String {
    hex_encode(&prompt_prefix_sha256(request))
}

fn hash_tool(hasher: &mut Sha256, tool: &ModelTool) {
    hasher.update(b"tool:");
    update_bytes(hasher, tool.name.as_bytes());
    update_bytes(hasher, tool.description.as_bytes());
    hash_canonical_json(hasher, &tool.parameters);
}

fn hash_canonical_json(hasher: &mut Sha256, value: &Value) {
    match value {
        Value::Null => hasher.update(b"null;"),
        Value::Bool(flag) => {
            hasher.update(if *flag { b"bool:1;" } else { b"bool:0;" });
        }
        Value::Number(number) => {
            hasher.update(b"num:");
            update_bytes(hasher, number.to_string().as_bytes());
        }
        Value::String(text) => {
            hasher.update(b"str:");
            update_bytes(hasher, text.as_bytes());
        }
        Value::Array(items) => {
            hasher.update(b"arr:");
            update_len(hasher, items.len());
            for item in items {
                hash_canonical_json(hasher, item);
            }
        }
        Value::Object(map) => {
            hasher.update(b"obj:");
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(left, _)| *left);
            update_len(hasher, entries.len());
            for (key, item) in entries {
                update_bytes(hasher, key.as_bytes());
                hash_canonical_json(hasher, item);
            }
        }
    }
}

fn update_len(hasher: &mut Sha256, len: usize) {
    hasher.update((len as u64).to_be_bytes());
}

fn update_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    update_len(hasher, bytes.len());
    hasher.update(bytes);
}

fn hex_encode(bytes: &[u8; 32]) -> String {
    let mut output = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn duration_ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

#[derive(Debug, Default)]
struct ObserverState {
    initial_prefix_hex: Option<String>,
    last_prefix_hash: Option<[u8; 32]>,
    first_mutation: Option<(usize, String)>,
    turn_count: usize,
    prefix_mutations: u64,
    observations: Vec<StreamTelemetry>,
}

/// Wraps any [`ModelProvider`] to capture per-call streaming latency
/// (`TTFT`, `interChunkMs`, `TPOT`, `E2EL`), cached input tokens, and
/// turn-by-turn SHA-256 prompt-prefix mutations without altering
/// `goodfetch-protocol`.
#[derive(Debug)]
pub struct ObservedModelProvider<P> {
    inner: P,
    state: Arc<Mutex<ObserverState>>,
}

impl<P> ObservedModelProvider<P> {
    /// Wraps `inner` with stream-timing and prompt-prefix observation.
    pub fn new(inner: P) -> Self {
        Self {
            inner,
            state: Arc::new(Mutex::new(ObserverState::default())),
        }
    }

    /// Borrows the wrapped provider.
    pub fn inner(&self) -> &P {
        &self.inner
    }

    /// Unwraps and returns the underlying provider.
    pub fn into_inner(self) -> P {
        self.inner
    }

    /// Returns a snapshot of every completed call's [`StreamTelemetry`], in
    /// completion order.
    pub fn observations(&self) -> Vec<StreamTelemetry> {
        self.state.lock().observations.clone()
    }

    /// Returns the most recently completed call's [`StreamTelemetry`], if any.
    pub fn last_observation(&self) -> Option<StreamTelemetry> {
        self.state.lock().observations.last().cloned()
    }

    /// Total prompt-prefix SHA-256 mutations observed across all turns so far.
    pub fn prefix_mutations(&self) -> u64 {
        self.state.lock().prefix_mutations
    }

    /// Fails when any turn altered the system-plus-tool prompt prefix relative
    /// to the preceding turn.
    pub fn assert_zero_prefix_mutations(&self) -> Result<(), PrefixMutationError> {
        let guard = self.state.lock();
        if guard.prefix_mutations == 0 {
            return Ok(());
        }
        let expected_sha256 = guard.initial_prefix_hex.clone().unwrap_or_default();
        let (first_mutated_turn, actual_sha256) = guard
            .first_mutation
            .clone()
            .unwrap_or_else(|| (guard.turn_count, String::new()));
        Err(PrefixMutationError {
            mutations: guard.prefix_mutations,
            first_mutated_turn,
            expected_sha256,
            actual_sha256,
        })
    }
}

struct ActiveCall<'a> {
    stream: BoxStream<'a, Result<ModelResponsePart, Box<dyn Error + Send + Sync>>>,
    clock: Clock,
    started_at: tokio::time::Instant,
    first_part_at: Option<tokio::time::Instant>,
    last_text_at: Option<tokio::time::Instant>,
    inter_chunk_ms: Vec<f64>,
    cached_input_tokens: u64,
    output_tokens: u64,
    prompt_prefix_sha256: String,
    prefix_mutations: u64,
    recorded: bool,
    state: Arc<Mutex<ObserverState>>,
}

impl ActiveCall<'_> {
    fn record_once(&mut self) {
        if self.recorded {
            return;
        }
        self.recorded = true;
        let ended_at = self.clock.now();
        let e2el_ms = duration_ms(ended_at.saturating_duration_since(self.started_at));
        let ttft_ms = self
            .first_part_at
            .map(|first| duration_ms(first.saturating_duration_since(self.started_at)));
        let tpot_ms = compute_tpot_ms(ttft_ms, e2el_ms, self.output_tokens);
        let telemetry = StreamTelemetry {
            ttft_ms,
            inter_chunk_ms: std::mem::take(&mut self.inter_chunk_ms),
            tpot_ms,
            e2el_ms,
            cached_input_tokens: self.cached_input_tokens,
            output_tokens: self.output_tokens,
            prompt_prefix_sha256: self.prompt_prefix_sha256.clone(),
            prefix_mutations: self.prefix_mutations,
        };
        self.state.lock().observations.push(telemetry);
    }
}

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.record_once();
        }
    }
}

impl<P: ModelProvider> ModelProvider for ObservedModelProvider<P> {
    fn call<'a>(
        &'a self,
        request: &'a ModelRequest,
        context: CallContext<'a>,
    ) -> BoxStream<'a, Result<ModelResponsePart, Box<dyn Error + Send + Sync>>> {
        let clock = context.run.clock();
        let started_at = clock.now();
        let prefix_hash = prompt_prefix_sha256(request);
        let prefix_hex = hex_encode(&prefix_hash);
        let prefix_mutations = {
            let mut guard = self.state.lock();
            guard.turn_count += 1;
            let turn = guard.turn_count;
            match guard.last_prefix_hash {
                None => {
                    guard.initial_prefix_hex = Some(prefix_hex.clone());
                    guard.last_prefix_hash = Some(prefix_hash);
                }
                Some(previous) => {
                    if previous != prefix_hash {
                        guard.prefix_mutations += 1;
                        if guard.first_mutation.is_none() {
                            guard.first_mutation = Some((turn, prefix_hex.clone()));
                        }
                        guard.last_prefix_hash = Some(prefix_hash);
                    }
                }
            }
            guard.prefix_mutations
        };

        let active = ActiveCall {
            stream: self.inner.call(request, context),
            clock,
            started_at,
            first_part_at: None,
            last_text_at: None,
            inter_chunk_ms: Vec::new(),
            cached_input_tokens: 0,
            output_tokens: 0,
            prompt_prefix_sha256: prefix_hex,
            prefix_mutations,
            recorded: false,
            state: Arc::clone(&self.state),
        };

        stream::unfold(active, |mut active| async move {
            if let Some(item) = active.stream.next().await {
                let now = active.clock.now();
                if let Ok(part) = &item {
                    if active.first_part_at.is_none() {
                        active.first_part_at = Some(now);
                    }
                    match part {
                        ModelResponsePart::Text { .. } => {
                            if let Some(prev) = active.last_text_at {
                                active
                                    .inter_chunk_ms
                                    .push(duration_ms(now.saturating_duration_since(prev)));
                            }
                            active.last_text_at = Some(now);
                        }
                        ModelResponsePart::Done { response } => {
                            active.cached_input_tokens = response.usage.cache_read_tokens;
                            active.output_tokens = response.usage.output_tokens;
                            active.record_once();
                        }
                    }
                } else {
                    active.record_once();
                }
                Some((item, active))
            } else {
                active.record_once();
                None
            }
        })
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::model::{
        ModelContent, ModelMessage, ModelRequest, ModelTool, ModelToolChoice,
    };
    use serde_json::json;

    use super::{compute_tpot_ms, prompt_prefix_sha256_hex};

    fn sample_request(system: &str, tool_desc: &str) -> ModelRequest {
        ModelRequest {
            model: "openai/gpt-5.4-nano".to_owned(),
            messages: vec![
                ModelMessage::System {
                    text: system.to_owned(),
                },
                ModelMessage::User {
                    content: vec![ModelContent::Text {
                        text: "Turn 1 user prompt".to_owned(),
                    }],
                },
            ],
            tools: vec![ModelTool {
                name: "browser_click".to_owned(),
                description: tool_desc.to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "selector": { "type": "string" },
                        "timeout_ms": { "type": "integer" }
                    },
                    "required": ["selector"]
                }),
            }],
            tool_choice: ModelToolChoice::Auto,
            response_schema: None,
            max_output_tokens: None,
        }
    }

    #[test]
    fn tpot_is_none_when_output_tokens_fewer_than_two() {
        assert_eq!(compute_tpot_ms(Some(50.0), 100.0, 0), None);
        assert_eq!(compute_tpot_ms(Some(50.0), 100.0, 1), None);
        assert_eq!(compute_tpot_ms(None, 100.0, 10), None);
    }

    #[test]
    fn tpot_divides_decode_window_by_output_tokens_minus_one() {
        let tpot = compute_tpot_ms(Some(100.0), 140.0, 3).expect("output_tokens >= 2");
        assert!((tpot - 20.0).abs() < 1e-9);
    }

    #[test]
    fn prefix_hash_ignores_appended_turns_and_detects_single_byte_prefix_change() {
        let base = sample_request("You are Goodfetch.", "Click an element.");
        let mut turn_two = base.clone();
        turn_two.messages.push(ModelMessage::Assistant {
            text: "Clicking now.".to_owned(),
            tool_calls: Vec::new(),
        });
        turn_two.messages.push(ModelMessage::User {
            content: vec![ModelContent::Text {
                text: "Next step".to_owned(),
            }],
        });

        assert_eq!(
            prompt_prefix_sha256_hex(&base),
            prompt_prefix_sha256_hex(&turn_two)
        );

        let mutated_system = sample_request("You are Goodfetch!", "Click an element.");
        assert_ne!(
            prompt_prefix_sha256_hex(&base),
            prompt_prefix_sha256_hex(&mutated_system)
        );

        let mutated_tool = sample_request("You are Goodfetch.", "Click an element!");
        assert_ne!(
            prompt_prefix_sha256_hex(&base),
            prompt_prefix_sha256_hex(&mutated_tool)
        );
    }
}
