//! Model call Usage accumulation, worst-case token reservation estimation,
//! OpenTelemetry `GenAI` `tracing` spans, and Run trace provenance entries
//! (ADRs 0041, 0101 and 0132).

use goodfetch_engine::run_trace::RunTrace;
use goodfetch_protocol::model::{
    ModelContent, ModelMessage, ModelRequest, ModelTokens, ModelToolCall,
};
use goodfetch_protocol::run::{ModelCounts, ModelUsage, RunId, UsageAmount};
use serde_json::json;

/// Default maximum output tokens reserved and sent as `max_completion_tokens`
/// when a request does not specify `max_output_tokens` (spec #602:
/// `ai.max_output_tokens` default is 4,096).
pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 4_096;

/// Upper bound on any single token reservation/charge so signed Usage ledger
/// deltas (`i64`) never clamp and zero out `usage_totals` on settlement.
pub const MAX_RESERVABLE_TOKENS: u64 = i64::MAX as u64;

/// Conservative token estimate per image input covering high-resolution vision
/// tiling across OpenAI-compatible providers.
const IMAGE_TOKENS: u64 = 1_600;

/// Per-message chat framing overhead tokens (role + delimiters).
const MESSAGE_FRAMING_TOKENS: u64 = 4;

/// Estimates a conservative upper bound on the input tokens of `request`
/// before sending. Uses UTF-8 byte length (`>= 1` token per byte is a safe
/// upper bound for BPE/tiktoken across ASCII, punctuation, DOM snapshots and
/// CJK/multibyte text) plus per-message framing and image estimates, clamped
/// to [`MAX_RESERVABLE_TOKENS`]. Always returns at least 1.
#[must_use]
pub fn estimate_input_tokens(request: &ModelRequest) -> u64 {
    let mut bytes: usize = 0;
    let mut images: u64 = 0;
    for message in &request.messages {
        match message {
            ModelMessage::System { text } | ModelMessage::Tool { text, .. } => {
                bytes = bytes.saturating_add(text.len());
            }
            ModelMessage::User { content } => {
                for part in content {
                    match part {
                        ModelContent::Text { text } => {
                            bytes = bytes.saturating_add(text.len());
                        }
                        ModelContent::Image { .. } => {
                            images = images.saturating_add(1);
                        }
                    }
                }
            }
            ModelMessage::Assistant { text, tool_calls } => {
                bytes = bytes.saturating_add(text.len());
                for call in tool_calls {
                    bytes = bytes
                        .saturating_add(call.name.len())
                        .saturating_add(call.arguments.len());
                }
            }
        }
    }
    for tool in &request.tools {
        bytes = bytes
            .saturating_add(tool.name.len())
            .saturating_add(tool.description.len())
            .saturating_add(tool.parameters.to_string().len());
    }
    if let Some(schema) = &request.response_schema {
        bytes = bytes.saturating_add(schema.to_string().len());
    }
    let text_tokens = u64::try_from(bytes).unwrap_or(MAX_RESERVABLE_TOKENS);
    let framing_tokens = u64::try_from(request.messages.len())
        .unwrap_or(MAX_RESERVABLE_TOKENS)
        .saturating_mul(MESSAGE_FRAMING_TOKENS);
    let image_tokens = images.saturating_mul(IMAGE_TOKENS);
    text_tokens
        .saturating_add(framing_tokens)
        .saturating_add(image_tokens)
        .clamp(1, MAX_RESERVABLE_TOKENS)
}

/// Estimates the worst-case total token count (`input + max_output_tokens`)
/// reserved against the Run's `model_tokens` Limits before an HTTP attempt is
/// sent (ADR 0041). Clamped to `[1, MAX_RESERVABLE_TOKENS]`.
#[must_use]
pub fn estimate_worst_case_tokens(request: &ModelRequest) -> u64 {
    let input = estimate_input_tokens(request);
    let max_output = request
        .max_output_tokens
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    input
        .saturating_add(max_output)
        .clamp(1, MAX_RESERVABLE_TOKENS)
}

/// Estimates fallback output tokens when a provider omits `usage` (common on
/// local OpenAI-compatible servers) or truncates a stream before sending the
/// trailing usage chunk.
#[must_use]
pub fn estimate_output_tokens(
    text: &str,
    tool_calls: &[ModelToolCall],
    refusal: Option<&str>,
) -> u64 {
    let mut bytes = text.len();
    for call in tool_calls {
        bytes = bytes
            .saturating_add(call.name.len())
            .saturating_add(call.arguments.len());
    }
    if let Some(refusal) = refusal {
        bytes = bytes.saturating_add(refusal.len());
    }
    estimate_bytes_tokens(bytes)
}

/// Conservative token estimate for `bytes` of generated text/tool-call payload.
#[must_use]
pub fn estimate_bytes_tokens(bytes: usize) -> u64 {
    if bytes == 0 {
        return 0;
    }
    u64::try_from(bytes.div_ceil(3)).unwrap_or(MAX_RESERVABLE_TOKENS)
}

/// Adds one answered model attempt's token counts into `usage` (both total
/// counts and `by_model[model]`), preserving ADR 0101's `GenAI` semantics.
pub fn record_tokens(usage: &mut ModelUsage, model: &str, tokens: &ModelTokens) {
    add_counts(&mut usage.counts, tokens);
    let entry = usage.by_model.entry(model.to_owned()).or_default();
    add_counts(entry, tokens);
}

/// Adds one failed model attempt to `usage.calls` (ADR 0101: retries and
/// Repairs are counted in `calls`).
pub fn record_failed_attempt(usage: &mut ModelUsage, model: &str) {
    usage.counts.calls = usage.counts.calls.saturating_add(1);
    let entry = usage.by_model.entry(model.to_owned()).or_default();
    entry.calls = entry.calls.saturating_add(1);
}

/// Merges `other` into `target` (preserving `None` price whenever either side
/// is unpriced, never returning a partial price sum — ADR 0101).
pub fn merge_usage(target: &mut ModelUsage, other: &ModelUsage) {
    merge_counts(&mut target.counts, &other.counts);
    for (model, counts) in &other.by_model {
        let entry = target.by_model.entry(model.clone()).or_default();
        merge_counts(entry, counts);
    }
}

/// Opens a bounded-field OpenTelemetry `GenAI` `tracing` span for one model call
/// (ADR 0101, RT-18; STYLE.md: never includes prompts, completions or secrets).
#[must_use]
pub fn genai_call_span(run_id: &RunId, model: &str, journaled: bool) -> tracing::Span {
    let provider = model
        .split_once('/')
        .map_or("unknown", |(provider, _)| provider);
    tracing::info_span!(
        "gen_ai.chat",
        "gen_ai.operation.name" = "chat",
        "gen_ai.system" = provider,
        "gen_ai.request.model" = model,
        run_id = %run_id,
        journaled,
        "gen_ai.usage.input_tokens" = tracing::field::Empty,
        "gen_ai.usage.output_tokens" = tracing::field::Empty,
        attempts = tracing::field::Empty,
        outcome = tracing::field::Empty,
    )
}

/// Records the outcome metrics of a model call on its [`genai_call_span`].
pub fn finish_genai_span(
    span: &tracing::Span,
    tokens: Option<&ModelTokens>,
    attempts: u32,
    outcome: &str,
) {
    span.record("attempts", attempts);
    span.record("outcome", outcome);
    if let Some(tokens) = tokens {
        span.record("gen_ai.usage.input_tokens", tokens.input_tokens);
        span.record("gen_ai.usage.output_tokens", tokens.output_tokens);
    }
}

/// Records a redacted Provenance entry for one completed model call in the
/// Run's trace (`trace/provenance.jsonl`, ADR 0101; no prompts or secrets).
///
/// # Cancel safety
///
/// Dropping the future may leave the entry buffered in the trace writer.
pub async fn record_provenance(
    trace: &RunTrace,
    model: &str,
    usage: &ModelUsage,
    journaled: bool,
    finish_reason: Option<&str>,
) {
    if !trace.logs_provenance() {
        return;
    }
    let provider = model
        .split_once('/')
        .map_or("unknown", |(provider, _)| provider);
    let entry = json!({
        "kind": "model_call",
        "provider": provider,
        "model": model,
        "journaled": journaled,
        "calls": usage.counts.calls,
        "tokens": usage.counts.tokens,
        "input_tokens": usage.counts.parts.input_tokens,
        "cache_read_tokens": usage.counts.parts.cache_read_tokens,
        "cache_write_tokens": usage.counts.parts.cache_write_tokens,
        "output_tokens": usage.counts.parts.output_tokens,
        "reasoning_tokens": usage.counts.parts.reasoning_tokens,
        "price": usage.counts.price,
        "finish_reason": finish_reason,
    });
    if let Err(error) = trace.provenance(entry).await {
        tracing::warn!(%error, "could not write model_call provenance entry");
    }
}

fn add_counts(counts: &mut ModelCounts, tokens: &ModelTokens) {
    let total = tokens.input_tokens.saturating_add(tokens.output_tokens);
    counts.calls = counts.calls.saturating_add(1);
    counts.tokens = counts.tokens.saturating_add(total);
    counts.parts.input_tokens = counts
        .parts
        .input_tokens
        .saturating_add(tokens.input_tokens);
    counts.parts.cache_read_tokens = counts
        .parts
        .cache_read_tokens
        .saturating_add(tokens.cache_read_tokens);
    counts.parts.cache_write_tokens = counts
        .parts
        .cache_write_tokens
        .saturating_add(tokens.cache_write_tokens);
    counts.parts.output_tokens = counts
        .parts
        .output_tokens
        .saturating_add(tokens.output_tokens);
    counts.parts.reasoning_tokens = counts
        .parts
        .reasoning_tokens
        .saturating_add(tokens.reasoning_tokens);
}

fn merge_counts(target: &mut ModelCounts, other: &ModelCounts) {
    let target_empty = target.calls == 0 && target.tokens == 0 && target.price.is_none();
    let other_empty = other.calls == 0 && other.tokens == 0 && other.price.is_none();
    target.calls = target.calls.saturating_add(other.calls);
    target.tokens = target.tokens.saturating_add(other.tokens);
    target.parts.input_tokens = target
        .parts
        .input_tokens
        .saturating_add(other.parts.input_tokens);
    target.parts.cache_read_tokens = target
        .parts
        .cache_read_tokens
        .saturating_add(other.parts.cache_read_tokens);
    target.parts.cache_write_tokens = target
        .parts
        .cache_write_tokens
        .saturating_add(other.parts.cache_write_tokens);
    target.parts.output_tokens = target
        .parts
        .output_tokens
        .saturating_add(other.parts.output_tokens);
    target.parts.reasoning_tokens = target
        .parts
        .reasoning_tokens
        .saturating_add(other.parts.reasoning_tokens);
    target.price = match (target_empty, other_empty, target.price.take(), &other.price) {
        (true, _, _, other_price) => other_price.clone(),
        (_, true, target_price, _) => target_price,
        (false, false, Some(a), Some(b)) if a.currency == b.currency => Some(UsageAmount {
            currency: a.currency,
            amount: a.amount.saturating_add(b.amount),
        }),
        _ => None,
    };
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::model::{
        ModelContent, ModelMessage, ModelRequest, ModelTokens, ModelToolChoice,
    };
    use goodfetch_protocol::run::{ModelCounts, ModelUsage, UsageAmount};

    use super::{
        DEFAULT_MAX_OUTPUT_TOKENS, IMAGE_TOKENS, MAX_RESERVABLE_TOKENS, MESSAGE_FRAMING_TOKENS,
        estimate_worst_case_tokens, merge_usage, record_failed_attempt, record_tokens,
    };

    #[test]
    fn worst_case_token_estimate_is_conservative_and_clamped_to_i64_max() {
        let request = ModelRequest {
            model: "lab/qwen3".to_owned(),
            messages: vec![
                ModelMessage::System {
                    text: "abcd".repeat(10), // 40 UTF-8 bytes
                },
                ModelMessage::User {
                    content: vec![
                        ModelContent::Text {
                            text: "你好世界!".to_owned(), // 13 UTF-8 bytes
                        },
                        ModelContent::Image {
                            media_type: "image/png".to_owned(),
                            data: "AAAA".to_owned(),
                        },
                    ],
                },
            ],
            tools: Vec::new(),
            tool_choice: ModelToolChoice::Auto,
            response_schema: None,
            max_output_tokens: Some(500),
        };
        let expected_input = 40 + 13 + 2 * MESSAGE_FRAMING_TOKENS + IMAGE_TOKENS;
        assert_eq!(estimate_worst_case_tokens(&request), expected_input + 500);

        let default_cap = ModelRequest {
            max_output_tokens: None,
            ..request.clone()
        };
        assert_eq!(
            estimate_worst_case_tokens(&default_cap),
            expected_input + DEFAULT_MAX_OUTPUT_TOKENS
        );

        let huge_cap = ModelRequest {
            max_output_tokens: Some(u64::MAX),
            ..request
        };
        assert_eq!(estimate_worst_case_tokens(&huge_cap), MAX_RESERVABLE_TOKENS);
    }

    #[test]
    fn merge_usage_sums_prices_and_preserves_empty_identity() {
        let priced = |amount: u64, currency: &str| ModelUsage {
            counts: ModelCounts {
                calls: 1,
                tokens: 100,
                parts: ModelTokens::default(),
                price: Some(UsageAmount {
                    currency: Some(currency.to_owned()),
                    amount,
                }),
            },
            by_model: std::collections::BTreeMap::new(),
        };

        // Empty accumulator + priced => keeps price (identity).
        let mut acc = ModelUsage::default();
        merge_usage(&mut acc, &priced(250, "USD"));
        assert_eq!(acc.counts.price.as_ref().map(|p| p.amount), Some(250));

        // Priced + empty (for example a journal replay) => keeps price (identity).
        merge_usage(&mut acc, &ModelUsage::default());
        assert_eq!(acc.counts.price.as_ref().map(|p| p.amount), Some(250));

        // Priced + priced (same currency) => sums prices.
        merge_usage(&mut acc, &priced(350, "USD"));
        assert_eq!(acc.counts.price.as_ref().map(|p| p.amount), Some(600));

        // Priced + different currency => None (never partial/mixed sum).
        let mut diff_curr = priced(100, "USD");
        merge_usage(&mut diff_curr, &priced(100, "EUR"));
        assert_eq!(diff_curr.counts.price, None);

        // Priced + non-empty unpriced => None (never partial sum, ADR 0101).
        let mut unpriced = ModelUsage::default();
        record_tokens(
            &mut unpriced,
            "lab/qwen3",
            &ModelTokens {
                input_tokens: 10,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                output_tokens: 5,
                reasoning_tokens: 0,
            },
        );
        let mut mixed = priced(100, "USD");
        merge_usage(&mut mixed, &unpriced);
        assert_eq!(mixed.counts.price, None);
    }

    #[test]
    fn record_and_merge_usage_tracks_totals_and_by_model() {
        let mut usage = ModelUsage::default();
        record_failed_attempt(&mut usage, "lab/qwen3");
        record_tokens(
            &mut usage,
            "lab/qwen3",
            &ModelTokens {
                input_tokens: 100,
                cache_read_tokens: 20,
                cache_write_tokens: 0,
                output_tokens: 40,
                reasoning_tokens: 10,
            },
        );
        assert_eq!(usage.counts.calls, 2);
        assert_eq!(usage.counts.tokens, 140);
        assert_eq!(usage.counts.parts.cache_read_tokens, 20);
        assert_eq!(usage.counts.parts.reasoning_tokens, 10);
        assert_eq!(usage.by_model["lab/qwen3"].calls, 2);

        let mut combined = ModelUsage::default();
        merge_usage(&mut combined, &usage);
        assert_eq!(combined, usage);
    }
}
