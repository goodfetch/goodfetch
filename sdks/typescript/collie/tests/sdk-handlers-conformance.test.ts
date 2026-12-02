// SDK handlers Client conformance case (ADRs 0033, 0081, 0102, 0104 and 0109;
// issues 3400 and 3401): played against the Scripted engine attached and as a
// Daemon. Verifies generated `connect()` options in `hello`, refusal of
// ambiguous handlers (`setting_invalid`), `detach_unsupported` on a Run using a
// registered SDK handler, resume refusal when a handler is missing, dispatch
// across Plugin kinds on the program's event loop, `GoodfetchError`
// preservation, and `<kind>_handler_failed` wrapping.
import { join } from "node:path";
import {
  Collie,
  DetachUnsupportedError,
  type ExtractHandler,
  type GoodfetchError,
  type NotificationHandler,
  type ProxyHandler,
  SettingInvalidError,
  ValueInvalidError,
} from "@goodfetch/collie";
import {
  type ClientCaseRecord,
  failure,
  goodfetchFailure,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const COVERS_TAGS = ["story:11-57", "story:11-131"] as const;

const dummyExtractor: ExtractHandler = () => ({
  title: "",
  text: "",
  markdown: "",
  metadata: {},
});

const proxyProvider: ProxyHandler = (request) => {
  expect(request.sessionId).toBe("sess-1");
  expect(request.domain).toBe("example.test");
  return {
    server: "http://proxy.test:8080",
    username: "u1",
    password: "p1",
  };
};

interface Played {
  readonly refusedConnect: GoodfetchError;
  readonly detachedErr: GoodfetchError;
  readonly resumeErr: GoodfetchError;
  readonly delivered: readonly string[];
  readonly handledUrls: readonly string[];
  readonly warned: readonly string[];
}

async function play(
  openRefused: (
    extractors: Record<string, ExtractHandler>,
    logger: ReturnType<typeof recordingLogger>["logger"],
  ) => Promise<Collie>,
  openMain: (
    handlers: {
      extractors: Record<string, ExtractHandler>;
      proxyProviders: Record<string, ProxyHandler>;
      notificationChannels: Record<string, NotificationHandler>;
    },
    logger: ReturnType<typeof recordingLogger>["logger"],
  ) => Promise<Collie>,
): Promise<Played> {
  const { logger, warned } = recordingLogger();
  const refusedConnect = await goodfetchFailure(
    openRefused({ alpha: dummyExtractor, beta: dummyExtractor }, logger),
  );

  const handledUrls: string[] = [];
  const delivered: string[] = [];
  const prefix = "handled:";

  const extractor: ExtractHandler = (params) => {
    handledUrls.push(params.url);
    if (params.url.includes("gf-err")) {
      throw new ValueInvalidError("bad html", { details: { value: "html" } });
    }
    if (params.url.includes("boom")) {
      const err = new RangeError("extractor exploded");
      err.stack = "RangeError: extractor exploded\n    at extractor (handler.ts:1:1)";
      throw err;
    }
    return {
      title: "SDK",
      text: `${prefix}${params.html}`,
      markdown: `# ${params.html}`,
      metadata: { source: "sdk" },
    };
  };

  const notificationChannel: NotificationHandler = (request) => {
    delivered.push(`${request.eventId}:${request.text}`);
  };

  const collie = await openMain(
    {
      extractors: { custom: extractor },
      proxyProviders: { corp: proxyProvider },
      notificationChannels: { ops: notificationChannel },
    },
    logger,
  );

  const detachedErr = await goodfetchFailure(collie.startRecipe("demo", { detached: true }));
  const resumeErr = await goodfetchFailure(collie.start({ runId: "resume-missing-handler" }));
  const run = await collie.start();
  await collie.explainSettings();
  await run.finish();
  await collie.close();

  return {
    refusedConnect,
    detachedErr,
    resumeErr,
    delivered,
    handledUrls,
    warned,
  };
}

async function checkPlayed(clientCase: ClientCaseRecord, answered: Played): Promise<void> {
  await clientCase.check(
    "connect() refuses ambiguous SDK handlers with setting_invalid naming content.extractor",
    () => {
      expect(answered.refusedConnect).toBeInstanceOf(SettingInvalidError);
      expect(answered.refusedConnect.code).toBe("setting_invalid");
      expect(answered.refusedConnect.details).toMatchObject({ key: "content.extractor" });
    },
  );
  await clientCase.check(
    "detached start on a Run using a registered SDK handler fails with detach_unsupported naming content.extractor",
    () => {
      expect(answered.detachedErr).toBeInstanceOf(DetachUnsupportedError);
      expect(answered.detachedErr.code).toBe("detach_unsupported");
      expect(answered.detachedErr.details).toMatchObject({ key: "content.extractor" });
      expect(answered.detachedErr.fix).toContain("content.extractor");
    },
  );
  await clientCase.check(
    "resuming a Run whose SDK handler is no longer registered fails with setting_invalid before work",
    () => {
      expect(answered.resumeErr).toBeInstanceOf(SettingInvalidError);
      expect(answered.resumeErr.code).toBe("setting_invalid");
    },
  );
  await clientCase.check(
    "handlers run on the program's event loop across kinds, preserve GoodfetchError, and wrap other exceptions",
    () => {
      expect(answered.handledUrls).toEqual([
        "https://example.test/ok",
        "https://example.test/gf-err",
        "https://example.test/boom",
      ]);
      expect(answered.delivered).toEqual(["evt-1:Run failed"]);
      expect(answered.warned).toEqual([]);
    },
  );
}

describe("SDK handlers conformance on the Scripted engine", { tags: ["hermetic"] }, () => {
  test(
    "registers handlers, refuses ambiguous connect and detached start, dispatches kinds on the event loop, and maps errors (attached)",
    {
      tags: [
        "client_case/sdk-handlers-registration-dispatch-and-detach",
        "attached",
        ...COVERS_TAGS,
      ],
    },
    async ({ testEnv, clientCase }) => {
      const refusedEnv = scriptedEngineEnv(
        testEnv,
        "collie",
        "run/sdk-handlers-hello-refused.json",
        join(testEnv.folder, "refused"),
      );
      const mainEnv = scriptedEngineEnv(
        testEnv,
        "collie",
        "run/sdk-handlers.json",
        join(testEnv.folder, "main"),
      );
      const answered = await play(
        (extractors, logger) =>
          // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
          Collie.connect({ env: refusedEnv, extractors, logger }),
        (handlers, logger) =>
          // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
          Collie.connect({ env: mainEnv, ...handlers, logger }),
      );

      await checkPlayed(clientCase, answered);
    },
  );

  test(
    "registers handlers, refuses ambiguous connect and detached start, dispatches kinds on the event loop, and maps errors (daemon)",
    {
      tags: ["client_case/sdk-handlers-registration-dispatch-and-detach", "daemon", ...COVERS_TAGS],
    },
    async ({ testEnv, processes, clientCase }) => {
      const answered = await play(
        async (extractors, logger) => {
          const refusedDaemon = await startScriptedDaemon(
            testEnv,
            processes,
            "run/sdk-handlers-hello-refused-from-a-daemon.json",
            "socket",
          );
          try {
            // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
            return await Collie.connect({ env: testEnv.env, engine: "daemon", extractors, logger });
          } finally {
            await refusedDaemon.exit;
          }
        },
        async (handlers, logger) => {
          await startScriptedDaemon(
            testEnv,
            processes,
            "run/sdk-handlers-from-a-daemon.json",
            "socket",
          );
          // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
          return Collie.connect({ env: testEnv.env, engine: "daemon", ...handlers, logger });
        },
      );

      await checkPlayed(clientCase, answered);
    },
  );
});

describe("detached on the Collie engine of the same commit", { tags: ["hermetic"] }, () => {
  test.override("withDaemon", true);

  test(
    "refuses detached on an Attached engine with detach_unsupported naming engine: daemon",
    { tags: ["story:11-131"] },
    async ({ env }) => {
      // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
      await using attached = await Collie.connect({ env, engine: "attached" });
      const replay = { kind: "plan_replay", plan: "plans/checkout.json" } as const;
      const detachedRecipe = await goodfetchFailure(
        attached.startRecipe("shop-prices", { detached: true }),
      );
      const detachedCatalog = await goodfetchFailure(
        attached.startCatalogRun(replay, { detached: true }),
      );
      for (const err of [detachedRecipe, detachedCatalog]) {
        expect(err).toBeInstanceOf(DetachUnsupportedError);
        expect(err).toMatchObject({
          code: "detach_unsupported",
          details: { key: "engine" },
        });
        expect(err.fix).toContain("engine: daemon");
      }
    },
  );

  test(
    "refuses detached on a Daemon Run using a registered SDK handler with detach_unsupported naming content.extractor",
    { tags: ["story:11-131"] },
    async ({ env }) => {
      // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
      await using withHandler = await Collie.connect({
        env,
        engine: "daemon",
        extractors: { custom: dummyExtractor },
      });
      const detachedWithHandler = await goodfetchFailure(
        withHandler.startRecipe("shop-prices", { detached: true }),
      );
      const detachedOverridden = await failure(
        withHandler.startRecipe("shop-prices", {
          detached: true,
          settings: { content: { extractor: "dom_smoothie" } },
        }),
      );
      expect(detachedWithHandler).toBeInstanceOf(DetachUnsupportedError);
      expect(detachedWithHandler).toMatchObject({
        code: "detach_unsupported",
        details: { key: "content.extractor" },
      });
      expect(detachedWithHandler.fix).toContain("content.extractor");
      expect(detachedOverridden).toMatchObject({ code: "run_target_unbuilt" });
    },
  );
});
