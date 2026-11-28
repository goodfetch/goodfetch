// J-061, "Start a Recipe run and read its report from a workflow tool", on the
// `integration-n8n` surface (ADRs 0027, 0063, 0070, 0095; spec #609, issue 1459).
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import {
  GoodfetchCollie,
  GoodfetchCollieTrigger,
  readCollieErrorMetadata,
} from "@goodfetch/n8n-nodes-collie";
import { journey, taskStartUrl, test } from "@goodfetch/test-support";
import {
  NodeOperationError,
  type IDataObject,
  type IExecuteFunctions,
  type IHookFunctions,
  type IHttpRequestOptions,
  type INode,
  type IWebhookFunctions,
} from "n8n-workflow";
import { expect } from "vitest";

const STEP_CONNECT =
  "Connect the workflow tool to Collie's Daemon HTTP listener and subscribe to run_finished notifications";
const STEP_RUN_CATALOG =
  "Start a Run, read the Proving ground catalog page, check progress through the workflow tool, and finish the Run";
const STEP_REPORT_AND_RECIPE =
  "Read the finished Run report, verify the signed webhook delivery, and call startRecipe to verify typed Error handling";
const CHECK_CATALOG = "The Run reads the Proving ground catalog product fields accurately";
const CHECK_WORKFLOW_TOOL =
  "The workflow tool reads Run progress and the finished Run report, verifies the signed webhook once, and surfaces startRecipe's typed Error with fix";

const TEST_NODE: INode = {
  id: "collie-j061-1",
  name: "Goodfetch Collie",
  type: "CUSTOM.goodfetchCollie",
  typeVersion: 1,
  position: [0, 0],
  parameters: {},
};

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

async function fetchHelper(req: IHttpRequestOptions): Promise<unknown> {
  const headers: Record<string, string> = {};
  if (req.headers !== undefined) {
    for (const [k, v] of Object.entries(req.headers)) {
      if (typeof v === "string") {
        headers[k] = v;
      }
    }
  }
  const res = await fetch(req.url, {
    method: req.method ?? "POST",
    headers,
    body: JSON.stringify(req.body),
  });
  const text = await res.text();
  let body: unknown = text;
  try {
    body = JSON.parse(text);
  } catch {
    // Keep plain text when response is not JSON.
  }
  return { statusCode: res.status, body };
}

function makeExecuteCtx(
  credentials: IDataObject,
  params: Record<string, unknown>,
): IExecuteFunctions {
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IExecuteFunctions test harness.
  return {
    getInputData: () => [{ json: {} }],
    getNodeParameter: (name: string, _idx: number, fallback?: unknown) =>
      name in params ? params[name] : fallback,
    getCredentials: async () => credentials,
    getNode: () => TEST_NODE,
    continueOnFail: () => false,
    helpers: { httpRequest: fetchHelper },
  } as unknown as IExecuteFunctions;
}

async function callDaemonJsonRpc(
  baseUrl: string,
  token: string,
  method: string,
  params: Record<string, unknown>,
): Promise<Record<string, unknown>> {
  const response = await fetch(`${baseUrl}/v1/rpc`, {
    method: "POST",
    headers: {
      Authorization: `Bearer ${token}`,
      "Content-Type": "application/json",
      "Goodfetch-Protocol": "0.1",
      "Goodfetch-Product": "collie",
      "Goodfetch-Form": "catalog",
    },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
  });
  const body: unknown = await response.json();
  if (!response.ok || !isRecord(body) || !isRecord(body["result"])) {
    throw new Error(`Daemon RPC ${method} failed (${response.status}): ${JSON.stringify(body)}`);
  }
  return body["result"];
}

test(
  "J-061@integration-n8n",
  { tags: ["J-061", "integration-n8n"] },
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
      const daemonHttp = daemon.http;
      const httpToken = daemon.http_token;
      const creds: IDataObject = {
        baseUrl: daemonHttp,
        token: httpToken,
        protocolVersion: "0.1",
      };
      const actionNode = new GoodfetchCollie();
      const trigger = new GoodfetchCollieTrigger();
      const staticData: IDataObject = {};
      const receiver = await startWebhookReceiver();

      let hookCtx: IHookFunctions | undefined;
      let runId = "";
      let observedRecord: Record<string, unknown> = {};
      let progressRunId = "";
      let reportJson: Record<string, unknown> = {};
      let firstFireCount = 0;
      let secondFireUndefined = false;
      let recipeError: unknown;

      try {
        await run.step(STEP_CONNECT, async () => {
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IHookFunctions test harness.
          hookCtx = {
            getNodeWebhookUrl: () => receiver.url,
            getNodeParameter: (name: string, fallbackValue?: unknown) =>
              name === "channel"
                ? "n8n-j061-trigger"
                : name === "events"
                  ? ["run_finished"]
                  : fallbackValue,
            getCredentials: async () => creds,
            getWorkflowStaticData: () => staticData,
            getNode: () => TEST_NODE,
            helpers: { httpRequest: fetchHelper },
          } as unknown as IHookFunctions;

          const created = await trigger.webhookMethods.default.create.call(hookCtx);
          if (!created) {
            throw new Error("expected n8n trigger webhook subscription to succeed");
          }
        });

        await run.step(STEP_RUN_CATALOG, async () => {
          const productUrl = await taskStartUrl(provingGround, "catalog/2");
          const started = await callDaemonJsonRpc(daemonHttp, httpToken, "run.start", {});
          runId = requireString(started, "run_id");

          const session = await callDaemonJsonRpc(daemonHttp, httpToken, "run.new_session", {
            run_id: runId,
          });
          const sessionId = requireString(session, "session_id");
          const opened = await callDaemonJsonRpc(daemonHttp, httpToken, "session.new_page", {
            session_id: sessionId,
          });
          const pageId = requireString(opened, "page_id");
          await callDaemonJsonRpc(daemonHttp, httpToken, "page.goto", {
            page_id: pageId,
            url: productUrl,
          });
          const read = await callDaemonJsonRpc(daemonHttp, httpToken, "page.read", {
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

          const progressOut = await actionNode.execute.call(
            makeExecuteCtx(creds, { operation: "getRunProgress", runId }),
          );
          const progressJson = progressOut[0]?.[0]?.json;
          progressRunId =
            typeof progressJson?.["run_id"] === "string" ? progressJson["run_id"] : "";

          await callDaemonJsonRpc(daemonHttp, httpToken, "run.finish", { run_id: runId });
        });

        await run.step(STEP_REPORT_AND_RECIPE, async () => {
          const reportOut = await actionNode.execute.call(
            makeExecuteCtx(creds, { operation: "getRunReport", runId }),
          );
          const json = reportOut[0]?.[0]?.json;
          if (isRecord(json)) {
            reportJson = json;
          }

          const delivered = await receiver.nextDelivery();
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IWebhookFunctions test harness.
          const webhookCtx = {
            getRequestObject: () => ({
              rawBody: delivered.rawBody,
              body: delivered.body,
              headers: delivered.headers,
            }),
            getBodyData: () => delivered.body,
            getHeaderData: () => delivered.headers,
            getNodeParameter: (name: string, fallbackValue?: unknown) =>
              name === "events" ? ["run_finished"] : fallbackValue,
            getWorkflowStaticData: () => staticData,
            getNode: () => TEST_NODE,
            helpers: {
              httpRequest: async () => ({}),
              returnJsonArray: (items: IDataObject[]) => items.map((item) => ({ json: item })),
            },
          } as unknown as IWebhookFunctions;

          const firstFire = await trigger.webhook.call(webhookCtx);
          firstFireCount = firstFire.workflowData?.[0]?.length ?? 0;
          const secondFire = await trigger.webhook.call(webhookCtx);
          secondFireUndefined = secondFire.workflowData === undefined;

          if (hookCtx !== undefined) {
            await trigger.webhookMethods.default.delete.call(hookCtx);
          }

          try {
            await actionNode.execute.call(
              makeExecuteCtx(creds, {
                operation: "startRecipe",
                recipe: "catalog-prices",
                additionalFields: {
                  tags: '["surface:n8n"]',
                  settings: '{"timeout":{"navigation":15000}}',
                },
              }),
            );
          } catch (error) {
            recipeError = error;
          }
        });

        await run.expectTask(CHECK_CATALOG, { records: [observedRecord] });

        await run.check(CHECK_WORKFLOW_TOOL, () => {
          expect(progressRunId).toBe(runId);
          expect(reportJson["run_id"]).toBe(runId);
          expect(reportJson["lifecycle"]).toBe("finished");
          expect(firstFireCount).toBe(1);
          expect(secondFireUndefined).toBe(true);
          expect(recipeError).toBeInstanceOf(NodeOperationError);
          const meta = readCollieErrorMetadata(recipeError);
          expect(meta?.code).toBe("run_target_unbuilt");
          expect(meta?.fix).toMatch(/\S/);
        });
      } finally {
        await receiver.close();
      }
    },
    { daemon: true, httpListener: true, browser: true },
  ),
);
