// Collie Activepieces Integration (ADR 0070). Only the pinned image needs a container.
import { execFileSync } from "node:child_process";
import { chmodSync, mkdirSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  createMockActionContext,
  Piece,
  type Store,
  type TestOrRunHookContext,
  type TriggerHookContext,
  type TriggerStrategy,
} from "@activepieces/pieces-framework";
import {
  daemonHttpListener,
  integrationContainerEngine,
  startActivepieces,
  startWebhookReceiver,
  test,
  withScriptedHttpEngine,
} from "@goodfetch/test-support";
import { beforeAll, describe, expect } from "vitest";
import type {
  getRunProgressAction,
  goodfetchCollieAuth,
  notificationTrigger,
} from "../src/index.ts";

const PACKAGE_ROOT = resolve(fileURLToPath(new URL("..", import.meta.url)));
const DIST_ENTRY = join(PACKAGE_ROOT, "dist", "index.js");

type CollieActionAuth = Parameters<typeof getRunProgressAction.run>[0]["auth"];

function expectRecord(value: unknown, label: string): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new TypeError(`expected object for ${label}`);
  }
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(value)) {
    out[k] = v;
  }
  return out;
}

function normalizeStringHeaders(
  headers: Record<string, string | string[] | undefined>,
): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(headers)) {
    if (typeof v === "string") {
      out[k] = v;
    } else if (Array.isArray(v) && v.length > 0 && v[0] !== undefined) {
      out[k] = v[0];
    }
  }
  return out;
}

function makeAuth(baseUrl: string, token: string, protocolVersion = "0.1"): CollieActionAuth {
  return {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- Activepieces AppConnectionType enum string literal.
    type: "CUSTOM_AUTH" as CollieActionAuth["type"],
    props: { baseUrl, token, protocolVersion },
  };
}

function makeActionCtx<T extends { readonly run: (ctx: never) => unknown }>(
  _action: T,
  auth: CollieActionAuth,
  propsValue: Record<string, unknown>,
): Parameters<T["run"]>[0] {
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- Activepieces createMockActionContext widens propsValue to InputPropertyMap.
  return {
    ...createMockActionContext({ propsValue }),
    auth,
    propsValue,
  } as unknown as Parameters<T["run"]>[0];
}

function createMemoryStore(): Store {
  const map = new Map<string, unknown>();
  return {
    async put<T>(key: string, value: T): Promise<T> {
      map.set(key, value);
      return value;
    },
    async get<T>(key: string): Promise<T | null> {
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- in-memory test Store generic lookup.
      return map.has(key) ? (map.get(key) as T) : null;
    },
    async delete(key: string): Promise<void> {
      map.delete(key);
    },
  };
}

async function expectActivepiecesError(
  promise: Promise<unknown>,
): Promise<{ readonly code: string; readonly group: string; readonly fix: string }> {
  let caught: unknown;
  try {
    await promise;
  } catch (error) {
    caught = error;
  }
  const code =
    typeof caught === "object" && caught !== null ? Reflect.get(caught, "code") : undefined;
  const group =
    typeof caught === "object" && caught !== null ? Reflect.get(caught, "group") : undefined;
  const fix =
    typeof caught === "object" && caught !== null ? Reflect.get(caught, "fix") : undefined;
  if (typeof code !== "string" || typeof group !== "string" || typeof fix !== "string") {
    throw new Error(`expected ActivepiecesCollieError, got ${String(caught)}`);
  }
  expect(code.length).toBeGreaterThan(0);
  expect(fix.length).toBeGreaterThan(0);
  return { code, group, fix };
}

describe.skipIf(process.platform !== "linux")("goodfetch-collie Activepieces piece", () => {
  let compiled: typeof import("../src/index.ts");
  beforeAll(async () => {
    execFileSync("pnpm", ["run", "build"], { cwd: PACKAGE_ROOT, stdio: "pipe" });
    compiled = await import(pathToFileURL(DIST_ENTRY).href);
  }, 60_000);

  test(
    "maps a Scripted HTTP recipe failure to model_unavailable",
    { tags: ["hermetic", "integration:activepieces/start-recipe"] },
    async ({ testEnv, processes }) => {
      await withScriptedHttpEngine(
        testEnv,
        processes,
        "integrations/model-unavailable.json",
        "ap-scripted-token",
        async (scripted) => {
          const scriptedErr = await expectActivepiecesError(
            compiled.startRecipeAction.run(
              makeActionCtx(
                compiled.startRecipeAction,
                makeAuth(scripted.baseUrl, scripted.token),
                { recipe: "scripted-model-err" },
              ),
            ),
          );
          expect(scriptedErr.code).toBe("model_unavailable");
          expect(scriptedErr.group).toBe("unavailable");
        },
      );
    },
  );

  describe("Collie Daemon", () => {
    test.override({ withDaemon: true, withHttpListener: true });

    test(
      "reports Run progress and surfaces recipe errors",
      {
        tags: [
          "hermetic",
          "story:11-252",
          "integration:activepieces/start-recipe",
          "integration:activepieces/get-run-report",
          "integration:activepieces/get-run-progress",
          "integration:activepieces/start-catalog-run",
        ],
      },
      async ({ daemon }) => {
        const { baseUrl: daemonHttp, token: httpToken } = daemonHttpListener(daemon);
        expect(compiled.goodfetchColliePiece).toBeInstanceOf(Piece);
        const compiledActions = compiled.goodfetchColliePiece.actions();
        const compiledTriggers = compiled.goodfetchColliePiece.triggers();
        expect(Object.keys(compiledActions)).toEqual([
          "start-recipe",
          "start-catalog-run",
          "get-run-report",
          "get-run-progress",
        ]);
        expect(Object.keys(compiledTriggers)).toEqual(["notification"]);

        const auth = makeAuth(daemonHttp, httpToken);
        const rawClient = compiled.createCollieClient(auth);
        const started = await rawClient.call("run.start", {});
        const runId = started["run_id"];
        if (typeof runId !== "string" || runId.length === 0) {
          throw new Error(`expected run_id from run.start, got ${JSON.stringify(started)}`);
        }

        const progress = expectRecord(
          await compiled.getRunProgressAction.run(
            makeActionCtx(compiled.getRunProgressAction, auth, { runId }),
          ),
          "get-run-progress output",
        );
        expect(progress["run_id"]).toBe(runId);

        await rawClient.call("run.finish", { run_id: runId });
        const report = expectRecord(
          await compiled.getRunReportAction.run(
            makeActionCtx(compiled.getRunReportAction, auth, { runId }),
          ),
          "get-run-report output",
        );
        expect(report["run_id"]).toBe(runId);

        // `start-recipe` with tags & settings parses cleanly into `RecipeStartParams` (`run_target_unbuilt`, never `invalid_params`).
        const recipeErr = await expectActivepiecesError(
          compiled.startRecipeAction.run(
            makeActionCtx(compiled.startRecipeAction, auth, {
              recipe: "nonexistent-recipe",
              tags: ["surface:activepieces"],
              settings: { timeout: { navigation: 15_000 } },
            }),
          ),
        );
        expect(recipeErr.code).toBe("run_target_unbuilt");
        expect(recipeErr.group).toBe("unavailable");

        const catalogErr = await expectActivepiecesError(
          compiled.startCatalogRunAction.run(
            makeActionCtx(compiled.startCatalogRunAction, auth, {
              target: { kind: "nonexistent_target" },
            }),
          ),
        );
        expect(["program", "unavailable", "refused"]).toContain(catalogErr.group);

        const tokenErr = await expectActivepiecesError(
          compiled.getRunProgressAction.run(
            makeActionCtx(compiled.getRunProgressAction, makeAuth(daemonHttp, "wrong-token-0000"), {
              runId,
            }),
          ),
        );
        expect(tokenErr.group).toBe("refused");

        const versionErr = await expectActivepiecesError(
          compiled.getRunProgressAction.run(
            makeActionCtx(compiled.getRunProgressAction, makeAuth(daemonHttp, httpToken, "99.0"), {
              runId,
            }),
          ),
        );
        expect(versionErr.code).toBe("protocol_version_unsupported");
      },
    );

    test(
      "fires the notification trigger once when a Run finishes",
      { tags: ["hermetic", "integration:activepieces/notification"] },
      async ({ daemon }) => {
        const { baseUrl: daemonHttp, token: httpToken } = daemonHttpListener(daemon);
        const auth = makeAuth(daemonHttp, httpToken);
        const rawClient = compiled.createCollieClient(auth);
        const receiver = await startWebhookReceiver();
        const store = createMemoryStore();
        try {
          const hookCtx: TriggerHookContext<
            typeof goodfetchCollieAuth,
            typeof notificationTrigger.props,
            TriggerStrategy.WEBHOOK
          > = {
            ...createMockActionContext({
              propsValue: { channel: "ap-real-daemon-trigger", events: ["run_finished"] },
            }),
            auth,
            propsValue: { channel: "ap-real-daemon-trigger", events: ["run_finished"] },
            store,
            webhookUrl: receiver.url,
            payload: { body: {}, headers: {}, queryParams: {} },
          };
          await compiled.notificationTrigger.onEnable(hookCtx);
          const storedSecret = await store.get<string>("goodfetch_collie_secret");
          expect(typeof storedSecret).toBe("string");
          expect(storedSecret?.startsWith("whsec_")).toBe(true);

          // Start and finish a real Run so the Daemon's `SubscriptionRunEndObserver`
          // delivers a real Standard Webhooks HMAC-signed POST to `receiver.url`.
          const notifiedRun = await rawClient.call("run.start", {});
          const notifiedRunId = String(notifiedRun["run_id"]);
          await rawClient.call("run.finish", { run_id: notifiedRunId });

          const delivered = await receiver.firstDelivery();
          expect(delivered.body["type"]).toBe("notification.run_finished");
          expect(
            typeof delivered.headers["webhook-signature"] === "string" &&
              delivered.headers["webhook-signature"].startsWith("v1,"),
          ).toBe(true);

          const runCtx: TestOrRunHookContext<
            typeof goodfetchCollieAuth,
            typeof notificationTrigger.props,
            TriggerStrategy.WEBHOOK
          > = {
            ...createMockActionContext({
              propsValue: { channel: "ap-real-daemon-trigger", events: ["run_finished"] },
            }),
            auth,
            propsValue: { channel: "ap-real-daemon-trigger", events: ["run_finished"] },
            store,
            webhookUrl: receiver.url,
            payload: {
              body: delivered.body,
              rawBody: delivered.rawBody,
              headers: normalizeStringHeaders(delivered.headers),
              queryParams: {},
            },
          };

          const firstFire = await compiled.notificationTrigger.run(runCtx);
          expect(firstFire.length).toBe(1);
          const secondFire = await compiled.notificationTrigger.run(runCtx);
          expect(secondFire).toEqual([]);

          await compiled.notificationTrigger.onDisable(hookCtx);
        } finally {
          await receiver.close();
        }
      },
    );

    test(
      "runs the compiled piece in the pinned Activepieces image",
      {
        tags: [
          "container",
          "story:11-252",
          "integration:activepieces/start-recipe",
          "integration:activepieces/get-run-report",
          "integration:activepieces/get-run-progress",
        ],
      },
      async ({ daemon, testEnv, skip }) => {
        const engine = integrationContainerEngine(skip);

        const { baseUrl: daemonHttp, token: httpToken } = daemonHttpListener(daemon);
        const auth = makeAuth(daemonHttp, httpToken);
        const rawClient = compiled.createCollieClient(auth);
        const started = await rawClient.call("run.start", {});
        const runId = started["run_id"];
        if (typeof runId !== "string" || runId.length === 0) {
          throw new Error(`expected run_id from run.start, got ${JSON.stringify(started)}`);
        }
        await rawClient.call("run.finish", { run_id: runId });

        const bundleDir = join(testEnv.folder, "goodfetch-piece-bundle");
        const viteConfigPath = join(testEnv.folder, "bundle-piece.vite.config.mjs");
        mkdirSync(bundleDir, { recursive: true, mode: 0o755 });
        chmodSync(bundleDir, 0o755);
        writeFileSync(
          viteConfigPath,
          `export default {
  logLevel: "error",
  build: {
    outDir: ${JSON.stringify(bundleDir)},
    ssr: ${JSON.stringify(DIST_ENTRY)},
    minify: false,
    rollupOptions: {
      external: [/^node:/],
      output: { format: "es", entryFileNames: "goodfetch-collie.mjs" },
    },
  },
  ssr: { noExternal: true },
};
`,
          "utf8",
        );
        execFileSync("pnpm", ["exec", "vite", "build", "--config", viteConfigPath], {
          cwd: PACKAGE_ROOT,
          stdio: "pipe",
          timeout: 60_000,
        });
        chmodSync(join(bundleDir, "goodfetch-collie.mjs"), 0o644);

        const ap = await startActivepieces({
          engine,
          daemonHttp,
          readOnlyMounts: [{ hostPath: bundleDir, containerPath: "/tmp/goodfetch-piece" }],
        });
        try {
          const pieceRunnerCode = [
            "import { goodfetchColliePiece, getRunProgressAction, getRunReportAction, startRecipeAction } from '/tmp/goodfetch-piece/goodfetch-collie.mjs';",
            "export const code = async (inputs) => {",
            "  const auth = { type: 'CUSTOM_AUTH', props: { baseUrl: inputs.url, token: inputs.token, protocolVersion: '0.1' } };",
            "  const mk = (propsValue) => ({ auth, propsValue });",
            "  const progress = await getRunProgressAction.run(mk({ runId: inputs.runId }));",
            "  const report = await getRunReportAction.run(mk({ runId: inputs.runId }));",
            "  let recipeErrorCode = null;",
            "  try { await startRecipeAction.run(mk({ recipe: 'nonexistent-recipe', tags: ['surface:activepieces'], settings: { timeout: { navigation: 15000 } } })); } catch (e) { recipeErrorCode = e.code ?? null; }",
            "  return { actions: Object.keys(goodfetchColliePiece.actions()), progressRunId: progress.run_id, reportRunId: report.run_id, recipeErrorCode };",
            "};",
          ].join("\n");
          const result = await ap.runCodeStep({
            code: pieceRunnerCode,
            input: { url: daemonHttp, token: httpToken, runId },
          });
          expect(result.status).toBe("SUCCEEDED");
          expect(result.output).toMatchObject({
            progressRunId: runId,
            reportRunId: runId,
            recipeErrorCode: "run_target_unbuilt",
          });
        } finally {
          await ap.stop();
        }
      },
    );
  });
});
