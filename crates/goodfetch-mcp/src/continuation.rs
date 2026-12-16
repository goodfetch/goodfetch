//! Bounded MCP call continuation runtime (ADRs 0028, 0038, 0059, 0060, 0070,
//! 0079, 0080, 0148; spec #4770, issue 4834).
//!
//! Allows an explicitly opted-in MCP caller to start an eligible bounded
//! non-Run operation, receive a bounded partial response when `wait_ms`
//! elapses, read progress and terminal output idempotently by monotonic
//! cursor, and cancel the underlying invocation explicitly without renewing
//! its deadline or replaying an Effect.

mod errors;
mod state;
mod store;
mod types;

pub(crate) use errors::continuation_disabled_error;
pub(crate) use store::ContinuationStore;
pub(crate) use types::{
    AdmissionRequest, AdmittedContinuation, CallerIdentity, ContinuationCallRequest,
    ContinuationCancelParams, ContinuationPage, ContinuationPolicy, ContinuationReadParams,
    HttpCallerAuth, InitialWaitOutcome, OAuthPrincipal, policy_for_operation,
};
#[cfg(test)]
pub(crate) use types::{CancellationStateKind, ContinuationStatus, OutcomeReference};
pub use types::{ContinuationClock, ContinuationConfig, ContinuationLimits};
