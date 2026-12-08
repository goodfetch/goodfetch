//! Model call Usage accumulation, worst-case token reservation estimation,
//! OpenTelemetry `GenAI` `tracing` spans, and Run trace provenance entries
//! (ADRs 0041, 0101 and 0132).

use goodfetch_engine::run_trace::RunTrace;
use goodfetch_protocol::model::{ModelContent, ModelMessage, ModelRequest, ModelTokens};
use goodfetch_protocol::run::{ModelCounts, ModelUsage, RunId};
use serde_json::json;

/// Default maximum output tokens reserved when a request does not specify
/// `max_output_tokens` (spec #602: `ai.max_output_tokens` default is 4,096).
pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 4_096;

/// Conservative token estimate per image input (ADR 0065 / Fake model parity).
const IMAGE_TOKENS: u64 = 258;

/// Estimates the worst-case total token count (`input + max_output_tokens`)
/// reserved against the Run's `model_tokens` Limits before an HTTP attempt is
/// sent (ADR 0041). Always returns at least 1.
#[must_use]
pub fn estimate_worst_case_tokens(request: &ModelRequest) -> u64 {
    let mut chars: usize = 0;
    let mut images: u64 = 0;
    for message in &request.messages {
        match message {
            ModelMessage::System { text } | ModelMessage::Tool { text, .. } => {
                chars = chars.saturating_add(text.chars().count());
            }
            ModelMessage::User { content } => {
                for part in content {
                    match part {
                        ModelContent::Text { text } => {
                            chars = chars.saturating_add(text.chars().count());
                        }
                        ModelContent::Image { .. } => {
                            images = images.saturating_add(1);
                        }
                    }
                }
            }
            ModelMessage::Assistant { text, tool_calls } => {
                chars = chars.saturating_add(text.chars().count());
                for call in tool_calls {
                    chars = chars
                        .saturating_add(call.name.chars().count())
                        .saturating_add(call.arguments.chars().count());
                }
            }
        }
    }
    for tool in &request.tools {
        chars = chars
            .saturating_add(tool.name.chars().count())
            .saturating_add(tool.description.chars().count())
            .saturating_add(tool.parameters.to_string().chars().count());
    }
    if let Some(schema) = &request.response_schema {
        chars = chars.saturating_add(schema.to_string().chars().count());
    }
    let text_tokens = u64::try_from(chars.div_ceil(4)).unwrap_or(u64::MAX);
    let image_tokens = images.saturating_mul(IMAGE_TOKENS);
    let max_output = request
        .max_output_tokens
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    text_tokens
        .saturating_add(image_tokens)
        .saturating_add(max_output)
        .max(1)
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
    if target.price.is_none() || other.price.is_none() {
        target.price = None;
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::model::{
        ModelContent, ModelMessage, ModelRequest, ModelTokens, ModelToolChoice,
    };
    use goodfetch_protocol::run::ModelUsage;

    use super::{
        DEFAULT_MAX_OUTPUT_TOKENS, estimate_worst_case_tokens, merge_usage, record_failed_attempt,
        record_tokens,
    };

    #[test]
    fn worst_case_token_estimate_includes_input_images_and_output_cap() {
        let request = ModelRequest {
            model: "lab/qwen3".to_owned(),
            messages: vec![
                ModelMessage::System {
                    text: "abcd".repeat(10), // 40 chars => 10 tokens
                },
                ModelMessage::User {
                    content: vec![
                        ModelContent::Text {
                            text: "efgh".repeat(5), // 20 chars => 5 tokens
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
        assert_eq!(estimate_worst_case_tokens(&request), 10 + 5 + 258 + 500);

        let default_cap = ModelRequest {
            max_output_tokens: None,
            ..request
        };
        assert_eq!(
            estimate_worst_case_tokens(&default_cap),
            10 + 5 + 258 + DEFAULT_MAX_OUTPUT_TOKENS
        );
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
