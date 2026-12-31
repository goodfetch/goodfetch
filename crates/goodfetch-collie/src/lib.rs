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
            /// Leaving the scope or `close()` stops the Run with a Checkpoint.
            /// `finish()` ends it.
            ///
            /// In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK
            /// installs no signal handler, and a signal the program does not
            /// handle ends it as a crash would (ADRs 0078, 0093).
            ///
            /// Starts a Run its program drives, and answers once it is
            /// started. A Run ID names the Run for good, and a start under one
            /// acts on what the Run index holds (ADR 0102): no such Run begins
            /// it, `new`; an interrupted Run, stopped, failed, or running with
            /// no live writer, resumes from its committed state at the next
            /// run epoch, `resumed`, as `run.resume` does; a finished Run is
            /// answered as it ended with no handler called, `ended`. A Run
            /// live with a writer, in this engine or another, fails with
            /// `run_in_use`; a Run started with other inputs or by another
            /// caller with `run_conflict` listing each difference; a Run the
            /// Run index lists whose state is missing or unreadable with
            /// `run_state_unavailable`, never starting afresh.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            ///
            /// The start of a Run the program drives (`run.start`), which
            /// awaiting sends: a resume is logged at info and a start that
            /// found its Run ended at warning, through `tracing`.
            pub fn start(&self) -> ::goodfetch_collie_client::Start {
                self.linked.connection().start()
            }

            /// Starts a Recipe's run, a Run with no handler in the program,
            /// and answers once it is started. Its Run ID works as
            /// `run.start`'s. With `detached`, the Run outlives the program
            /// that started it: closing its value frees only the value,
            /// `run.finish` waits for its end and `run.stop` stops it.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            ///
            /// The start of a Recipe's run (`recipe.start`), which awaiting
            /// sends: `recipe` is an installed Recipe's name or the path to
            /// its manifest.
            pub fn start_recipe(
                &self,
                recipe: &str,
            ) -> ::goodfetch_collie_client::HandlerlessStart {
                self.linked.connection().start_recipe(recipe)
            }

            /// Starts a code-free catalog run, a Run with no handler in the
            /// program whose verbs come from the catalog (ADR 0036): an
            /// Extraction of a page by a schema, `extract`, an Agent task,
            /// `agent`, or a Plan replayed with no model call, `plan_replay`;
            /// and answers once it is started. Its Run ID works as
            /// `run.start`'s. With `detached`, the Run outlives the program
            /// that started it: closing its value frees only the value,
            /// `run.finish` waits for its end and `run.stop` stops it.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            ///
            /// The start of a code-free catalog run of `target`
            /// (`catalog_run.start`), which awaiting sends.
            pub fn start_catalog_run(
                &self,
                target: ::goodfetch_protocol::run::CatalogTarget,
            ) -> ::goodfetch_collie_client::HandlerlessStart {
                self.linked.connection().start_catalog_run(target)
            }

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

            /// Shows each setting's effective value, the layer that set it and
            /// the layer that locked it, from the built-in defaults, the
            /// Operator policy, user configuration, the project configuration
            /// given and the run layer: the Connection's own settings with the
            /// run values given over them, a live Run's as it opened when
            /// `run_id` names one, or an open Session's over its Run's and
            /// Connection's when `session_id` names one; and lists the keys
            /// only the other Product honours as that Product's.
            ///
            /// What the connection runs with (ADR 0083), as `config explain`
            /// shows it (`config.explain`), which awaiting asks: each setting,
            /// or those `.keys(…)` names, with the origin that set it, the
            /// connection's own settings ([`ConnectOptions::settings`]), which
            /// each Run it starts inherits. A Run's own explanation is
            /// [`Run::explain_settings`](crate::Run::explain_settings). Once
            /// the connection is closed it fails with `closed`.
            pub fn explain_settings(
                &self,
            ) -> ::goodfetch_collie_client::Query<
                ::goodfetch_protocol::settings::SettingsExplanation,
                ::goodfetch_protocol::settings::ConfigExplainParams,
            > {
                self.linked.connection().explain_settings()
            }

            /// Converts caller-supplied Base64 bytes (HTML or PDF) offline
            /// into text, Markdown, fields, or per-page/layout views with zero
            /// network, browser, Run, or persistence.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            pub fn convert(
                &self,
                params: &::goodfetch_protocol::convert::ConvertParams,
            ) -> ::goodfetch_collie_client::Call<::goodfetch_protocol::convert::ConvertResult> {
                self.linked.connection().convert(params)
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
            /// Leaving the scope or `close()` stops the Run with a Checkpoint.
            /// `finish()` ends it.
            ///
            /// In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK
            /// installs no signal handler, and a signal the program does not
            /// handle ends it as a crash would (ADRs 0078, 0093).
            ///
            /// Starts a Run its program drives, and answers once it is
            /// started. A Run ID names the Run for good, and a start under one
            /// acts on what the Run index holds (ADR 0102): no such Run begins
            /// it, `new`; an interrupted Run, stopped, failed, or running with
            /// no live writer, resumes from its committed state at the next
            /// run epoch, `resumed`, as `run.resume` does; a finished Run is
            /// answered as it ended with no handler called, `ended`. A Run
            /// live with a writer, in this engine or another, fails with
            /// `run_in_use`; a Run started with other inputs or by another
            /// caller with `run_conflict` listing each difference; a Run the
            /// Run index lists whose state is missing or unreadable with
            /// `run_state_unavailable`, never starting afresh.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            ///
            /// The start of a Run the program drives (`run.start`), which
            /// `send()` sends.
            pub fn start(&self) -> ::goodfetch_collie_client::blocking::Start {
                self.connection.start()
            }

            /// Starts a Recipe's run, a Run with no handler in the program,
            /// and answers once it is started. Its Run ID works as
            /// `run.start`'s. With `detached`, the Run outlives the program
            /// that started it: closing its value frees only the value,
            /// `run.finish` waits for its end and `run.stop` stops it.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            ///
            /// The start of a Recipe's run, which `send()` sends.
            pub fn start_recipe(
                &self,
                recipe: &str,
            ) -> ::goodfetch_collie_client::blocking::HandlerlessStart {
                self.connection.start_recipe(recipe)
            }

            /// Starts a code-free catalog run, a Run with no handler in the
            /// program whose verbs come from the catalog (ADR 0036): an
            /// Extraction of a page by a schema, `extract`, an Agent task,
            /// `agent`, or a Plan replayed with no model call, `plan_replay`;
            /// and answers once it is started. Its Run ID works as
            /// `run.start`'s. With `detached`, the Run outlives the program
            /// that started it: closing its value frees only the value,
            /// `run.finish` waits for its end and `run.stop` stops it.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            ///
            /// The start of a code-free catalog run, which `send()` sends.
            pub fn start_catalog_run(
                &self,
                target: ::goodfetch_protocol::run::CatalogTarget,
            ) -> ::goodfetch_collie_client::blocking::HandlerlessStart {
                self.connection.start_catalog_run(target)
            }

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

            /// Shows each setting's effective value, the layer that set it and
            /// the layer that locked it, from the built-in defaults, the
            /// Operator policy, user configuration, the project configuration
            /// given and the run layer: the Connection's own settings with the
            /// run values given over them, a live Run's as it opened when
            /// `run_id` names one, or an open Session's over its Run's and
            /// Connection's when `session_id` names one; and lists the keys
            /// only the other Product honours as that Product's.
            ///
            /// What the connection runs with, which `send()` asks.
            pub fn explain_settings(
                &self,
            ) -> ::goodfetch_collie_client::blocking::Query<
                ::goodfetch_protocol::settings::SettingsExplanation,
                ::goodfetch_protocol::settings::ConfigExplainParams,
            > {
                self.connection.explain_settings()
            }

            /// Converts caller-supplied Base64 bytes (HTML or PDF) offline
            /// into text, Markdown, fields, or per-page/layout views with zero
            /// network, browser, Run, or persistence.
            ///
            /// Experimental: outside semver until it is promoted (ADR 0030).
            pub fn convert(
                &self,
                params: &::goodfetch_protocol::convert::ConvertParams,
            ) -> ::goodfetch_collie_client::blocking::Call<
                ::goodfetch_protocol::convert::ConvertResult,
            > {
                self.connection.convert(params)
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
