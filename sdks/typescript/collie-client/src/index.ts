// Where the main types live (ADR 0117): `@goodfetch/collie` holds `Collie`;
// this Collie client package, `@goodfetch/collie-client`, which it
// re-exports, holds `Run`, `Session`, `Page` and `Locator`,
// with the results and errors; `@goodfetch/foxhound` holds `Foxhound`,
// `Crawl`, `Label`, `Dataset` and `CrawlContext`.
//
// `@goodfetch/collie-client` (ADR 0095): the values every Product's
// Connection hands out, a Foxhound program's included, the error classes of
// Collie's Error codes and the Connection both Products' types implement.
// Programs import it through their Product's package; a library serving both
// Products imports it directly. Importing it reads, patches and logs nothing
// (ADR 0078).
export { BaseConnection, type Connection } from "./connection.ts";
export type { EngineInfo, HandlerlessStartOptions, StartOptions } from "./client-connection.ts";
export type { ConnectOptions, ConnectOverOptions } from "./product-connection.ts";
export type { EngineChoice, RemoteDaemon } from "./engine-choice.ts";
export type { Limits, Money } from "./limits.ts";
export type { PageSettings, RunSettings, SessionSettings, Settings } from "./generated/settings.ts";
export type { Logger } from "./logger.ts";
export { SecretPlaceholder, secret, type SecretRequest, type SecretResolver } from "./secrets.ts";
export type {
  LocatorFilterOptions,
  PauseUntilInput,
  RoleOptions,
  TextMatch,
  TextOptions,
} from "./locator.ts";
export { Run } from "./run.ts";
export type { Effect, EffectOptions, EffectResult } from "./effect.ts";
export {
  Checkpoint,
  RunTrace,
  type CheckpointSaveOptions,
  type CheckpointStreamOptions,
  type RunTraceSaveOptions,
  type RunTraceStreamOptions,
} from "./run-copies.ts";
export { RunView, type RunViewStopOptions } from "./run-view.ts";
export {
  RunSelection,
  inspectRuns,
  newPlannedRunId,
  sortNeedsYouItems,
  stopRuns,
  type DispatchDecision,
  type InspectRunOutcome,
  type InspectRunsOptions,
  type IsolatedRunSpec,
  type IsolatedSelectionFields,
  type PlannedRun,
  type SelectedRunKind,
  type SelectedRunSpec,
  type SelectionReview,
  type StartRunOutcome,
  type StartSelectionOptions,
  type StopRunOutcome,
  type StopRunTarget,
  type StopRunsOptions,
  type UnsentReason,
} from "./selection.ts";
export {
  Locator,
  Page,
  Session,
  WebSocket,
  type PageEvents,
  type WebSocketEvents,
} from "./generated/handles.ts";
export type { Listener, Subscription } from "./handle.ts";
export type { Handle, RawCallOptions, RawParams } from "./raw-call.ts";
export type { Sequence } from "./sequence.ts";
export {
  KeyValueStore,
  KeyValueStoreView,
  type KeyValueStoreKeysOptions,
  type StoredBytes,
  type StoredValue,
} from "./key-value-store.ts";
export { Identities, type IdentityCallOptions, type IdentityWriteOptions } from "./identities.ts";
export {
  Schedule,
  Schedules,
  type CreatedSchedule,
  type ScheduleCallOptions,
  type SchedulePreviewOptions,
  type ScheduleWriteOptions,
} from "./schedules.ts";
export { Response } from "./response.ts";
export type { JSONObject, JSONValue } from "./json.ts";
export type {
  JSONSchema,
  Schema,
  SchemaInput,
  SchemaOutput,
  StandardJSONSchemaV1,
  StandardSchemaV1,
  TypedSchema,
} from "./schema.ts";
export * from "./generated/errors.ts";
export { AIWorkResult, type AIWorkFields, type Ended, type PartialOf } from "./ai-work.ts";
export {
  verifyWebhook,
  type VerifyWebhookOptions,
  type WebhookBody,
  type WebhookHeaders,
} from "./webhook.ts";
export type { FieldValue, FieldValues } from "./field-values.ts";
export type {
  BrowserHandler,
  ChallengeHandler,
  CodeHandler,
  DecisionHandler,
  ExtractHandler,
  ModelHandler,
  NotificationHandler,
  ProxyHandler,
  SampleStoreHandler,
  SdkHandlerOptions,
  SearchHandler,
  SecretHandler,
} from "./generated/plugins.ts";
export type {
  Acted,
  AriaRole,
  BlockCause,
  BrowserLaunchParams,
  BrowserLaunchResult,
  BudgetReport,
  CallCancelledDetails,
  CallOptions,
  CancelledBy,
  CatalogTarget,
  ChallengeSolveParams,
  ChallengeSolveResult,
  CheckpointSaved,
  Claim,
  ClosedValue,
  CodeReadParams,
  CodeReadResult,
  Completeness,
  ConsoleMessage,
  DeadlineExceededDetails,
  DecisionDecideParams,
  DecisionDecideResult,
  ExplainedSetting,
  ExtractContentParams,
  ExtractContentResult,
  ExtractionIdentity,
  FormatsRequest,
  FullNotification,
  HookFailedDetails,
  HumanPause,
  HumanPauseDeclinedDetails,
  HumanPauseResult,
  IdentityDeleted,
  IdentityExportParams,
  IdentityExported,
  IdentityImportParams,
  Lifecycle,
  MainContentSource,
  ModelCompleteParams,
  ModelCompleteResult,
  Navigated,
  NeedsYouItem,
  NotificationData,
  NotificationEvent,
  NotificationPayload,
  NotificationSendParams,
  NotificationSendResult,
  OversizedUnit,
  PageClosed,
  PageExchange,
  PageField,
  PageFired,
  PageFormats,
  PagePopup,
  PageRead,
  PageRequest,
  PageResponse,
  PageWebSocket,
  Passage,
  PassageChunk,
  PassageInvalidDetails,
  PassageKind,
  PassageRankMode,
  PassageRef,
  PassageRejectionReason,
  PassageSelection,
  Passages,
  PauseResolvedBy,
  PauseUntil,
  Product,
  ProxyAcquireParams,
  ProxyAcquireResult,
  RangeUnit,
  Recording,
  RecordingMode,
  RecordingSaved,
  Reported,
  ResolvedPassage,
  ResponseRedirect,
  RunIndexRow,
  RunOrigin,
  RunProgress,
  RunReport,
  SampleStorePutParams,
  SampleStorePutResult,
  SearchHit,
  SearchQueryParams,
  SearchQueryResult,
  SecretResolveParams,
  SecretResolveResult,
  SavedIdentityInfo,
  SessionClosed,
  SettingsExplanation,
  SettingsFile,
  SettingsLayer,
  StartedAs,
  StopReason,
  StoppedBy,
  ThinNotification,
  TokenCount,
  TokenCountMode,
  TraceSaved,
  TransformOutcome,
  TransformProvenance,
  UnavailableRange,
  UncertainEffect,
  UnreadField,
  UnreadReason,
  UrlMatcher,
  ValueTransform,
  Verdict,
  WaitedFor,
  WebError,
  WebhookInvalidDetails,
  WebhookInvalidReason,
  WebSocketClosed,
  WebSocketFrame,
} from "./generated/index.ts";
