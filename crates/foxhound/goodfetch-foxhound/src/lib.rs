//! Foxhound, Goodfetch's Product for crawling, which contains Collie: the
//! crate published as Foxhound's Rust SDK, which holds Foxhound's executable
//! crate (ADRs 0087, 0090 and 0094). Its library exposes Foxhound's
//! composition of the engine: Collie's, then Foxhound's own contributions.
//! Its own crate, since it is a separate executable (STYLE.md, reason 1).
//!
//! Where the main types live (ADR 0117): `goodfetch-collie` holds
//! [`Collie`](goodfetch_collie::Collie); `goodfetch-collie-client` holds
//! every value a connection hands out, [`Run`], [`Session`], [`Page`],
//! [`Locator`], [`Error`] and [`Connection`], the trait both Products'
//! connections implement, which a helper written for either Product takes
//! (ADRs 0095 and 0099), which this crate re-exports; this crate holds
//! [`Foxhound`] and its composition, and a crawl's [`Crawl`], [`Label`],
//! [`Dataset`] and [`CrawlContext`].
//!
//! As the SDK, a connection is the Product: [`Foxhound::connect`] opens one
//! to a linked Foxhound engine of its own, which runs in the program's
//! process, [`Foxhound::scope`] opens one around a body and closes it, and
//! [`blocking::Foxhound`] does the same for a program without async. Its
//! handles are cheap clones, `Send + Sync + 'static`.
//!
//! ```
//! use goodfetch_foxhound::{ConnectOptions, Foxhound};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let home = tempfile::tempdir()?;
//! # let options = ConnectOptions::default()
//! #     .environment([("GOODFETCH_HOME".into(), home.path().into())].into());
//! # goodfetch_runtime::current_thread().enable_all().build()?.block_on(async {
//! let report = Foxhound::scope(options, async |foxhound| {
//!     foxhound.start().await?.finish().await
//! })
//! .await?;
//! println!("{} ended {:?}", report.run_id, report.lifecycle);
//! # Ok::<(), goodfetch_foxhound::Error>(())
//! # })?;
//! # Ok(())
//! # }
//! ```
#![warn(missing_docs)]

/// Shared async Run-builder setters (`tags`, `limits`, `timeout`,
/// `no_timeout`, `settings`, `recording`) for Foxhound openers whose `params`
/// carry `tags`, `limits`, and `recording` alongside `settings: Settings` and
/// `timeout: RunTimeout`.
macro_rules! impl_run_builder_methods {
    () => {
        /// Tags the Run, in place of any tags given before.
        pub fn tags(mut self, tags: Tags) -> Self {
            self.params.tags = tags;
            self
        }

        /// Sets the Run's own `limits`, in place of any given before (ADR 0080).
        pub fn limits(mut self, limits: Limits) -> Self {
            self.params.limits = limits.into();
            self
        }

        /// Bounds how long the Run may last, in place of `timeout.run` (ADR 0080).
        /// A zero duration fails with `setting_invalid` before anything is sent.
        pub fn timeout(mut self, timeout: Duration) -> Self {
            self.timeout = RunTimeout::After(timeout);
            self
        }

        /// Lets the Run last as long as it takes, whatever `timeout.run` says.
        pub fn no_timeout(mut self) -> Self {
            self.timeout = RunTimeout::Unbounded;
            self
        }

        /// Sets the Run's own settings, in place of any given before (ADR 0083).
        pub fn settings(mut self, settings: Settings) -> Self {
            self.settings = settings;
            self
        }

        /// Sets the Response recording the Run replays or records (ADR 0105).
        pub fn recording(mut self, recording: Recording) -> Self {
            self.params.recording = Some(recording);
            self
        }
    };
}

mod batch;
pub mod blocking;
mod composition;
mod crawl;
mod crawl_requests;
#[cfg(feature = "executable")]
pub mod executable;
mod foxhound;
mod map;
mod read;
mod sample;
mod selection;
pub mod settings;
mod sync;
#[cfg(feature = "test-util")]
pub mod testing;

pub use batch::{
    AppendBatch, BatchRun, BatchView, ReadBatchDeliveries, ReadBatchSnapshot, RetryBatch,
    StartBatch,
};
pub use composition::{composition, composition_with};
pub use crawl::{
    AddSeed, AddSeeds, AfterResponseContext, AttemptRun, BeforeRecordCommitContext,
    BeforeRequestContext, Crawl, CrawlCall, CrawlContext, CrawlRun, CrawlRunView, CrawlTarget,
    Dataset, DatasetDeclaration, DatasetRecord, Enqueue, EnqueueLinks,
    EnqueueLinksByClickingElements, Export, ExportDataset, ExportStatic, HookOn, KeptResponse,
    Label, LabelDeclaration, LinkPayload, PageHookContext, ReadFailedRequests, ReadOutcomes,
    ReadRecords, ReadRejectedRecords, RecordHookOn, RequestChange, ResponseChange, RetryFailed,
    Seed, StartCrawl, StaticExport,
};
pub use foxhound::{ConnectOptions, Foxhound, PAID_FETCHES};
pub use goodfetch_collie::{
    AmbiguityReason, EngineChoice, EngineFallback, EngineInfo, EngineKind, ExampleLocator,
    ExampleTarget, GridOverflowPolicy, GridPosition, LocateTextLimits, LocateTextParams,
    LocateTextResult, MatchSelector, RelatedNode, RelatedSuggestion, RemoteDaemon,
    SearchTruncation, SnapshotStaleDetails, SuggestRelatedLimits, SuggestRelatedParams,
    SuggestRelatedResult, SuggestTruncation, SuggestionAmbiguity, SuggestionExampleInvalidDetails,
    SuggestionExampleInvalidReason, TableAnomaly, TableCellKind, TableCellScope, TableGrid,
    TableGridOutcome, TableGridRefusal, TableGridSlot, TableHeaderRef, TableSection,
    TableSectionKind, TableSourceCell, TableSpanAttribute, TableTruncation, TableTruncationReason,
    TablesFormat, TablesOptions, TextLocationMatch, TextPatternInvalidDetails, TextQuery,
    UniqueSelectorFailureReason,
};
pub use goodfetch_collie_client::{
    Answer, AriaRole, BoxError, Call, CallCancelledDetails, CancelledBy, Checkpoint, ClosedValue,
    Connection, ConvertEncodingSource, ConvertFormats, ConvertParams, ConvertResult, Count,
    CreatedSchedule, DeadlineExceededDetails, DeclareEffect, DispatchDecision, DocumentOmission,
    DocumentOmissionReason, DocumentPage, DocumentPageStatus, DocumentTextStatus, Effect,
    EffectResult, ElementState, Error, ErrorCode, ErrorDetails, EventStream, Exchange, FieldValues,
    HandlerlessStart, HumanPause, HumanPauseDeclinedDetails, HumanPauseResult, Identities,
    InspectRunOutcome, InspectRunsOptions, KeyValueStore, KeyValueStoreView, LayoutBlock,
    LayoutBlockKind, Limits, LoadState, Locator, LocatorFilterOptions, LocatorQuery, LocatorRegex,
    Money, MoneyError, NoTraceMark, Page, PauseResolvedBy, PauseUntil, PlannedRun, Query, RawCall,
    Response, RoleOptions, Run, RunSelection, RunTimelineParams, RunTimelineResult, RunTrace,
    RunView, SaveFile, Schedule, Schedules, Schema, SchemaError, SecretPlaceholder, SecretRequest,
    SelectedRunKind, SelectedRunSpec, SelectionCancel, SelectionReview, Session, Start,
    StartRunOutcome, StartSelectionOptions, StopRunOutcome, StopRunTarget, StopRunsOptions,
    StoredBytes, TextInput, TextMatch, TextOptions, TimelineArtifact, TimelineKind, TimelineStep,
    TraceKeep, TraceSaved, TraceStepArtifact, UnsentReason, UrlMatcher, UsageKind,
    VerifyWebhookOptions, WaitedFor, Waiter, events, inspect_runs, logging, new_planned_run_id,
    schemars, secret, sort_needs_you_items, stop_runs, verify_webhook, verify_webhook_with,
};
pub use goodfetch_protocol::foxhound::batch::{
    AdmissionIdentityProof, BATCH_APPEND_MAX_BYTES, BATCH_APPEND_MAX_INPUTS,
    BATCH_DEFAULT_MAX_BYTES, BATCH_DEFAULT_PAGE_LIMIT, BATCH_MAX_PAGE_LIMIT, BatchAppendParams,
    BatchAppended, BatchDeliverParams, BatchDeliveriesPage, BatchDeliveryItem, BatchDeliveryKind,
    BatchInput, BatchInputReceipt, BatchRetried, BatchRetryParams, BatchSnapshotEntry,
    BatchSnapshotPage, BatchSnapshotParams, BatchStartParams, BatchStarted, CrawlRequestId,
    CursorInvalidDetails, DatasetRecordRef, DatasetSequence, DeliveryCursor, InputPosition,
    PositionCorrelation,
};
pub use goodfetch_protocol::foxhound::crawl::CrawlExtraction;
pub use goodfetch_protocol::foxhound::dataset::DatasetSettings;
pub use goodfetch_protocol::foxhound::declaration::CrawlDeclaration;
/// Foxhound's Error codes, each a value of [`ErrorCode`] (ADR 0099):
/// `error_code::HANDLER_FAILED` equals the code of an error read from the
/// engine.
pub use goodfetch_protocol::foxhound::error_code;
pub use goodfetch_protocol::foxhound::export::{
    ExportCompression, ExportFormat, ExportId, ExportSaved,
};
pub use goodfetch_protocol::foxhound::fetch::FetchTier;
pub use goodfetch_protocol::foxhound::frontier::{
    AbortedDiscoveryRequest, DiscoveryClickRefusal, Enqueued, EnqueuedLink, EnqueuedLinks,
    EnqueuedLinksByClickingElements, HttpBody, HttpMethod, LinkPattern, MatchedLink,
    NotAddedReason, PathBudget,
};
pub use goodfetch_protocol::foxhound::hook::CrawlHookStage;
pub use goodfetch_protocol::foxhound::map::{
    AdmissionDecision, CandidateSourceOccurrence, CrawlMapParams, CrawlMapResult, MapCandidate,
    MapLimits, MapOmission, MapOmissionKind, MapPriority, MapPriorityRule, MapSourceKind,
    MapSourceOutcome, MapSourceStatus, MapSources, MapStatus,
};
/// Foxhound's Notification events, each a value of [`NotificationEvent`]
/// (ADR 0095).
pub use goodfetch_protocol::foxhound::notifications as notification_event;
pub use goodfetch_protocol::foxhound::outcomes::{
    AttemptError, CrawlRequestOutcome, NothingCommitted, OutcomeKind, OutcomeRequest,
    OutcomesAfter, SkipReason,
};
pub use goodfetch_protocol::foxhound::progress::{CrawlRunProgress, RequestProgress};
pub use goodfetch_protocol::foxhound::provenance::RecordProvenance;
pub use goodfetch_protocol::foxhound::quality_compare::{
    FieldCoverage, QualityErrorBreakdown, QualityFinding, QualityFindingSeverity,
    QualityPopulation, QualityStatus, QualityThresholds, RunCompareQualityParams,
    RunCompareQualityResult, RunQualityEntry,
};
pub use goodfetch_protocol::foxhound::read::{CrawlReadParams, CrawlReadResult};
pub use goodfetch_protocol::foxhound::rejections::RejectedRecord;
pub use goodfetch_protocol::foxhound::report::{
    CrawlRunReport, DomainFreshness, FreshnessReport, RequestCounts, RunReportSoFar, SinkReport,
};
pub use goodfetch_protocol::foxhound::sink::{
    DeliveredAs, GuaranteeClass, OnSinkFailure, SchemaContract, SinkBatch, SinkEmbedding,
    SinkFilePart, SinkFiles, SinkRate, SinkSchema, SinkSettings, SinkStatus, SinkType, SinkWebhook,
    WebhookPayload, WriteMode,
};
pub use goodfetch_protocol::foxhound::static_export::{
    StaticExportSaved, StaticExportedFile, StaticMissingReason, StaticMissingResource,
    StaticResourceKind,
};
pub use goodfetch_protocol::foxhound::yield_check::{
    YieldComparisonInput, YieldEndingSnapshot, YieldReport, YieldStatus,
};
pub use goodfetch_protocol::notifications::{
    FullNotification, NotificationData, NotificationEvent, NotificationPayload, ThinNotification,
    WebhookInvalidDetails, WebhookInvalidReason,
};
pub use goodfetch_protocol::page::events::PageRequest;
pub use goodfetch_protocol::page::read::{
    FieldLocator, FieldMatch, FieldTransform, ListField, PageField, PageRead, RowsField,
    TransformOutcome, TransformProvenance, UnreadField, UnreadReason, ValueField, ValueTransform,
};
pub use goodfetch_protocol::run::{
    CatalogTarget, Recording, RecordingMode, RunId, RunInstance, RunReport, StartedAs, Tags,
};
pub use goodfetch_protocol::schedule::{
    CronTrigger, EveryTrigger, PreviewOccurrence, RecipeTarget, RunTarget,
    ScheduleCapExceededDetails, ScheduleCapKind, ScheduleCatchUp, ScheduleDefinition, ScheduleId,
    ScheduleInfo, ScheduleOverlap, SchedulePauseTimeout, SchedulePeriodLimits, SchedulePreview,
    ScheduleState, ScheduleTarget, ScheduleTrigger, ScheduleWarning, StructuredTriggerDescription,
    TriggerDescription,
};
pub use goodfetch_protocol::settings::{
    ExplainedSetting, RunOrigin, SettingsExplanation, SettingsLayer,
};
pub use map::MapSite;
pub use read::ReadUrl;
pub use selection::{
    CrawlSelection, CrawlSelectionReview, PlannedCrawl, SelectedCrawlSpec, StartCrawlOutcome,
    StartCrawlSelectionOptions,
};

#[cfg(doctest)]
mod docs_samples {
    include!(concat!(env!("OUT_DIR"), "/docs_samples.rs"));
}
