//! Collie, Goodfetch's Product for browser automation: the crate published
//! as Collie's Rust SDK, which holds Collie's executable crate (ADRs 0087,
//! 0090 and 0094). Its own crate, since it is a separate executable
//! (STYLE.md, reason 1).
//!
//! As the SDK, a connection is the Product: [`Collie::connect`] opens one
//! to a linked engine of its own, which runs in the program's process,
//! [`Collie::scope`] opens one around a body and closes it, and
//! [`blocking::Collie`] does the same for a program without async. Its
//! handles are cheap clones, `Send + Sync + 'static`.
//!
//! ```
//! use goodfetch_collie::{Collie, ConnectOptions};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let home = tempfile::tempdir()?;
//! # let options = ConnectOptions::default()
//! #     .environment([("GOODFETCH_HOME".into(), home.path().into())].into());
//! # goodfetch_runtime::current_thread().enable_all().build()?.block_on(async {
//! let report = Collie::scope(options, async |collie| {
//!     collie.start().await?.finish().await
//! })
//! .await?;
//! println!("{} ended {:?}", report.run_id, report.lifecycle);
//! # Ok::<(), goodfetch_collie::Error>(())
//! # })?;
//! # Ok(())
//! # }
//! ```
//!
//! Its library also exposes Collie's composition of the engine, which
//! Foxhound's starts from, the [`linked`] connection both Products' SDKs
//! open, and, under the `executable` feature, the executable's entry,
//! which both Products' `main` call. Under the `test-util` feature,
//! `testing` is Collie's testing kit: a real engine for a test, in a
//! temporary Goodfetch home (ADR 0105).
#![warn(missing_docs)]

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme_doctests {}

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the pages read a cause and its rule; `blocked` carries the rest of the evidence (#711)"
    )
)]
mod block_detection;
pub mod blocking;
mod collie;
mod composition;
mod convert;
#[cfg(feature = "executable")]
mod deploy_templates;
mod discovery;
mod engine_choice;
#[cfg(feature = "executable")]
pub mod executable;
pub mod linked;
mod pins;
#[cfg(feature = "executable")]
mod plugin_suites;
mod runtime;
mod sample;
#[cfg(feature = "test-util")]
pub mod testing;
mod trace_context;

pub use collie::Collie;
pub use composition::{composition, composition_with};
pub use engine_choice::{EngineChoice, EngineFallback, EngineInfo, EngineKind, RemoteDaemon};
pub use goodfetch_collie_client::{
    AiWorkResult, AmbiguityReason, Answer, AriaRole, BlockCause, BlockedDetails, BoxError, Call,
    CallCancelledDetails, CancelledBy, ChallengeStep, ChallengeStepOutcome, ChallengeStepRecord,
    ChallengeUnsolvedDetails, Checkpoint, CheckpointSaved, ClosedValue, Connection,
    ConvertEncodingSource, ConvertFormats, ConvertParams, ConvertResult, Count, CreatedSchedule,
    DeadlineExceededDetails, DeclareEffect, DispatchDecision, DocumentOmission,
    DocumentOmissionReason, DocumentPage, DocumentPageStatus, DocumentTextStatus, Effect,
    EffectResult, ElementState, Ended, Error, ErrorCode, ErrorDetails, EventStream, ExampleLocator,
    ExampleTarget, Exchange, FieldValues, GridOverflowPolicy, GridPosition, HandlerCall,
    HandlerlessStart, HumanPause, HumanPauseDeclinedDetails, HumanPauseResult, Identities,
    InspectRunOutcome, InspectRunsOptions, KeyValueStore, KeyValueStoreView, LayoutBlock,
    LayoutBlockKind, Limits, LoadState, LocateTextLimits, LocateTextParams, LocateTextResult,
    Locator, LocatorFilterOptions, LocatorQuery, LocatorRegex, MatchSelector, Money, MoneyError,
    NoTraceMark, Page, PartialOutput, PauseResolvedBy, PauseUntil, PlannedRun, Query, RawCall,
    RecordingSaved, RelatedNode, RelatedSuggestion, Response, RoleOptions, Run, RunSelection,
    RunTimelineParams, RunTimelineResult, RunTrace, RunView, SaveFile, Schedule, Schedules, Schema,
    SchemaError, SearchTruncation, SecretPlaceholder, SecretRequest, SelectedRunKind,
    SelectedRunSpec, SelectionCancel, SelectionReview, Session, SnapshotStaleDetails, Start,
    StartRunOutcome, StartSelectionOptions, StopRunOutcome, StopRunTarget, StopRunsOptions,
    StoredBytes, SuggestRelatedLimits, SuggestRelatedParams, SuggestRelatedResult,
    SuggestTruncation, SuggestionAmbiguity, SuggestionExampleInvalidDetails,
    SuggestionExampleInvalidReason, TableAnomaly, TableCellKind, TableCellScope, TableGrid,
    TableGridOutcome, TableGridRefusal, TableGridSlot, TableHeaderRef, TableSection,
    TableSectionKind, TableSourceCell, TableSpanAttribute, TableTruncation, TableTruncationReason,
    TablesFormat, TablesOptions, TextInput, TextLocationMatch, TextMatch, TextOptions,
    TextPatternInvalidDetails, TextQuery, TimelineArtifact, TimelineKind, TimelineStep, TraceKeep,
    TraceSaved, TraceStepArtifact, UniqueSelectorFailureReason, UnsentReason, UrlMatcher,
    UsageKind, VerifyWebhookOptions, WaitedFor, Waiter, events, inspect_runs, logging,
    new_planned_run_id, plugins, schemars, secret, settings, sort_needs_you_items, stop_runs,
    verify_webhook, verify_webhook_with,
};
pub use goodfetch_protocol::notifications::{
    FullNotification, NotificationData, NotificationEvent, NotificationPayload, ThinNotification,
    WebhookInvalidDetails, WebhookInvalidReason,
};
pub use goodfetch_protocol::page::ai_work::{Claim, NotVerifiedDetails, Reported};
pub use goodfetch_protocol::page::events::PageRequest;
pub use goodfetch_protocol::page::read::{
    FieldLocator, FieldMatch, FieldTransform, ListField, PageField, PageRead, RowsField,
    TransformOutcome, TransformProvenance, UnreadField, UnreadReason, ValueField, ValueTransform,
};
pub use goodfetch_protocol::run::{
    AxisReason, CatalogTarget, Recording, RecordingMode, RunId, RunInstance, RunReport, StartedAs,
    StopReason, Tags, UncertainEffect, Verdict,
};
pub use goodfetch_protocol::schedule::{
    CronTrigger, EveryTrigger, PreviewOccurrence, RecipeTarget, RunTarget,
    ScheduleCapExceededDetails, ScheduleCapKind, ScheduleDefinition, ScheduleId, ScheduleInfo,
    SchedulePeriodLimits, SchedulePreview, ScheduleState, ScheduleTarget, ScheduleTrigger,
    ScheduleWarning, StructuredTriggerDescription, TriggerDescription,
};
pub use goodfetch_protocol::settings::{
    ExplainedSetting, RunOrigin, SettingsExplanation, SettingsLayer,
};
pub use linked::ConnectOptions;
pub use pins::pinned_artifacts;

#[cfg(doctest)]
mod docs_samples {
    include!(concat!(env!("OUT_DIR"), "/docs_samples.rs"));
}
