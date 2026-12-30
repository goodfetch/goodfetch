//! Which Error codes each of the protocol's details types holds the
//! details of (ADR 0099), so an SDK's error reads them by type with
//! `details::<D>()`. A type of one code is named for it, `<Code>Details`,
//! which the tests check in the table below; the few that several codes share, or that
//! another message also carries, list their codes by hand. The TypeScript
//! and Python SDKs read the same types typed, as [`TYPED_IN_SDKS`] lists
//! them, without the fields every error carries. Its tests also
//! check that each catalog code has its `ErrorCode` constant, which needs
//! every Product's modules.

use schemars::JsonSchema;

use crate::catalog::{SchemaOf, schema_of};
use crate::error_code::{ErrorCode, ErrorDetails};
use crate::foxhound::error_code as foxhound;

/// The Error codes whose details name `retry_after` as a point in time, the
/// time the site's `Retry-After` asks for (ADRs 0092 and 0118), which each
/// SDK's class of the code reads as its own `retryAfter` field.
pub const RETRY_AFTER_POINT_IN_TIME: &[ErrorCode] =
    &[ErrorCode::BLOCKED, foxhound::RESPONSE_UNAVAILABLE];

/// The Error codes whose details name `retry_after` as a duration in
/// milliseconds, how long a Model provider asks to wait (ADR 0101), which
/// each SDK's class of the code reads as its own `retryAfter` field, a
/// duration: milliseconds in TypeScript, a `timedelta` in Python.
pub const RETRY_AFTER_DURATION: &[ErrorCode] = &[ErrorCode::MODEL_UNAVAILABLE];

/// A details type the SDKs read typed: the codes whose details it holds and
/// its schema.
pub struct TypedDetails {
    /// The codes whose details these are.
    pub codes: &'static [ErrorCode],
    /// Its schema, registered with the bundle's generator.
    pub schema: SchemaOf,
}

impl TypedDetails {
    /// The details type `D`.
    pub const fn of<D: ErrorDetails + JsonSchema>() -> Self {
        Self {
            codes: D::CODES,
            schema: schema_of::<D>,
        }
    }
}

/// The schema of the details type the SDKs read typed for the code `name`,
/// if any: the catalog's [`DetailsOf`](crate::catalog::sections::DetailsOf).
pub fn typed_details_of(name: &str) -> Option<SchemaOf> {
    TYPED_IN_SDKS
        .iter()
        .find(|typed| typed.codes.iter().any(|code| code.as_str() == name))
        .map(|typed| typed.schema)
}

/// Implements [`ErrorDetails`] for each type of the table, naming its code,
/// and lists them, after the types `also` names, as [`TYPED_IN_SDKS`].
macro_rules! details {
    (also: [$($also:path),* $(,)?]; $($details:path => $code:expr),+ $(,)?) => {
        $(impl ErrorDetails for $details {
            const CODES: &'static [ErrorCode] = &[$code];
        })+

        /// The details types the TypeScript and Python SDKs read typed, each
        /// on its codes' classes (ADR 0079): every type this module names,
        /// `blocked`'s in Foxhound's reading alone. The catalog names each
        /// under its codes' `details`.
        pub const TYPED_IN_SDKS: &[TypedDetails] = &[
            $(TypedDetails::of::<$also>(),)*
            $(TypedDetails::of::<$details>(),)+
        ];
    };
}

impl ErrorDetails for crate::run::RunDetails {
    const CODES: &'static [ErrorCode] = &[
        ErrorCode::RUN_NOT_FOUND,
        ErrorCode::RUN_IN_USE,
        ErrorCode::RUN_BUSY,
        ErrorCode::RUN_NOT_OWNED,
        ErrorCode::RUN_LIVE,
        ErrorCode::RUN_STATE_UNAVAILABLE,
        ErrorCode::RUN_ENDED,
        foxhound::RUN_NOT_CONTINUOUS,
    ];
}

/// `blocked`'s details as Collie reads them, its cause Collie's.
impl ErrorDetails for crate::page::BlockedDetails {
    const CODES: &'static [ErrorCode] = &[ErrorCode::BLOCKED];
}

/// `blocked`'s details as Foxhound reads them, its cause Foxhound's, which
/// holds every Product's causes as the bundle's `BlockCause` does: the
/// SDKs read this one typed, each Product's projection keeping its own.
impl ErrorDetails for crate::foxhound::block::BlockedDetails {
    const CODES: &'static [ErrorCode] = &[ErrorCode::BLOCKED];
}

impl ErrorDetails for crate::run::ReachedLimit {
    const CODES: &'static [ErrorCode] = &[ErrorCode::LIMIT_REACHED];
}

impl ErrorDetails for crate::run::UncertainEffect {
    const CODES: &'static [ErrorCode] = &[ErrorCode::EFFECT_UNCERTAIN];
}

impl ErrorDetails for crate::plugin::kinds::PluginHandlerFailedDetails {
    const CODES: &'static [ErrorCode] = &[
        ErrorCode::BROWSER_HANDLER_FAILED,
        ErrorCode::MODEL_HANDLER_FAILED,
        ErrorCode::DECISION_HANDLER_FAILED,
        ErrorCode::CHALLENGE_HANDLER_FAILED,
        ErrorCode::PROXY_HANDLER_FAILED,
        ErrorCode::SEARCH_HANDLER_FAILED,
        ErrorCode::CODE_HANDLER_FAILED,
        ErrorCode::SECRET_HANDLER_FAILED,
    ];
}

details! {
    also: [
        crate::run::RunDetails,
        crate::run::ReachedLimit,
        crate::run::UncertainEffect,
        crate::foxhound::block::BlockedDetails,
        crate::plugin::kinds::PluginHandlerFailedDetails,
    ];
    crate::accounts::PermissionDeniedDetails => ErrorCode::PERMISSION_DENIED,
    crate::accounts::TokenNotAuthorizedDetails => ErrorCode::TOKEN_NOT_AUTHORIZED,
    crate::browser_cache::ArtifactDownloadFailedDetails => ErrorCode::ARTIFACT_DOWNLOAD_FAILED,
    crate::browser_cache::ArtifactUnavailableOfflineDetails => ErrorCode::ARTIFACT_UNAVAILABLE_OFFLINE,
    crate::browser_cache::BrowserNotInstalledDetails => ErrorCode::BROWSER_NOT_INSTALLED,
    crate::checkpoint::CheckpointBehindDetails => ErrorCode::CHECKPOINT_BEHIND,
    crate::checkpoint::FileWriteFailedDetails => ErrorCode::FILE_WRITE_FAILED,
    crate::checkpoint::FormatVersionUnsupportedDetails => ErrorCode::FORMAT_VERSION_UNSUPPORTED,
    crate::checkpoint::PathNotWritableDetails => ErrorCode::PATH_NOT_WRITABLE,
    crate::checkpoint::SessionBoundToMachineDetails => ErrorCode::SESSION_BOUND_TO_MACHINE,
    crate::connection::CallCancelledDetails => ErrorCode::CALL_CANCELLED,
    crate::connection::ConnectionOverloadedDetails => ErrorCode::CONNECTION_OVERLOADED,
    crate::connection::DeadlineExceededDetails => ErrorCode::DEADLINE_EXCEEDED,
    crate::connection::EdgeHandlersUnsupportedDetails => ErrorCode::EDGE_HANDLERS_UNSUPPORTED,
    crate::connection::InternalDetails => ErrorCode::INTERNAL,
    crate::connection::NotInProductDetails => ErrorCode::NOT_IN_PRODUCT,
    crate::connection::PersonRequiredDetails => ErrorCode::PERSON_REQUIRED,
    crate::connection::ProtocolVersionUnsupportedDetails => ErrorCode::PROTOCOL_VERSION_UNSUPPORTED,
    crate::connection::TooManyCallsDetails => ErrorCode::TOO_MANY_CALLS,
    crate::convert::ConvertEncodingUnresolvedDetails => ErrorCode::CONVERT_ENCODING_UNRESOLVED,
    crate::convert::ConvertFormatUnsupportedDetails => ErrorCode::CONVERT_FORMAT_UNSUPPORTED,
    crate::convert::ConvertInputInvalidDetails => ErrorCode::CONVERT_INPUT_INVALID,
    crate::connection::EnginePanickedDetails => ErrorCode::ENGINE_PANICKED,
    crate::connection::EngineExitedDetails => ErrorCode::ENGINE_EXITED,
    crate::daemon::DaemonDrainingDetails => ErrorCode::DAEMON_DRAINING,
    crate::daemon::DaemonStopUnconfirmedDetails => ErrorCode::DAEMON_STOP_UNCONFIRMED,
    crate::daemon::DaemonUnreachableDetails => ErrorCode::DAEMON_UNREACHABLE,
    crate::daemon::NotADaemonDetails => ErrorCode::NOT_A_DAEMON,
    crate::daemon::SetupRequiredDetails => ErrorCode::SETUP_REQUIRED,
    crate::dns::AddressFamilyUnavailableDetails => ErrorCode::ADDRESS_FAMILY_UNAVAILABLE,
    crate::dns::NameLookupFailedDetails => ErrorCode::NAME_LOOKUP_FAILED,
    crate::dns::NameNotResolvedDetails => ErrorCode::NAME_NOT_RESOLVED,
    crate::egress::CdpUrlNotAllowedDetails => ErrorCode::CDP_URL_NOT_ALLOWED,
    crate::egress::EgressRefusedDetails => ErrorCode::EGRESS_REFUSED,
    crate::egress::LocalAddressUnavailableDetails => ErrorCode::LOCAL_ADDRESS_UNAVAILABLE,
    crate::events::ListenerEventsLostDetails => ErrorCode::LISTENER_EVENTS_LOST,
    crate::executables::ExecutableBlockedBySmartAppControlDetails => ErrorCode::EXECUTABLE_BLOCKED_BY_SMART_APP_CONTROL,
    crate::foxhound::batch::CursorInvalidDetails => foxhound::CURSOR_INVALID,
    crate::foxhound::crawl::AttemptEndedDetails => foxhound::ATTEMPT_ENDED,
    crate::foxhound::crawl::CrawlNotImportableDetails => foxhound::CRAWL_NOT_IMPORTABLE,
    crate::foxhound::crawl::HandlerFailedDetails => foxhound::HANDLER_FAILED,
    crate::foxhound::crawl::LabelUnknownDetails => foxhound::LABEL_UNKNOWN,
    crate::foxhound::crawl::ResponsesNotKeptDetails => foxhound::RESPONSES_NOT_KEPT,
    crate::foxhound::crawl::StagingFullDetails => foxhound::STAGING_FULL,
    crate::foxhound::dataset::DatasetDuplicateDetails => foxhound::DATASET_DUPLICATE,
    crate::foxhound::dataset::DatasetGapDetails => foxhound::DATASET_GAP,
    crate::foxhound::dataset::DatasetKeyInvalidDetails => foxhound::DATASET_KEY_INVALID,
    crate::foxhound::dataset::DatasetUnknownDetails => foxhound::DATASET_UNKNOWN,
    crate::foxhound::dataset::RecordInvalidDetails => foxhound::RECORD_INVALID,
    crate::foxhound::dataset_view::DatasetPositionExpiredDetails => foxhound::DATASET_POSITION_EXPIRED,
    crate::foxhound::export::CsvHeaderCollisionDetails => foxhound::CSV_HEADER_COLLISION,
    crate::foxhound::export::ExportSelectionChangedDetails => foxhound::EXPORT_SELECTION_CHANGED,
    crate::foxhound::export::SheetCapacityExceededDetails => foxhound::SHEET_CAPACITY_EXCEEDED,
    crate::foxhound::fetch::BrowserRequiredDetails => foxhound::BROWSER_REQUIRED,
    crate::foxhound::fetch::FetchBackendUnavailableDetails => foxhound::FETCH_BACKEND_UNAVAILABLE,
    crate::foxhound::fetch::FetchHandlerFailedDetails => foxhound::FETCH_HANDLER_FAILED,
    crate::foxhound::fetch::ResponseNotDocumentDetails => foxhound::RESPONSE_NOT_DOCUMENT,
    crate::foxhound::frontier::PayloadInvalidDetails => foxhound::PAYLOAD_INVALID,
    crate::foxhound::frontier::PayloadSchemaChangedDetails => foxhound::PAYLOAD_SCHEMA_CHANGED,
    crate::foxhound::hook::HookIneffectiveDetails => foxhound::HOOK_INEFFECTIVE,
    crate::foxhound::hook::HookUndeclaredDetails => foxhound::HOOK_UNDECLARED,
    crate::foxhound::hook::HookUnknownDetails => foxhound::HOOK_UNKNOWN,
    crate::foxhound::outcomes::ResponseUnavailableDetails => foxhound::RESPONSE_UNAVAILABLE,
    crate::foxhound::sink::SinkGuaranteeUnmetDetails => foxhound::SINK_GUARANTEE_UNMET,
    crate::foxhound::sql_tab::QueryInvalidDetails => foxhound::QUERY_INVALID,
    crate::foxhound::sql_tab::QueryMemoryExceededDetails => foxhound::QUERY_MEMORY_EXCEEDED,
    crate::governor::PageMemoryExceededDetails => ErrorCode::PAGE_MEMORY_EXCEEDED,
    crate::group::LeadEpochStaleDetails => ErrorCode::LEAD_EPOCH_STALE,
    crate::hook::HeaderForbiddenDetails => ErrorCode::HEADER_FORBIDDEN,
    crate::hook::HookDuplicateDetails => ErrorCode::HOOK_DUPLICATE,
    crate::hook::HookFailedDetails => ErrorCode::HOOK_FAILED,
    crate::hostile_input::HeaderValueInvalidDetails => ErrorCode::HEADER_VALUE_INVALID,
    crate::hostile_input::PathUnsafeDetails => ErrorCode::PATH_UNSAFE,
    crate::key_value_store::ValueInvalidDetails => ErrorCode::VALUE_INVALID,
    crate::live_view::LiveViewGrantInvalidDetails => ErrorCode::LIVE_VIEW_GRANT_INVALID,
    crate::live_view::LiveViewViewerLimitDetails => ErrorCode::LIVE_VIEW_VIEWER_LIMIT,
    crate::mcp::ContinuationCapacityExceededDetails => ErrorCode::CONTINUATION_CAPACITY_EXCEEDED,
    crate::mcp::ContinuationExpiredDetails => ErrorCode::CONTINUATION_EXPIRED,
    crate::mcp::ContinuationNotFoundDetails => ErrorCode::CONTINUATION_NOT_FOUND,
    crate::mcp::ContinuationOwnerLostDetails => ErrorCode::CONTINUATION_OWNER_LOST,
    crate::mcp::ContinuationReadCancelledDetails => ErrorCode::CONTINUATION_READ_CANCELLED,
    crate::mcp::ContinuationUnsupportedDetails => ErrorCode::CONTINUATION_UNSUPPORTED,
    crate::model::ModelUnavailableDetails => ErrorCode::MODEL_UNAVAILABLE,
    crate::notifications::WebhookInvalidDetails => ErrorCode::WEBHOOK_INVALID,
    crate::page::BodyNotFoundDetails => ErrorCode::BODY_NOT_FOUND,
    crate::page::BrowserLaunchFailedDetails => ErrorCode::BROWSER_LAUNCH_FAILED,
    crate::page::BrowserNeedsGuiSessionDetails => ErrorCode::BROWSER_NEEDS_GUI_SESSION,
    crate::page::LoggedOutDetails => ErrorCode::LOGGED_OUT,
    crate::page::NavigationFailedDetails => ErrorCode::NAVIGATION_FAILED,
    crate::page::NavigationInterruptedDetails => ErrorCode::NAVIGATION_INTERRUPTED,
    crate::page::PageCheckFailedDetails => ErrorCode::PAGE_CHECK_FAILED,
    crate::page::PageCrashedDetails => ErrorCode::PAGE_CRASHED,
    crate::page::PatternUnsupportedDetails => ErrorCode::PATTERN_UNSUPPORTED,
    crate::page::ResponseTruncatedDetails => ErrorCode::RESPONSE_TRUNCATED,
    crate::page::SelectorInvalidDetails => ErrorCode::SELECTOR_INVALID,
    crate::page::SitePreferencesRefusedDetails => ErrorCode::SITE_PREFERENCES_REFUSED,
    crate::page::TargetNotUniqueDetails => ErrorCode::TARGET_NOT_UNIQUE,
    crate::page::TargetUnsupportedDetails => ErrorCode::TARGET_UNSUPPORTED,
    crate::page::ai_work::NotVerifiedDetails => ErrorCode::NOT_VERIFIED,
    crate::page::ai_work::PageNavigatedDuringCallDetails => ErrorCode::PAGE_NAVIGATED_DURING_CALL,
    crate::page::attended::SessionControlHeldDetails => ErrorCode::SESSION_CONTROL_HELD,
    crate::page::TooManyRedirectsDetails => ErrorCode::TOO_MANY_REDIRECTS,
    crate::page::cdp_session::CdpCommandRefusedDetails => ErrorCode::CDP_COMMAND_REFUSED,
    crate::page::lend::AttachEndedDetails => ErrorCode::ATTACH_ENDED,
    crate::page::lend::SessionReservedDetails => ErrorCode::SESSION_RESERVED,
    crate::page::borrow::BorrowRequiresCdpDetails => ErrorCode::BORROW_REQUIRES_CDP,
    crate::page::cdp_url::CdpUrlNotBrowserDetails => ErrorCode::CDP_URL_NOT_BROWSER,
    crate::page::cdp_url::CdpUrlUnauthorizedDetails => ErrorCode::CDP_URL_UNAUTHORIZED,
    crate::page::cdp_url::CdpUrlUnreachableDetails => ErrorCode::CDP_URL_UNREACHABLE,
    crate::page::challenge::ChallengeUnsolvedDetails => ErrorCode::CHALLENGE_UNSOLVED,
    crate::page::dialog::DialogAlreadyHandledDetails => ErrorCode::DIALOG_ALREADY_HANDLED,
    crate::page::events::BodyUnavailableDetails => ErrorCode::BODY_UNAVAILABLE,
    crate::page::functions::PageFunctionFailedDetails => ErrorCode::PAGE_FUNCTION_FAILED,
    crate::page::functions::PageValueInvalidDetails => ErrorCode::PAGE_VALUE_INVALID,
    crate::page::identity::SavedIdentityMismatchDetails => ErrorCode::SAVED_IDENTITY_MISMATCH,
    crate::page::identity::SavedIdentityNotFoundDetails => ErrorCode::SAVED_IDENTITY_NOT_FOUND,
    crate::page::passages::PassageInvalidDetails => ErrorCode::PASSAGE_INVALID,
    crate::page::selectors::SnapshotStaleDetails => ErrorCode::SNAPSHOT_STALE,
    crate::page::selectors::TextPatternInvalidDetails => ErrorCode::TEXT_PATTERN_INVALID,
    crate::page::selectors::SuggestionExampleInvalidDetails => ErrorCode::SUGGESTION_EXAMPLE_INVALID,
    crate::page::pause::HumanPauseDeclinedDetails => ErrorCode::HUMAN_PAUSE_DECLINED,
    crate::page::session::DomainNotAllowedDetails => ErrorCode::DOMAIN_NOT_ALLOWED,
    crate::page::session::SessionNotSavableDetails => ErrorCode::SESSION_NOT_SAVABLE,
    crate::page::session::SessionPersistenceFailedDetails => ErrorCode::SESSION_PERSISTENCE_FAILED,
    crate::page::proxy::ProxyAuthFailedDetails => ErrorCode::PROXY_AUTH_FAILED,
    crate::page::proxy::ProxyProviderUnavailableDetails => ErrorCode::PROXY_PROVIDER_UNAVAILABLE,
    crate::page::proxy::ProxyRelayUnavailableDetails => ErrorCode::PROXY_RELAY_UNAVAILABLE,
    crate::page::proxy::ProxyUnavailableDetails => ErrorCode::PROXY_UNAVAILABLE,
    crate::page::route::PageHandlerFailedDetails => ErrorCode::PAGE_HANDLER_FAILED,
    crate::page::route::RouteAlreadyHandledDetails => ErrorCode::ROUTE_ALREADY_HANDLED,
    crate::plugin::ConfinementUnavailableDetails => ErrorCode::CONFINEMENT_UNAVAILABLE,
    crate::plugin::PluginChangedDetails => ErrorCode::PLUGIN_CHANGED,
    crate::plugin::PluginLimitExceededDetails => ErrorCode::PLUGIN_LIMIT_EXCEEDED,
    crate::plugin::add::PluginAttestationInvalidDetails => ErrorCode::PLUGIN_ATTESTATION_INVALID,
    crate::plugin::add::PluginDigestMismatchDetails => ErrorCode::PLUGIN_DIGEST_MISMATCH,
    crate::plugin::add::PluginNameAmbiguousDetails => ErrorCode::PLUGIN_NAME_AMBIGUOUS,
    crate::plugin::approvals::PluginNotAllowedDetails => ErrorCode::PLUGIN_NOT_ALLOWED,
    crate::plugin::approvals::PluginPermissionDeniedDetails => ErrorCode::PLUGIN_PERMISSION_DENIED,
    crate::plugin::extractor::ExtractHandlerFailedDetails => ErrorCode::EXTRACT_HANDLER_FAILED,
    crate::plugin::extractor::ExtractorUnavailableDetails => ErrorCode::EXTRACTOR_UNAVAILABLE,
    crate::plugin::index::PluginIndexStaleDetails => ErrorCode::PLUGIN_INDEX_STALE,
    crate::plugin::index::PluginRevokedDetails => ErrorCode::PLUGIN_REVOKED,
    crate::plugin::kinds::BrowserBackendUnavailableDetails => ErrorCode::BROWSER_BACKEND_UNAVAILABLE,
    crate::plugin::kinds::ChallengeSolverUnavailableDetails => ErrorCode::CHALLENGE_SOLVER_UNAVAILABLE,
    crate::plugin::kinds::CodeSourceUnavailableDetails => ErrorCode::CODE_SOURCE_UNAVAILABLE,
    crate::plugin::kinds::DecisionProviderUnavailableDetails => ErrorCode::DECISION_PROVIDER_UNAVAILABLE,
    crate::plugin::kinds::SearchProviderUnavailableDetails => ErrorCode::SEARCH_PROVIDER_UNAVAILABLE,
    crate::plugin::notification::NotificationChannelUnavailableDetails => ErrorCode::NOTIFICATION_CHANNEL_UNAVAILABLE,
    crate::plugin::notification::NotificationHandlerFailedDetails => ErrorCode::NOTIFICATION_HANDLER_FAILED,
    crate::plugin::spend::PluginPriceUnknownDetails => ErrorCode::PLUGIN_PRICE_UNKNOWN,
    crate::plugin::update::PluginSignerChangedDetails => ErrorCode::PLUGIN_SIGNER_CHANGED,
    crate::recipe::RecipeInvalidDetails => ErrorCode::RECIPE_INVALID,
    crate::response_cache::ReplayNotAllowedDetails => ErrorCode::REPLAY_NOT_ALLOWED,
    crate::response_limits::ResponseLimitExceededDetails => ErrorCode::RESPONSE_LIMIT_EXCEEDED,
    crate::run::DetachUnsupportedDetails => ErrorCode::DETACH_UNSUPPORTED,
    crate::run::RecordingInvalidDetails => ErrorCode::RECORDING_INVALID,
    crate::run::ResourcesExhaustedDetails => ErrorCode::RESOURCES_EXHAUSTED,
    crate::run::ResponseNotRecordedDetails => ErrorCode::RESPONSE_NOT_RECORDED,
    crate::run::RunConflictDetails => ErrorCode::RUN_CONFLICT,
    crate::run::RunIdInvalidDetails => ErrorCode::RUN_ID_INVALID,
    crate::run::RunInterruptedDetails => ErrorCode::RUN_INTERRUPTED,
    crate::run::RunStateFilesystemUnsupportedDetails => ErrorCode::RUN_STATE_FILESYSTEM_UNSUPPORTED,
    crate::run::RunTargetUnbuiltDetails => ErrorCode::RUN_TARGET_UNBUILT,
    crate::schedule::ScheduleCapExceededDetails => ErrorCode::SCHEDULE_CAP_EXCEEDED,
    crate::schedule::ScheduleExistsDetails => ErrorCode::SCHEDULE_EXISTS,
    crate::schedule::ScheduleNotFoundDetails => ErrorCode::SCHEDULE_NOT_FOUND,
    crate::schedule::ScheduleTriggerInvalidDetails => ErrorCode::SCHEDULE_TRIGGER_INVALID,
    crate::schema_validator::SchemaValidatorFailedDetails => ErrorCode::SCHEMA_VALIDATOR_FAILED,
    crate::secrets::RunKeyMismatchDetails => ErrorCode::RUN_KEY_MISMATCH,
    crate::secrets::SecretDomainNotAllowedDetails => ErrorCode::SECRET_DOMAIN_NOT_ALLOWED,
    crate::secrets::SecretInputRefusedDetails => ErrorCode::SECRET_INPUT_REFUSED,
    crate::secrets::SecretProviderNotSharedDetails => ErrorCode::SECRET_PROVIDER_NOT_SHARED,
    crate::secrets::SecretUnavailableDetails => ErrorCode::SECRET_UNAVAILABLE,
    crate::secrets::SecretUnboundDetails => ErrorCode::SECRET_UNBOUND,
    crate::secrets::SessionExportOpenFailedDetails => ErrorCode::SESSION_EXPORT_OPEN_FAILED,
    crate::security::BrowserSandboxUnavailableDetails => ErrorCode::BROWSER_SANDBOX_UNAVAILABLE,
    crate::settings::CapabilityUnavailableDetails => ErrorCode::CAPABILITY_UNAVAILABLE,
    crate::settings::SettingInvalidDetails => ErrorCode::SETTING_INVALID,
    crate::settings::SettingLockedDetails => ErrorCode::SETTING_LOCKED,
    crate::settings::SettingNotApplicableDetails => ErrorCode::SETTING_NOT_APPLICABLE,
    crate::settings::SettingUnknownDetails => ErrorCode::SETTING_UNKNOWN,
    crate::settings::edit::PolicyConflictDetails => ErrorCode::POLICY_CONFLICT,
    crate::settings::edit::SettingsAuditUnconfirmedDetails => ErrorCode::SETTINGS_AUDIT_UNCONFIRMED,
    crate::tls::CertificateChangedDetails => ErrorCode::CERTIFICATE_CHANGED,
    crate::tls::CertificateExceptionUnsupportedDetails => ErrorCode::CERTIFICATE_EXCEPTION_UNSUPPORTED,
    crate::tls::CertificateInvalidDetails => ErrorCode::CERTIFICATE_INVALID,
    crate::usage::LimitNotUnderstoodDetails => ErrorCode::LIMIT_NOT_UNDERSTOOD,
    crate::usage::LimitRaiseRefusedDetails => ErrorCode::LIMIT_RAISE_REFUSED,
}

#[cfg(test)]
mod tests;
