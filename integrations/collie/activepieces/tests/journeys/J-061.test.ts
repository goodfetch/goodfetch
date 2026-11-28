// J-061, "Start a Recipe run and read its report from a workflow tool", on the
// `integration-activepieces` surface (ADRs 0027, 0063, 0070, 0095; spec #609,
// issue 1459).
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import {
  createMockActionContext,
  type Store,
  type TestOrRunHookContext,
  type TriggerHookContext,
  type TriggerStrategy,
} from "@activepieces/pieces-framework";
import { journey, taskStartUrl, test } from "@goodfetch/test-support";
import { expect } from "vitest";
import {
  createCollieClient,
  getRunProgressAction,
  getRunReportAction,
  goodfetchCollieAuth,
  notificationTrigger,
  startRecipeAction,
} from "../../src/index.ts";

const STEP_CONNECT =
  "Connect the workflow tool to Collie's Daemon HTTP listener and subscribe to run_finished notifications";
const STEP_RUN_CATALOG =
  "Start a Run, read the Proving ground catalog page, check progress through the workflow tool, and finish the Run";
const STEP_REPORT_AND_RECIPE =
  "Read the finished Run report, verify the signed webhook delivery, and call startRecipe to verify typed Error handling";
const CHECK_CATALOG = "The Run reads the Proving ground catalog product fields accurately";
const CHECK_WORKFLOW_TOOL =
  "The workflow tool reads Run progress and the finished Run report, verifies the signed webhook once, and surfaces startRecipe's typed Error with fix";

type CollieActionAuth = Parameters<typeof getRunProgressAction.run>[0]["auth"];

interface CapturedDelivery {
  readonly rawBody: string;
  readonly body: Record<string, unknown>;
  readonly headers: Record<string, string | string[] | undefined>;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function requireString(record: unknown, key: string): string {
  if (!isRecord(record) || typeof record[key] !== "string") {
    throw new TypeError(`expected string field ${key}`);
  }
  return record[key];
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

function makeAuth(baseUrl: string, token: string): CollieActionAuth {
  return {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- Activepieces AppConnectionType enum string literal.
    type: "CUSTOM_AUTH" as CollieActionAuth["type"],
    props: { baseUrl, token, protocolVersion: "0.1" },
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

async function startWebhookReceiver(): Promise<{
  readonly url: string;
  readonly nextDelivery: (timeoutMs?: number) => Promise<CapturedDelivery>;
  readonly close: () => Promise<void>;
}> {
  const queue: CapturedDelivery[] = [];
  const waiters: Array<(delivery: CapturedDelivery) => void> = [];
  const server = createServer((req: IncomingMessage, res: ServerResponse) => {
    const chunks: Buffer[] = [];
    req.on("data", (chunk: Buffer) => chunks.push(chunk));
    req.on("end", () => {
      const rawBody = Buffer.concat(chunks).toString("utf8");
      const parsed: unknown = JSON.parse(rawBody);
      const body: Record<string, unknown> = {};
      if (isRecord(parsed)) {
        for (const [k, v] of Object.entries(parsed)) {
          body[k] = v;
        }
      }
      const delivery: CapturedDelivery = {
        rawBody,
        body,
        headers: { ...req.headers },
      };
      const waiter = waiters.shift();
      if (waiter !== undefined) {
        waiter(delivery);
      } else {
        queue.push(delivery);
      }
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end('{"ok":true}');
    });
  });
  await new Promise<void>((resolveListen) => server.listen(0, "127.0.0.1", resolveListen));
  const addr = server.address();
  if (addr === null || typeof addr === "string") {
    throw new Error("failed to bind webhook receiver");
  }
  return {
    url: `http://127.0.0.1:${addr.port}/webhook`,
    nextDelivery: (timeoutMs = 15_000) => {
      const immediate = queue.shift();
      if (immediate !== undefined) {
        return Promise.resolve(immediate);
      }
      return new Promise<CapturedDelivery>((resolveDelivery, rejectDelivery) => {
        const timer = setTimeout(() => {
          rejectDelivery(new Error(`timed out after ${timeoutMs}ms waiting for Daemon webhook`));
        }, timeoutMs);
        waiters.push((delivery) => {
          clearTimeout(timer);
          resolveDelivery(delivery);
        });
      });
    },
    close: () => new Promise<void>((resolveClose) => server.close(() => resolveClose())),
  };
}

test(
  "J-061@integration-activepieces",
  { tags: ["J-061", "integration-activepieces"] },
  journey(
    async (run) => {
      const provingGround = run.provingGround;
      const daemon = run.daemon;
      if (provingGround === undefined) {
        throw new TypeError("J-061 has a Proving ground");
      }
      if (daemon?.http === undefined || daemon.http_token === undefined) {
        throw new TypeError("J-061 requires a Daemon HTTP listener and token");
      }
      const auth = makeAuth(daemon.http, daemon.http_token);
      const client = createCollieClient(auth);
      const store = createMemoryStore();
      const receiver = await startWebhookReceiver();

      let hookCtx:
        | TriggerHookContext<
            typeof goodfetchCollieAuth,
            typeof notificationTrigger.props,
            TriggerStrategy.WEBHOOK
          >
        | undefined;
      let runId = "";
      let observedRecord: Record<string, unknown> = {};
      let progressRunId = "";
      let reportJson: Record<string, unknown> = {};
      let firstFireCount = 0;
      let secondFireCount = -1;
      let recipeErrorCode = "";
      let recipeErrorFix = "";

      try {
        await run.step(STEP_CONNECT, async () => {
          hookCtx = {
            ...createMockActionContext({
              propsValue: { channel: "ap-j061-trigger", events: ["run_finished"] },
            }),
            auth,
            propsValue: { channel: "ap-j061-trigger", events: ["run_finished"] },
            store,
            webhookUrl: receiver.url,
            payload: { body: {}, headers: {}, queryParams: {} },
          };
          await notificationTrigger.onEnable(hookCtx);
        });

        await run.step(STEP_RUN_CATALOG, async () => {
          const productUrl = await taskStartUrl(provingGround, "catalog/2");
          const started = await client.call("run.start", {});
          runId = requireString(started, "run_id");

          const session = await client.call("run.new_session", { run_id: runId });
          const sessionId = requireString(session, "session_id");
          const opened = await client.call("session.new_page", { session_id: sessionId });
          const pageId = requireString(opened, "page_id");
          await client.call("page.goto", { page_id: pageId, url: productUrl });
          const read = await client.call("page.read", {
            page_id: pageId,
            fields: {
              id: { locator: { kind: "css", selector: "span.id" } },
              name: { locator: { kind: "css", selector: "h1.name" } },
              price: {
                locator: { kind: "css", selector: "span.price" },
                attribute: "data-price",
                transform: { kind: "number", locale: "en" },
              },
            },
          });
          if (isRecord(read["values"])) {
            observedRecord = read["values"];
          }

          const progress = await getRunProgressAction.run(
            makeActionCtx(getRunProgressAction, auth, { runId }),
          );
          if (isRecord(progress) && typeof progress["run_id"] === "string") {
            progressRunId = progress["run_id"];
          }

          await client.call("run.finish", { run_id: runId });
        });

        await run.step(STEP_REPORT_AND_RECIPE, async () => {
          const report = await getRunReportAction.run(
            makeActionCtx(getRunReportAction, auth, { runId }),
          );
          if (isRecord(report)) {
            reportJson = report;
          }

          const delivered = await receiver.nextDelivery();
          const runCtx: TestOrRunHookContext<
            typeof goodfetchCollieAuth,
            typeof notificationTrigger.props,
            TriggerStrategy.WEBHOOK
          > = {
            ...createMockActionContext({
              propsValue: { channel: "ap-j061-trigger", events: ["run_finished"] },
            }),
            auth,
            propsValue: { channel: "ap-j061-trigger", events: ["run_finished"] },
            store,
            webhookUrl: receiver.url,
            payload: {
              body: delivered.body,
              rawBody: delivered.rawBody,
              headers: normalizeStringHeaders(delivered.headers),
              queryParams: {},
            },
          };

          const firstFire = await notificationTrigger.run(runCtx);
          firstFireCount = firstFire.length;
          const secondFire = await notificationTrigger.run(runCtx);
          secondFireCount = secondFire.length;

          if (hookCtx !== undefined) {
            await notificationTrigger.onDisable(hookCtx);
          }

          try {
            await startRecipeAction.run(
              makeActionCtx(startRecipeAction, auth, {
                recipe: "catalog-prices",
                tags: ["surface:activepieces"],
                settings: { timeout: { navigation: 15_000 } },
              }),
            );
          } catch (error) {
            if (typeof error === "object" && error !== null) {
              const code = Reflect.get(error, "code");
              const fix = Reflect.get(error, "fix");
              if (typeof code === "string") {
                recipeErrorCode = code;
              }
              if (typeof fix === "string") {
                recipeErrorFix = fix;
              }
            }
          }
        });

        await run.expectTask(CHECK_CATALOG, { records: [observedRecord] });

        await run.check(CHECK_WORKFLOW_TOOL, () => {
          expect(progressRunId).toBe(runId);
          expect(reportJson["run_id"]).toBe(runId);
          expect(reportJson["lifecycle"]).toBe("finished");
          expect(firstFireCount).toBe(1);
          expect(secondFireCount).toBe(0);
          expect(recipeErrorCode).toBe("run_target_unbuilt");
          expect(recipeErrorFix).toMatch(/\S/);
        });
      } finally {
        await receiver.close();
      }
    },
    { daemon: true, httpListener: true, browser: true },
  ),
);
