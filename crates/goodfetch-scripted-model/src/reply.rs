//! One reply of a script: how the Scripted model answers one call.

use std::error::Error;
use std::time::Duration;

use goodfetch_protocol::model::{ModelResponse, ModelResponsePart, ModelTokens, ModelToolCall};
use serde_json::Value;

/// Streamed parts produced by one scripted [`Reply`].
pub(crate) type Parts = Vec<Result<ModelResponsePart, Box<dyn Error + Send + Sync>>>;

/// Deterministic pacing applied to a [`Reply`] stream under [`Clock::paused`](goodfetch_engine::clock::Clock::paused).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pacing {
    /// Delay before the first streamed part (`TTFT`).
    pub(crate) ttft: Duration,
    /// Delay between consecutive streamed `Text` chunks (`interChunkMs`).
    pub(crate) inter_chunk: Duration,
}

impl Pacing {
    pub(crate) fn is_zero(self) -> bool {
        self.ttft.is_zero() && self.inter_chunk.is_zero()
    }
}

/// How the Scripted model answers one call: text, tool calls, structured
/// output, a stream of chunks, each with the token usage the call reports,
/// or a provider error, with optional deterministic pacing.
#[derive(Debug)]
pub struct Reply {
    kind: Kind,
    pacing: Pacing,
}

#[derive(Debug)]
enum Kind {
    /// The pieces of text the stream yields, then the whole response.
    Answer {
        chunks: Vec<String>,
        response: ModelResponse,
    },
    /// The provider's failure, which ends the stream.
    Failure(Box<dyn Error + Send + Sync>),
}

impl Reply {
    /// The model answers `text`, in one piece.
    pub fn text(text: impl Into<String>, usage: ModelTokens) -> Self {
        Self::stream([text.into()], usage)
    }

    /// The model calls `calls`, with no text.
    pub fn tool_calls(calls: Vec<ModelToolCall>, usage: ModelTokens) -> Self {
        Self::answer(
            Vec::new(),
            ModelResponse {
                text: String::new(),
                tool_calls: calls,
                finish_reason: "tool_calls".to_owned(),
                refusal: None,
                usage,
            },
        )
    }

    /// The model answers `output` as structured output: its JSON text, in
    /// one piece.
    pub fn structured(output: &Value, usage: ModelTokens) -> Self {
        Self::text(output.to_string(), usage)
    }

    /// The model answers in `chunks`, one piece each, the whole text their
    /// concatenation.
    pub fn stream(chunks: impl IntoIterator<Item = impl Into<String>>, usage: ModelTokens) -> Self {
        let chunks: Vec<String> = chunks.into_iter().map(Into::into).collect();
        let response = ModelResponse {
            text: chunks.concat(),
            tool_calls: Vec::new(),
            finish_reason: "stop".to_owned(),
            refusal: None,
            usage,
        };
        Self::answer(chunks, response)
    }

    /// The provider fails the call with `error`.
    pub fn error(error: impl Error + Send + Sync + 'static) -> Self {
        Self {
            kind: Kind::Failure(Box::new(error)),
            pacing: Pacing::default(),
        }
    }

    /// Applies deterministic time-to-first-token (`ttft`) and inter-chunk
    /// (`inter_chunk`) delays executed on the Run's clock (advancing with zero
    /// real wall-clock wait under a paused clock).
    #[must_use]
    pub fn with_pacing(mut self, ttft: Duration, inter_chunk: Duration) -> Self {
        self.pacing = Pacing { ttft, inter_chunk };
        self
    }

    /// Sets the deterministic delay before the first streamed part (`TTFT`).
    #[must_use]
    pub fn with_ttft(mut self, ttft: Duration) -> Self {
        self.pacing.ttft = ttft;
        self
    }

    /// Sets the deterministic delay between consecutive streamed `Text` chunks.
    #[must_use]
    pub fn with_inter_chunk(mut self, inter_chunk: Duration) -> Self {
        self.pacing.inter_chunk = inter_chunk;
        self
    }

    fn answer(chunks: Vec<String>, response: ModelResponse) -> Self {
        Self {
            kind: Kind::Answer { chunks, response },
            pacing: Pacing::default(),
        }
    }

    /// What the call's stream yields: each piece of text, then the whole
    /// response; or the provider's failure alone; together with its pacing.
    pub(crate) fn into_parts_and_pacing(self) -> (Parts, Pacing) {
        let parts = match self.kind {
            Kind::Answer { chunks, response } => chunks
                .into_iter()
                .map(|text| Ok(ModelResponsePart::Text { text }))
                .chain([Ok(ModelResponsePart::Done { response })])
                .collect(),
            Kind::Failure(error) => vec![Err(error)],
        };
        (parts, self.pacing)
    }
}
