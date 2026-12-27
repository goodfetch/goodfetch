// `@goodfetch/test-support`'s interface: the Vitest fixtures and what they
// are built on (ADR 0062).
export { hasChromeForTestingBuild, type BrowserPlatformInput } from "./browser-platform.ts";
export {
  searchCanaries,
  type Canary,
  type CanaryHit,
  type CanaryOutput,
  type Encoding,
  type Placement,
  type SecretKind,
} from "./canaries.ts";
export { ClientCaseRecord } from "./case-log.ts";
export {
  requireCostTag,
  VITEST_COST_TAGS,
  type RequiredHeavyCostTag,
  type TaggedTestTask,
  type VitestCostTag,
} from "./cost-tags.ts";
export { TestSupportError, type TestSupportErrorCode } from "./errors.ts";
export { failure, goodfetchFailure } from "./failure.ts";
export {
  capturingLogger,
  recordingLogger,
  startRecordingLogger,
  type Logged,
  type StartLogged,
} from "./recording-logger.ts";
export { test, type TestSupportFixtures } from "./fixtures.ts";
export { locales, timeZones, type TimeZoneCase } from "./locales.ts";
export {
  ProcessRecord,
  type Exit,
  type RecordedProcess,
  type SpawnOptions,
} from "./process-record.ts";
export {
  journey,
  startJourneyRun,
  type FinishedJourneyRun,
  type JourneyOptions,
  type JourneyRun,
  type JourneyRunStart,
  type TaskSubmission,
} from "./journey.ts";
export {
  attachStdioClient,
  configureJourneyProvingGroundAccess,
  readInstalledSkillsOverMcp,
  runAdapterJourney,
  runIntegrationJourney,
  startMcpHttpJourneyClient,
  startMcpStdioJourneyClient,
  type AdapterJourneyContext,
  type IntegrationJourneyContext,
  type McpJourneyClient,
  type McpJourneyOptions,
  type McpJourneySkill,
  type McpJourneyTool,
  type ScriptedAdapterToolCall,
  type ScriptedAdapterTurnResult,
} from "./journey-surfaces.ts";
export {
  journeyDocument,
  writeJourneyDocument,
  type JourneyFacts,
  type JourneyResultDocument,
} from "./journey-document.ts";
export {
  parseCaseList,
  readCaseList,
  type CaseList,
  type DeclaredCapability,
  type DeclaredCase,
} from "./case-list.ts";
export { journeyVectors, type JourneyVariant, type JourneyVector } from "./outcome-vectors.ts";
export {
  playScript,
  type Ending,
  type InMemoryTransport,
  type PlayedMessage,
  type PlayedScript,
} from "./play-script.ts";
export {
  protocolCounts,
  protocolCountsWithBytes,
  type ProtocolByteCounts,
  type ProtocolCounts,
} from "./protocol-counts.ts";
export { daemonHttpListener, daemonOf, type DaemonDescription } from "./daemon.ts";
export { startWebhookReceiver } from "./webhook-receiver.ts";
export {
  integrationContainerEngine,
  readIntegrationImages,
  runN8nWorkflow,
  startActivepieces,
  type ActivepiecesCodeStep,
  type ActivepiecesStartOptions,
  type ActivepiecesStepResult,
  type ContainerEngine,
  type IntegrationImages,
  type N8nWorkflowOptions,
  type N8nWorkflowResult,
  type PinnedImage,
  type StartedActivepieces,
} from "./integrations.ts";
export {
  REPLAY_WARC,
  productEnv,
  projectScript,
  replayWarcScript,
  scriptedEngineClientMethods,
  scriptedEngineEnv,
  scriptedEngineEnvironment,
  type Product,
} from "./product-env.ts";
export {
  startScriptedDaemon,
  withScriptedHttpEngine,
  type ScriptedDaemon,
  type ScriptedDaemonMode,
} from "./scripted-daemon.ts";
export { redact, type SnapshotValues } from "./snapshot.ts";
export {
  judgeTask,
  provingGroundObservations,
  provingGroundOf,
  provingGroundRoutes,
  provingGroundUrl,
  taskStartUrl,
  type ObservedRequest,
  type ProvingGroundObservations,
  type TaskResult,
  type ProvingGroundDescription,
  type ProvingGroundFixtures,
  type ProvingGroundRoutes,
  type ProxyCredentials,
} from "./proving-ground.ts";
export {
  startTestEnv,
  toolPath,
  type BrowserDownload,
  type Program,
  type StartedTestEnv,
  type TestEnvDescription,
  type TestEnvStart,
  type Tools,
} from "./test-env.ts";
export { unicodeRecord, type UnicodeField, type UnicodeRecord } from "./unicode.ts";
export {
  webhookSignatures,
  type SignedVector,
  type VerificationCase,
  type VerificationOutcome,
  type WebhookSignatures,
} from "./webhook-signatures.ts";
