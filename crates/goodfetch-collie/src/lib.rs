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
    AiWorkResult, AmbiguityReason, Answer, AriaRole, BoxError, Call, CallCancelledDetails,
    CancelledBy, Checkpoint, CheckpointSaved, ClosedValue, Connection, ConvertEncodingSource,
    ConvertFormats, ConvertParams, ConvertResult, CreatedSchedule, DeadlineExceededDetails,
    DeclareEffect, DispatchDecision, DocumentOmission, DocumentOmissionReason, DocumentPage,
    DocumentPageStatus, DocumentTextStatus, Effect, EffectResult, Ended, Error, ErrorCode,
    ErrorDetails, EventStream, ExampleLocator, ExampleTarget, Exchange, FieldValues,
    GridOverflowPolicy, GridPosition, HandlerCall, HandlerlessStart, HumanPause,
    HumanPauseDeclinedDetails, HumanPauseResult, Identities, InspectRunOutcome, InspectRunsOptions,
    KeyValueStore, KeyValueStoreView, LayoutBlock, LayoutBlockKind, Limits, LocateTextLimits,
    LocateTextParams, LocateTextResult, Locator, LocatorFilterOptions, LocatorQuery, LocatorRegex,
    MatchSelector, Money, MoneyError, NoTraceMark, Page, PartialOutput, PauseResolvedBy,
    PauseUntil, PlannedRun, Query, RawCall, RecordingSaved, RelatedNode, RelatedSuggestion,
    Response, RoleOptions, Run, RunSelection, RunTimelineParams, RunTimelineResult, RunTrace,
    RunView, SaveFile, Schedule, Schedules, Schema, SchemaError, SearchTruncation,
    SecretPlaceholder, SecretRequest, SelectedRunKind, SelectedRunSpec, SelectionCancel,
    SelectionReview, Session, SnapshotStaleDetails, Start, StartRunOutcome, StartSelectionOptions,
    StopRunOutcome, StopRunTarget, StopRunsOptions, StoredBytes, SuggestRelatedLimits,
    SuggestRelatedParams, SuggestRelatedResult, SuggestTruncation, SuggestionAmbiguity,
    SuggestionExampleInvalidDetails, SuggestionExampleInvalidReason, TableAnomaly, TableCellKind,
    TableCellScope, TableGrid, TableGridOutcome, TableGridRefusal, TableGridSlot, TableHeaderRef,
    TableSection, TableSectionKind, TableSourceCell, TableSpanAttribute, TableTruncation,
    TableTruncationReason, TablesFormat, TablesOptions, TextInput, TextLocationMatch, TextMatch,
    TextOptions, TextPatternInvalidDetails, TextQuery, TimelineArtifact, TimelineKind,
    TimelineStep, TraceKeep, TraceSaved, TraceStepArtifact, UniqueSelectorFailureReason,
    UnsentReason, UrlMatcher, UsageKind, VerifyWebhookOptions, WaitedFor, events, inspect_runs,
    logging, new_planned_run_id, plugins, schemars, secret, settings, sort_needs_you_items,
    stop_runs, verify_webhook, verify_webhook_with,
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

/// Emits the shared async `Connection` inherent forwarding methods, `impl
/// Connection`, and `impl AsRef<ClientConnection>` for a Product connection
/// wrapping `linked: ProductConnection` (ADRs 0087, 0095, and 0099).
#[doc(hidden)]
#[macro_export]
macro_rules! __impl_product_connection_methods {
    ($ty:ty) => {
        impl $ty {
            /// Opens a view of the Run `run_id` names, one another program
            /// started such as a detached Run, with no round trip (ADR 0102).
            /// The view takes no writer role, and closing it frees only the
            /// view.
            ///
            /// # Errors
            ///
            /// `closed` once the connection is closed.
            pub fn open_run(
                &self,
                run_id: &::goodfetch_protocol::run::RunId,
            ) -> ::std::result::Result<
                ::goodfetch_collie_client::RunView,
                ::goodfetch_collie_client::Error,
            > {
                self.linked.connection().open_run(run_id)
            }

            /// The connection's Schedules, reached without I/O (spec 589):
            /// each call acts on the Schedule store of the engine's major.
            #[must_use]
            pub fn schedules(&self) -> ::goodfetch_collie_client::Schedules {
                self.linked.connection().schedules()
            }

            /// The connection's Saved identities, reached without I/O (ADRs
            /// 0035, 0099): each call acts on this Product major's encrypted
            /// Saved identity store.
            #[must_use]
            pub fn identities(&self) -> ::goodfetch_collie_client::Identities {
                self.linked.connection().identities()
            }

            /// The engine's `secrets.resolve` requests for `caller:<name>`
            /// Secret references opened by Runs on this connection (ADRs 0092
            /// and 0104).
            ///
            /// # Errors
            ///
            /// `setting_invalid` when [`ConnectOptions::resolve_secret`] was
            /// not declared or when another `secret_requests()` stream is
            /// already active, and `closed` once the connection is closed.
            pub fn secret_requests(
                &self,
            ) -> ::std::result::Result<
                ::goodfetch_collie_client::EventStream<::goodfetch_collie_client::SecretRequest>,
                ::goodfetch_collie_client::Error,
            > {
                self.linked.connection().secret_requests()
            }
        }

        /// The Connection both Products' connections implement (ADRs 0095 and
        /// 0099), so a helper taking `&impl Connection` accepts this Product's
        /// connection; its members are the inherent ones above.
        impl ::goodfetch_collie_client::Connection for $ty {
            fn start(&self) -> ::goodfetch_collie_client::Start {
                <$ty>::start(self)
            }

            fn start_recipe(&self, recipe: &str) -> ::goodfetch_collie_client::HandlerlessStart {
                <$ty>::start_recipe(self, recipe)
            }

            fn start_catalog_run(
                &self,
                target: ::goodfetch_protocol::run::CatalogTarget,
            ) -> ::goodfetch_collie_client::HandlerlessStart {
                <$ty>::start_catalog_run(self, target)
            }

            fn open_run(
                &self,
                run_id: &::goodfetch_protocol::run::RunId,
            ) -> ::std::result::Result<
                ::goodfetch_collie_client::RunView,
                ::goodfetch_collie_client::Error,
            > {
                <$ty>::open_run(self, run_id)
            }

            fn schedules(&self) -> ::goodfetch_collie_client::Schedules {
                <$ty>::schedules(self)
            }

            fn identities(&self) -> ::goodfetch_collie_client::Identities {
                <$ty>::identities(self)
            }

            fn call(&self, operation: &str) -> ::goodfetch_collie_client::RawCall {
                <$ty>::call(self, operation)
            }

            fn explain_settings(
                &self,
            ) -> ::goodfetch_collie_client::Query<
                ::goodfetch_protocol::settings::SettingsExplanation,
                ::goodfetch_protocol::settings::ConfigExplainParams,
            > {
                <$ty>::explain_settings(self)
            }

            fn convert(
                &self,
                params: &::goodfetch_protocol::convert::ConvertParams,
            ) -> ::goodfetch_collie_client::Call<::goodfetch_protocol::convert::ConvertResult> {
                <$ty>::convert(self, params)
            }

            async fn close(&self) -> ::std::result::Result<(), ::goodfetch_collie_client::Error> {
                <$ty>::close(self).await
            }
        }

        /// The client crate's connection, the way down to its typed `call` of
        /// a runtime method, which the raw `call` (ADR 0099) does not type.
        impl ::std::convert::AsRef<::goodfetch_collie_client::ClientConnection> for $ty {
            fn as_ref(&self) -> &::goodfetch_collie_client::ClientConnection {
                self.linked.connection()
            }
        }
    };
}

/// Emits the shared blocking `Connection` inherent forwarding methods, `impl
/// blocking::Connection`, and `impl AsRef<blocking::ClientConnection>` for a
/// blocking Product connection wrapping `connection: blocking::ClientConnection`
/// (ADRs 0081, 0087, 0095, and 0099).
#[doc(hidden)]
#[macro_export]
macro_rules! __impl_blocking_product_connection_methods {
    ($ty:ty) => {
        impl $ty {
            /// Opens a view of the Run `run_id` names with no round trip, so
            /// nothing blocks.
            ///
            /// # Errors
            ///
            /// `closed` once the connection is closed.
            pub fn open_run(
                &self,
                run_id: &::goodfetch_protocol::run::RunId,
            ) -> ::std::result::Result<
                ::goodfetch_collie_client::blocking::RunView,
                ::goodfetch_collie_client::Error,
            > {
                self.connection.open_run(run_id)
            }

            /// The connection's Schedules, reached without I/O.
            #[must_use]
            pub fn schedules(&self) -> ::goodfetch_collie_client::blocking::Schedules {
                self.connection.schedules()
            }

            /// The connection's Saved identities, reached without I/O.
            #[must_use]
            pub fn identities(&self) -> ::goodfetch_collie_client::blocking::Identities {
                self.connection.identities()
            }

            /// The engine's `secrets.resolve` requests as a blocking iterator.
            ///
            /// # Errors
            ///
            /// `setting_invalid` when `ConnectOptions::resolve_secret` was not
            /// declared or when another `secret_requests()` stream is already
            /// active, and `closed` once the connection is closed.
            pub fn secret_requests(
                &self,
            ) -> ::std::result::Result<
                ::goodfetch_collie_client::blocking::EventIter<
                    ::goodfetch_collie_client::SecretRequest,
                >,
                ::goodfetch_collie_client::Error,
            > {
                self.connection.secret_requests()
            }
        }

        /// The blocking Connection both Products' blocking connections
        /// implement (ADRs 0095 and 0099), so a helper taking
        /// `&impl blocking::Connection` accepts this Product's blocking
        /// connection; its members are the inherent ones above.
        impl ::goodfetch_collie_client::blocking::Connection for $ty {
            fn start(&self) -> ::goodfetch_collie_client::blocking::Start {
                <$ty>::start(self)
            }

            fn start_recipe(
                &self,
                recipe: &str,
            ) -> ::goodfetch_collie_client::blocking::HandlerlessStart {
                <$ty>::start_recipe(self, recipe)
            }

            fn start_catalog_run(
                &self,
                target: ::goodfetch_protocol::run::CatalogTarget,
            ) -> ::goodfetch_collie_client::blocking::HandlerlessStart {
                <$ty>::start_catalog_run(self, target)
            }

            fn open_run(
                &self,
                run_id: &::goodfetch_protocol::run::RunId,
            ) -> ::std::result::Result<
                ::goodfetch_collie_client::blocking::RunView,
                ::goodfetch_collie_client::Error,
            > {
                <$ty>::open_run(self, run_id)
            }

            fn schedules(&self) -> ::goodfetch_collie_client::blocking::Schedules {
                <$ty>::schedules(self)
            }

            fn identities(&self) -> ::goodfetch_collie_client::blocking::Identities {
                <$ty>::identities(self)
            }

            fn call(&self, operation: &str) -> ::goodfetch_collie_client::blocking::RawCall {
                <$ty>::call(self, operation)
            }

            fn explain_settings(
                &self,
            ) -> ::goodfetch_collie_client::blocking::Query<
                ::goodfetch_protocol::settings::SettingsExplanation,
                ::goodfetch_protocol::settings::ConfigExplainParams,
            > {
                <$ty>::explain_settings(self)
            }

            fn convert(
                &self,
                params: &::goodfetch_protocol::convert::ConvertParams,
            ) -> ::goodfetch_collie_client::blocking::Call<
                ::goodfetch_protocol::convert::ConvertResult,
            > {
                <$ty>::convert(self, params)
            }

            fn close(&self) -> ::std::result::Result<(), ::goodfetch_collie_client::Error> {
                <$ty>::close(self)
            }
        }

        /// The client crate's connection, the way down to its typed `call` of
        /// a runtime method, which the raw `call` (ADR 0099) does not type.
        impl ::std::convert::AsRef<::goodfetch_collie_client::blocking::ClientConnection> for $ty {
            fn as_ref(&self) -> &::goodfetch_collie_client::blocking::ClientConnection {
                &self.connection
            }
        }
    };
}
