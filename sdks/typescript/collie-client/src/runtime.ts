// Where the main types live (ADR 0117): `@goodfetch/collie` holds `Collie`;
// the Collie client package holds `Run`, `Page`, `Session` and `Locator`;
// `@goodfetch/foxhound` holds `Foxhound`, `Crawl`, `Label`, `Dataset` and
// `CrawlContext`.
//
// `@goodfetch/collie-client/runtime`: the hand-written runtime each
// Product's package builds its Connection type on (ADR 0095). Given what
// tells the Product's package from the other's, it finds and starts the
// Product's Attached engine and opens the common Connection on it, `hello`
// naming the Product, through which the Product's package reaches its own
// operations, streams and Run type and serves the engine's requests to its
// program's handlers. It is for the Product packages, never for programs,
// which hold their Product's Connection type. Its generated members of a
// deprecated or Experimental entry warn through `markers`' functions.
export { startCallOptions } from "./client-connection.ts";
export type {
  ClientConnection,
  PreparedRecording,
  Served,
  Stream,
  WorkerTarget,
} from "./client-connection.ts";
export { isLocalValidationError, markLocalValidation } from "./goodfetch-error.ts";
export type { ErrorClasses } from "./errors.ts";
export { refuseHandlersOnEdge } from "./edge-runtime.ts";
export { editDistance } from "./edit-distance.ts";
export { timeoutOf } from "./handle.ts";
export { limitList } from "./limits.ts";
export {
  FileSaving,
  FolderSaving,
  decodeBase64Chunk,
  saveFile,
  saveFolder,
  writeFileWhole,
  type FileWriteOptions,
  type Saved,
} from "./file-saving.ts";
export type { RunCopyConnection } from "./handle.ts";
export { streamChunks } from "./run-copies.ts";
export type { Transport } from "./rpc.ts";
export { holdInRealm } from "./realm.ts";
export {
  assertJsonObject,
  assertJsonValue,
  checkJsonObject,
  nonJSON,
  type JsonCheck,
  type NonJSON,
} from "./json.ts";
export { parse, type SchemaIssue, wireSchema } from "./schema.ts";
export { thrownException, thrownStack } from "./thrown.ts";
export { alsoInNamespace } from "./raw-call.ts";
export { invokeAsModel, openModelCrawlRun, registerModelCrawlRunOpener } from "./connection.ts";
export { type EntryMarkers, warnDeprecated, warnEntry, warnExperimental } from "./markers.ts";
export { attemptStoreOf, ensureRunOpen, pageOf, responseOf, type RunHost } from "./run.ts";
export { ensureRunViewOpen } from "./run-view.ts";
export { FOLLOWED_VALUE, paged } from "./followed.ts";
export { resumable } from "./resumed-stream.ts";
export { Sequence, type SequenceOptions } from "./sequence.ts";
export {
  type DeprecatedSettings,
  onWire,
  type SettingsOnWire,
  type Spelling,
  warnDeprecatedOnWire,
} from "./settings.ts";
export { linkPatternOnWire, translateRegExp, type WireLinkPattern } from "./url-pattern.ts";
export { idOfLocator } from "./generated/handles.ts";
export { settingsOnWire } from "./generated/settings.ts";
export { collieOperationClasses, collieOperationNames } from "./generated/operations.ts";
export { SDK_HANDLER_SPECS, type SdkHandlerSpec } from "./generated/plugins.ts";
export { collieWire, type CollieWireType } from "./generated/wire.ts";
export {
  fromWire,
  toWire,
  type Wire,
  type WireField,
  type WirePath,
  type WireTypes,
  type WireUnion,
} from "./wire.ts";
export { runProductBin } from "./product-bin.ts";
export {
  locateEngine,
  openEngine,
  openOver,
  openWorkerConnection,
  type EngineLocation,
  type ProductPackage,
} from "./product-connection.ts";
export {
  COLLIE_ENGINE_PATH_VARIABLE,
  COLLIE_EXECUTABLE,
  PRODUCT_VERSION,
} from "./generated/connection.ts";
export {
  checkStandardWebhookSignature,
  verifyStandardWebhookSignature,
  type StandardWebhookCheckResult,
  type StandardWebhookFailureReason,
  type VerifyStandardWebhookSignatureOptions,
} from "./webhook.ts";
export { engineEnvironment, isolated, startProductTestEngine } from "./test-engine.ts";
export {
  BaseSelection,
  classifyStartError,
  cloneCredentials,
  cloneEffectApprovals,
  dispatchSelectionEntry,
  invalidSelectionParams,
  runSelectionWithConcurrency,
  verifyReviewHeader,
  type IsolatedSelectionFields,
  type StartEntryOutcome,
  type StartFailureClassification,
} from "./selection.ts";
