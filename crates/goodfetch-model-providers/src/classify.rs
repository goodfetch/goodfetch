//! The model-failure enum, retryability rules and pure retry-delay backoff
//! (ADRs 0059, 0101, 0127 and 0129).
//!
//! Each adapter is a translation point that maps its provider's status, error
//! type and message into [`ModelFailure`]. The driver owns this enum, decides
//! which variants retry, and computes retry waits with [`retry_delay`], a pure
//! function of the attempt, `Retry-After`, the `Clock`'s reading and a draw
//! from `Entropy`.

use std::fmt;
use std::time::{Duration, SystemTime};

use goodfetch_engine::CallError;
use goodfetch_engine::egress::Refused as EgressRefused;
use goodfetch_engine::retry_after::{self, RetryAfter};
use goodfetch_engine::runs::{limit_not_understood, limit_reached};
use goodfetch_engine::secrets::{SecretError, secret_error};
use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy, INTERNAL};
use goodfetch_protocol::model::{
    MODEL_NOT_CONFIGURED, MODEL_UNAVAILABLE, ModelNotConfiguredDetails, ModelUnavailableDetails,
    ModelUnavailableReason,
};
use goodfetch_protocol::run::ReachedLimit;
use goodfetch_protocol::settings::{SETTING_INVALID, SettingInvalidDetails, SettingsLayer};
use goodfetch_protocol::usage::Limit;

/// Base delay before the first retry when a provider sends no `Retry-After`.
pub const BASE_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Upper bound on any single retry wait, whether from backoff or `Retry-After`.
pub const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// A provider's own failure text at a translation point (ADR 0127): kept only
/// for diagnosis, never read by non-adapter code, and redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct PartyText(String);

impl PartyText {
    /// Wraps a provider's raw error text without exposing it outside the
    /// translation point.
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }
}

impl fmt::Debug for PartyText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "PartyText(<{} bytes, redacted>)", self.0.len())
    }
}

/// Every failure a model call can end with, one variant per remedy (ADRs 0101,
/// 0127 and 0129).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ModelFailure {
    /// No model is configured for this call or scope (`model_not_configured`).
    #[error("no model is configured for this call: {fix}")]
    NotConfigured {
        /// Actionable fix naming `ai.model` and per-call `model`.
        fix: String,
    },
    /// The provider reported that the requested model does not exist or is
    /// unavailable to the configured key (`model_not_found`).
    #[error("model `{model}` was not found by its provider")]
    NotFound {
        /// The Model reference requested.
        model: String,
        /// The provider's HTTP status, when it answered.
        status: Option<u16>,
        /// The provider's request ID, when present.
        request_id: Option<String>,
    },
    /// The provider rejected the credentials (`model_unauthorized`; never
    /// retried).
    #[error("provider rejected credentials for model `{model}`")]
    Unauthorized {
        /// The Model reference requested.
        model: String,
        /// The provider's HTTP status, when it answered.
        status: Option<u16>,
        /// The provider's request ID, when present.
        request_id: Option<String>,
    },
    /// The provider refused for account funds or spend caps
    /// (`model_funds_exhausted`; never retried).
    #[error("provider account funds or spend cap exhausted for model `{model}`")]
    FundsExhausted {
        /// The Model reference requested.
        model: String,
        /// The provider's HTTP status, when it answered.
        status: Option<u16>,
        /// The provider's request ID, when present.
        request_id: Option<String>,
    },
    /// The provider could not answer temporarily: unreachable, 5xx or rate
    /// limited (`model_unavailable`; retryable).
    #[error("model `{model}` is unavailable ({reason:?})")]
    Unavailable {
        /// The Model reference requested.
        model: String,
        /// Why the provider could not answer.
        reason: ModelUnavailableReason,
        /// Wait duration requested by the provider's `Retry-After`, if any.
        retry_after: Option<Duration>,
        /// The provider's HTTP status, when it answered.
        status: Option<u16>,
        /// The provider's request ID, when present.
        request_id: Option<String>,
    },
    /// The model declined to answer via refusal or content filter
    /// (`model_declined`; never retried).
    #[error("model `{model}` declined to answer")]
    Declined {
        /// The Model reference requested.
        model: String,
        /// Optional safety refusal text from the provider.
        reason: Option<String>,
    },
    /// The request exceeded the model's context window
    /// (`model_context_exceeded`; never retried).
    #[error("request exceeded the context window of model `{model}`")]
    ContextExceeded {
        /// The Model reference requested.
        model: String,
        /// The provider's HTTP status, when it answered.
        status: Option<u16>,
        /// The provider's request ID, when present.
        request_id: Option<String>,
    },
    /// The provider rejected the request for another 4xx reason
    /// (`model_request_rejected`; never retried).
    #[error("provider rejected request for model `{model}`")]
    RequestRejected {
        /// The Model reference requested.
        model: String,
        /// The provider's HTTP status, when it answered.
        status: Option<u16>,
        /// The provider's request ID, when present.
        request_id: Option<String>,
        /// Redacted provider message kept only for translation-point logs.
        detail: PartyText,
    },
    /// The model's answer never parsed or resolved within the bounded retries
    /// (`model_output_invalid`).
    #[error("model `{model}` returned invalid output after {attempts} attempts: {last_problem}")]
    OutputInvalid {
        /// The Model reference requested.
        model: String,
        /// Total attempts made.
        attempts: u32,
        /// The last validation or resolution failure.
        last_problem: String,
    },
    /// A Usage ledger Limit refused the reservation before sending
    /// (`limit_reached`).
    #[error("a Limit refused the model call")]
    LimitReached(Box<ReachedLimit>),
    /// A newer engine's must-understand Limit could not be evaluated
    /// (`limit_not_understood`).
    #[error("a newer engine's Limit could not be evaluated")]
    LimitNotUnderstood(Box<Limit>),
    /// The attempt or enclosing call outlasted its timeout (`deadline_exceeded`).
    #[error("model call exceeded its deadline")]
    DeadlineExceeded(Box<CallError>),
    /// The call was cancelled (`call_cancelled`).
    #[error("model call was cancelled")]
    Cancelled,
    /// A provider credential Secret reference failed to resolve.
    #[error(transparent)]
    Secret(#[from] SecretError),
    /// The egress policy (`egress.offline`, `egress.no_private_endpoints`, or
    /// scheme/host rules) refused the provider endpoint before connecting
    /// (`egress_refused`; never retried).
    #[error("{0}")]
    EgressRefused(Box<EgressRefused>),
    /// A model reference or declared provider setting was invalid.
    #[error("invalid setting `{key}`: {reason}")]
    SettingInvalid {
        /// The offending setting key or argument name.
        key: String,
        /// Why it was rejected.
        reason: String,
        /// Optional actionable fix.
        fix: Option<String>,
    },
    /// A provider failure not matched by the adapter's translation table
    /// (ADR 0127).
    #[error("unrecognized provider failure for model `{model}`")]
    Unrecognized {
        /// The Model reference requested.
        model: String,
        /// The provider's HTTP status, when it answered.
        status: Option<u16>,
        /// The provider's request ID, when present.
        request_id: Option<String>,
        /// Retryable for 5xx/transport failures; not retryable for 4xx.
        retryable: bool,
        /// Redacted provider text.
        detail: PartyText,
    },
    /// An internal engine or run-state failure (journal/charging storage).
    #[error("internal model driver failure: {0}")]
    Internal(String),
}

impl ModelFailure {
    /// Whether the model driver may retry this failure (ADRs 0101 and 0129).
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Unavailable { .. }
                | Self::Unrecognized {
                    retryable: true,
                    ..
                }
        )
    }

    /// The `Retry-After` wait carried by this failure, if any.
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Unavailable { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// Converts this failure into the wire [`CallError`] an operation handler
    /// returns.
    #[must_use]
    pub fn into_call_error(self) -> CallError {
        let message = self.to_string();
        match self {
            Self::NotConfigured { fix } => CallError::new(
                &MODEL_NOT_CONFIGURED,
                message,
                &ModelNotConfiguredDetails { fix },
            ),
            Self::Unavailable {
                reason,
                retry_after,
                ..
            } => CallError::new(
                &MODEL_UNAVAILABLE,
                message,
                &ModelUnavailableDetails {
                    reason,
                    retry_after,
                },
            ),
            Self::Unrecognized {
                retryable: true, ..
            } => CallError::new(
                &MODEL_UNAVAILABLE,
                message,
                &ModelUnavailableDetails {
                    reason: ModelUnavailableReason::ServerError,
                    retry_after: None,
                },
            ),
            Self::LimitReached(reached) => limit_reached(&reached),
            Self::LimitNotUnderstood(limit) => limit_not_understood(*limit),
            Self::DeadlineExceeded(error) => *error,
            Self::Cancelled => CallError::new(
                &CALL_CANCELLED,
                message,
                &CallCancelledDetails {
                    by: CancelledBy::Client,
                    closed: None,
                    person: None,
                },
            ),
            Self::Secret(error) => secret_error(&error),
            Self::EgressRefused(refused) => refused.error(),
            Self::SettingInvalid { key, reason, fix } => CallError::new(
                &SETTING_INVALID,
                message,
                &SettingInvalidDetails {
                    key,
                    layer: Some(SettingsLayer::Run),
                    reason,
                    limit: None,
                    fix,
                },
            ),
            // Dedicated protocol Error codes for `model_not_found`,
            // `model_unauthorized`, `model_funds_exhausted`, `model_declined`,
            // `model_context_exceeded`, `model_request_rejected`, and
            // `model_output_invalid` (ADR 0101 / ADR 0127) are tracked by
            // issue #934; until that catalog slice lands, #829 defines only
            // `model_unavailable` and `model_not_configured` and maps the
            // remaining non-retryable variants here with their remedy-specific
            // message.
            Self::NotFound { .. }
            | Self::Unauthorized { .. }
            | Self::FundsExhausted { .. }
            | Self::Declined { .. }
            | Self::ContextExceeded { .. }
            | Self::RequestRejected { .. }
            | Self::OutputInvalid { .. }
            | Self::Unrecognized {
                retryable: false, ..
            }
            | Self::Internal(_) => CallError::new(&INTERNAL, message, &()),
        }
    }
}

/// Pure retry-delay calculation for retry `attempt` (1-based: 1 after the first
/// failed attempt), given optional raw `Retry-After` and `Date` headers, the
/// `Clock`'s reading `now`, and a 64-bit random draw `jitter` from `Entropy`
/// (ADR 0059; issue 829).
///
/// Parses `Retry-After` through the engine's canonical [`retry_after::read`]
/// (delay-seconds or RFC 9110 HTTP-date). When usable, honours the requested
/// wait clamped to [`MAX_RETRY_DELAY`]. Otherwise applies equal-jitter
/// exponential backoff in `[cap / 2, cap]` where `cap = min(BASE * 2^(attempt-1), MAX)`.
#[must_use]
pub fn retry_delay(
    attempt: u32,
    retry_after_header: Option<&str>,
    date_header: Option<&str>,
    now: SystemTime,
    jitter: u64,
) -> Duration {
    let parsed_wait =
        retry_after_header.and_then(|value| match retry_after::read(value, date_header, now) {
            RetryAfter::Until(until) => Some(until.duration_since(now).unwrap_or_default()),
            RetryAfter::NoWait => Some(Duration::ZERO),
            RetryAfter::Unparsable => None,
        });
    retry_delay_from_wait(attempt, parsed_wait, jitter)
}

/// Pure retry-delay calculation when `Retry-After` has already been parsed
/// into a [`Duration`] (such as on [`ModelFailure::Unavailable`]).
#[must_use]
pub fn retry_delay_from_wait(
    attempt: u32,
    retry_after_wait: Option<Duration>,
    jitter: u64,
) -> Duration {
    if let Some(wait) = retry_after_wait {
        return wait.min(MAX_RETRY_DELAY);
    }
    let max_ms = u64::try_from(MAX_RETRY_DELAY.as_millis()).unwrap_or(u64::MAX);
    let base_ms = u64::try_from(BASE_RETRY_DELAY.as_millis()).unwrap_or(250);
    let shift = attempt.saturating_sub(1).min(16);
    let cap_ms = base_ms.saturating_mul(1_u64 << shift).min(max_ms);
    let half = cap_ms / 2;
    let spread = cap_ms - half;
    let extra = if spread == 0 {
        0
    } else {
        jitter % (spread.saturating_add(1))
    };
    Duration::from_millis(half.saturating_add(extra).min(max_ms))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use proptest::prelude::*;

    use super::{
        BASE_RETRY_DELAY, MAX_RETRY_DELAY, ModelFailure, PartyText, retry_delay,
        retry_delay_from_wait,
    };
    use goodfetch_protocol::model::ModelUnavailableReason;

    #[test]
    fn party_text_redacts_its_debug_output() {
        let canary = "sk-provider-secret-never-shown";
        let debug = format!("{:?}", PartyText::new(canary));
        assert!(!debug.contains(canary));
        assert!(debug.contains("redacted"));
    }

    #[test]
    fn retryability_matches_adr_0101() {
        assert!(
            ModelFailure::Unavailable {
                model: "lab/qwen3".to_owned(),
                reason: ModelUnavailableReason::RateLimited,
                retry_after: Some(Duration::from_secs(1)),
                status: Some(429),
                request_id: None,
            }
            .is_retryable()
        );
        assert!(
            !ModelFailure::Unauthorized {
                model: "lab/qwen3".to_owned(),
                status: Some(401),
                request_id: None,
            }
            .is_retryable()
        );
        assert!(
            !ModelFailure::FundsExhausted {
                model: "lab/qwen3".to_owned(),
                status: Some(429),
                request_id: None,
            }
            .is_retryable()
        );
        assert!(
            !ModelFailure::Declined {
                model: "lab/qwen3".to_owned(),
                reason: Some("no".to_owned()),
            }
            .is_retryable()
        );
    }

    proptest! {
        #[test]
        fn retry_delay_is_pure_bounded_and_honours_retry_after_seconds(
            attempt in 0_u32..1000,
            seconds in 0_u64..120,
            now_secs in 1_700_000_000_u64..1_900_000_000_u64,
            jitter in any::<u64>(),
        ) {
            let now = UNIX_EPOCH + Duration::from_secs(now_secs);
            let header = seconds.to_string();
            let first = retry_delay(attempt, Some(&header), None, now, jitter);
            let second = retry_delay(attempt, Some(&header), None, now, jitter);
            prop_assert_eq!(first, second);
            prop_assert!(first <= MAX_RETRY_DELAY);
            prop_assert_eq!(first, Duration::from_secs(seconds).min(MAX_RETRY_DELAY));
        }

        #[test]
        fn retry_delay_without_retry_after_stays_in_equal_jitter_band(
            attempt in 1_u32..25,
            now_secs in 1_700_000_000_u64..1_900_000_000_u64,
            jitter in any::<u64>(),
        ) {
            let now = UNIX_EPOCH + Duration::from_secs(now_secs);
            let delay = retry_delay(attempt, None, None, now, jitter);
            let repeat = retry_delay(attempt, None, None, now, jitter);
            prop_assert_eq!(delay, repeat);
            prop_assert!(delay <= MAX_RETRY_DELAY);

            let shift = attempt.saturating_sub(1).min(16);
            let base_ms = u64::try_from(BASE_RETRY_DELAY.as_millis()).unwrap();
            let max_ms = u64::try_from(MAX_RETRY_DELAY.as_millis()).unwrap();
            let cap = Duration::from_millis(base_ms.saturating_mul(1_u64 << shift).min(max_ms));
            prop_assert!(delay >= cap / 2);
            prop_assert!(delay <= cap);
        }

        #[test]
        fn retry_delay_honours_http_date_relative_to_clock(
            attempt in 1_u32..10,
            delta_secs in 0_u64..60,
            now_secs in 1_700_000_000_u64..1_900_000_000_u64,
            jitter in any::<u64>(),
        ) {
            let now = UNIX_EPOCH + Duration::from_secs(now_secs);
            let target = now + Duration::from_secs(delta_secs);
            let header = httpdate::fmt_http_date(target);
            let delay = retry_delay(attempt, Some(&header), None, now, jitter);
            prop_assert_eq!(delay, Duration::from_secs(delta_secs).min(MAX_RETRY_DELAY));
            prop_assert_eq!(
                retry_delay_from_wait(attempt, Some(Duration::from_secs(delta_secs)), jitter),
                delay
            );
        }
    }

    #[test]
    fn unparsable_retry_after_falls_back_to_deterministic_backoff() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000);
        let fallback = retry_delay(1, Some("not-a-date"), None, now, 42);
        let plain = retry_delay(1, None, None, now, 42);
        assert_eq!(fallback, plain);
    }
}
