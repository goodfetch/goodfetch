//! AI verb compilation, page observation seam, and Plan/Repair execution
//! (ADRs 0091 and 0101; spec #602).
//!
//! This crate owns the `page.observe` and `locator.observe` operation handlers
//! and their pure compilation loop above [`goodfetch_model_providers::ModelDriver`].
//! Live browser snapshot capture is decoupled behind [`ObservationSource`] until
//! issue #824 (`aria_snapshot` + `get_by_ref`) lands.

pub mod compile;
pub mod contribution;
pub mod observation;
pub mod observe;

pub use compile::{
    CompileCall, CompiledCandidate, CompiledObserve, MAX_COMPILE_ATTEMPTS, OBSERVE_SYSTEM_PROMPT,
    build_observe_request, compile_observe, observe_response_schema,
};
pub use contribution::{contribution, contribution_with};
pub use observation::{
    Observation, ObservationAnswer, ObservationSource, UnavailableObservationSource,
};
