//! Collie's client crate (spec #606, ADR 0095): the [`ClientConnection`] a
//! Rust program holds to talk to a Collie engine, with no engine inside,
//! and the [`Connection`] both Products' connections implement. Its
//! `transport` module opens every socket and starts every Attached engine
//! on the client side, over the network it is handed: the OS's, or the
//! in-memory one an engine in the same process serves (ADR 0060). The
//! Connection takes its runtime as a value, and [`Call`] and [`Query`] are
//! the builders every call goes through (ADR 0081). A [`Run`] is what a
//! Connection starts, or a [`HandlerlessStart`] starts with no handler in
//! the program, and a [`RunView`] names one another program started; a
//! Run and the handles it opens, [`Session`], [`Page`]
//! and [`Locator`], have the members the catalog gives them, one form per
//! declared kind (ADR 0099), and [`blocking`] repeats the API for a
//! program that does not use async. [`file_saving`] writes a file to the
//! program's path whole or not at all (ADR 0116). Each request carries the
//! Trace context a [`TraceContextSource`] reads (ADR 0132). AI work's
//! [`AiWorkResult`] keeps how it [`Ended`], its Verdict and its model's
//! claim apart (ADRs 0079 and 0117). [`testing`] is the testing kit's
//! shared part, which each Product's kit re-exports (ADR 0105). The SDK crates
//! build on it; it depends on neither of them, on any Foxhound crate nor on
//! any OpenTelemetry crate.

#![warn(missing_docs)]

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme_doctests {}

mod ai_work;
mod answer;
pub mod blocking;
mod call;
mod connect_timeout;
mod connection;
mod connection_type;
mod effect;
mod error;
mod event_stream;
mod feed;
mod field_values;
pub mod file_saving;
mod generated;
mod handler;
mod handlerless;
mod host;
mod identities;
mod key_value_store;
mod limits;
mod listener_queue;
mod locator;
pub mod logging;
mod markers;
mod opening_process;
mod page_waiters;
mod published;
mod raw_call;
mod redirect;
mod relink;
mod response;
mod rpc;
mod run;
mod run_copies;
mod run_view;
mod schedules;
mod schema;
mod secrets;
mod selection;
pub mod settings;
mod sync;
#[cfg(feature = "test-util")]
pub mod testing;
mod trace_context;
pub mod transport;
mod waiter;
mod webhook;

pub use ai_work::{AiWorkResult, Ended, PartialOutput};
pub use answer::Answer;
pub use call::{Call, Query, Reply};
pub use connect_timeout::ConnectTimeout;
pub use connection::{ClientConnection, ConnectionRuntime, SaveFile};
pub use connection_type::Connection;
pub use effect::{DeclareEffect, Effect, EffectResult};
pub use error::{BoxError, Error};
pub use event_stream::EventStream;
pub use feed::{Feed, FeedEvent};
pub use field_values::FieldValues;
pub use generated::events;
pub use generated::handles::{Locator, Page, Run, Schedule, Session, WebSocket, WebSocketEvent};
pub use generated::plugins;
pub use goodfetch_protocol::block::BlockCause;
pub use goodfetch_protocol::checkpoint::CheckpointSaved;
pub use goodfetch_protocol::connection::{
    CallCancelledDetails, CancelledBy, ClosedValue, DeadlineExceededDetails, WaitedFor,
};
pub use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertParams, ConvertResult, DocumentOmission,
    DocumentOmissionReason, DocumentPage, DocumentPageStatus, DocumentTextStatus, LayoutBlock,
    LayoutBlockKind,
};
pub use goodfetch_protocol::error_code::{ErrorCode, ErrorDetails};
pub use goodfetch_protocol::page::challenge::{
    ChallengeStep, ChallengeStepOutcome, ChallengeStepRecord, ChallengeUnsolvedDetails,
};
pub use goodfetch_protocol::page::pause::{
    HumanPauseDeclinedDetails, HumanPauseResult, PauseResolvedBy, PauseUntil,
};
pub use goodfetch_protocol::page::route::UrlMatcher;
pub use goodfetch_protocol::page::selectors::{
    AmbiguityReason, ExampleLocator, ExampleTarget, LocateTextLimits, LocateTextParams,
    LocateTextResult, MatchSelector, RelatedNode, RelatedSuggestion, SearchTruncation,
    SnapshotStaleDetails, SuggestRelatedLimits, SuggestRelatedParams, SuggestRelatedResult,
    SuggestTruncation, SuggestionAmbiguity, SuggestionExampleInvalidDetails,
    SuggestionExampleInvalidReason, TextLocationMatch, TextPatternInvalidDetails, TextQuery,
    UniqueSelectorFailureReason,
};
pub use goodfetch_protocol::page::tables::{
    GridOverflowPolicy, GridPosition, TableAnomaly, TableCellKind, TableCellScope, TableGrid,
    TableGridOutcome, TableGridRefusal, TableGridSlot, TableHeaderRef, TableSection,
    TableSectionKind, TableSourceCell, TableSpanAttribute, TableTruncation, TableTruncationReason,
    TablesFormat, TablesOptions,
};
pub use goodfetch_protocol::page::waits::{Count, ElementState, LoadState};
pub use goodfetch_protocol::page::{
    AriaRole, BlockedDetails, LocatorQuery, LocatorRegex, ResponseRedirect,
};
pub use goodfetch_protocol::run::{HumanPause, RecordingSaved};
pub use goodfetch_protocol::run_trace::{
    NoTraceMark, RunTimelineParams, RunTimelineResult, TimelineArtifact, TimelineKind,
    TimelineStep, TraceKeep, TraceSaved, TraceStepArtifact,
};
pub use handler::{HandlerCall, HandlerRequests};
pub use handlerless::HandlerlessStart;
pub use identities::Identities;
pub use key_value_store::{KeyValueStore, StoredBytes};
pub use limits::{Limits, Money, MoneyError, UsageKind};
pub use listener_queue::ListenerQueue;
pub use locator::{LocatorFilterOptions, RoleOptions, TextMatch, TextOptions};
pub use raw_call::RawCall;
pub use response::{Exchange, Response};
pub use run::{DispatchEvidence, Start, StartDispatch};
pub use run_copies::{Checkpoint, RunTrace};
pub use run_view::{KeyValueStoreView, RunView};
pub use schedules::{CreatedSchedule, Schedules};
pub use schema::{Schema, SchemaError, to_json};
/// The `schemars` whose `JsonSchema` a [`Schema`] derives from, re-exported
/// so that a program's derive is the SDK's version (ADR 0082).
pub use schemars;
pub use secrets::{SecretPlaceholder, SecretRequest, TextInput, secret};
pub use selection::{
    DispatchDecision, InspectRunOutcome, InspectRunsOptions, PlannedEntry, PlannedRun,
    RunSelection, SelectedRunKind, SelectedRunSpec, SelectionCancel, SelectionCore,
    SelectionReview, StartFailureKind, StartOutcome, StartRunOutcome, StartSelectionOptions,
    StopRunOutcome, StopRunTarget, StopRunsOptions, UnsentReason, classify_start_error,
    dispatch_planned_starts, inspect_runs, new_planned_run_id, sort_needs_you_items, stop_runs,
    verify_review_header,
};
pub use trace_context::{TraceContext, TraceContextSource};
pub use waiter::Waiter;
pub use webhook::{VerifyWebhookOptions, verify_webhook, verify_webhook_with};
