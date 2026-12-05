// Where the main types live (ADR 0117): `@goodfetch/collie` holds `Collie`;
// the Collie client package holds `Run`, `Session`, `Page` and `Locator`;
// `@goodfetch/foxhound` holds `Foxhound`, `Crawl`, `Label`, `Dataset` and
// `CrawlContext`.
//
// `@goodfetch/foxhound/testing` (ADRs 0069 and 0105): `TestEngine` starts a
// real Foxhound engine for a test with `runHandler` for unit-testing one
// Label's handler on a saved document or Response recording; `connectOver`
// opens Foxhound's Connection over a transport the test holds, such as the
// Scripted engine's in-memory player, so a program's tests run its code with
// no engine process. Importing it reads, patches and logs nothing (ADR 0078).
export type { ConnectOverOptions } from "@goodfetch/collie-client";
export {
  fakeError,
  type FakeErrorOptions,
  type ReconciliationAnswer,
  type TestEngineOptions,
} from "@goodfetch/collie-client/testing";
export { connectOver, type FoxhoundConnectOverOptions } from "./foxhound.ts";
export type {
  AttemptEffect,
  AttemptEnd,
  AttemptEndError,
  CrawlHookStage,
  HookEnd,
  PriorEffectAnswer,
  SavedResponse,
  StagedEnqueue,
  StagedKeyValueWrite,
  StagedSeed,
} from "./generated/index.ts";
export {
  TestEngine,
  type AttemptResult,
  type FileSavedResponse,
  type HandlerInput,
  type HandlerInputBase,
  type HookInput,
  type HookResult,
  type InlineSavedResponse,
  type SavedResponseInput,
} from "./test-engine.ts";
