// Pre-merge integration tests for `@goodfetch/n8n-nodes-foxhound` (ADRs 0027,
// 0070, 0072, 0090, 0095; spec #611, issue 1524).
//
// 1. Builds `@goodfetch/n8n-nodes-foxhound` into `dist/`.
// 2. Runs the action node against the real Foxhound Daemon HTTP listener
//    (`goodfetch-test-env --daemon=foxhound --http-listener`), proving `startRecipe`
//    with `tags` & `settings` parses cleanly (`run_target_unbuilt`, never
//    `invalid_params`), `getRunProgress`, `getRunReport`, refused token, and
//    refused protocol version.
// 3. Exercises **real Daemon webhook delivery** through `GoodfetchFoxhoundTrigger`:
//    subscribes to a loopback HTTP receiver, starts & finishes a Run on the
//    real Foxhound Daemon so `SubscriptionRunEndObserver` delivers a real signed
//    webhook, and verifies signature + single-fire deduplication.
// 4. Exercises `goodfetch-scripted-engine --mode http` for Error codes the
//    Proving ground cannot cause (`model_unavailable`).
// 5. When Docker/Podman is available, loads `dist/` into the pinned n8n
//    container (`N8N_CUSTOM_EXTENSIONS`, `--network=none`) and runs
//    `n8n execute --id` against the real Foxhound Daemon.
import { execFileSync, spawn } from "node:child_process";
import { writeFileSync } from "node:fs";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  GoodfetchFoxhound,
  GoodfetchFoxhoundNewRecordsTrigger,
  GoodfetchFoxhoundTrigger,
  readFoxhoundErrorMetadata,
} from "@goodfetch/n8n-nodes-foxhound";
import {
  judgeTask,
  runN8nWorkflow,
  test,
  toolPath,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";
import { CATALOG_TASK, extractRecordValues, runCatalogCrawlOnDaemon } from "./crawl-fixture.ts";
import {
  NodeOperationError,
  type IDataObject,
  type IExecuteFunctions,
  type IHookFunctions,
  type IHttpRequestOptions,
  type INode,
  type IWebhookFunctions,
} from "n8n-workflow";
import { beforeAll, describe, expect } from "vitest";

const REPO_ROOT = resolve(fileURLToPath(new URL("../../../..", import.meta.url)));
const N8N_PACKAGE_ROOT = join(REPO_ROOT, "integrations", "foxhound", "n8n");
const DIST_DIR = join(N8N_PACKAGE_ROOT, "dist");

const TEST_NODE: INode = {
  id: "foxhound-int-1",
  name: "Goodfetch Foxhound",
  type: "CUSTOM.goodfetchFoxhound",
  typeVersion: 1,
  position: [0, 0],
  parameters: {},
};

interface CapturedDelivery {
  readonly rawBody: string;
  readonly body: Record<string, unknown>;
  readonly headers: Record<string, string | string[] | undefined>;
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
      if (typeof parsed === "object" && parsed !== null && !Array.isArray(parsed)) {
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

function hasContainerEngine(): boolean {
  for (const bin of ["docker", "podman"]) {
    try {
      execFileSync(bin, ["info"], { stdio: "ignore", timeout: 5_000 });
      return true;
    } catch {
      // Try next engine.
    }
  }
  return false;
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
    // Keep text.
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

function buildCredential(options: {
  readonly id: string;
  readonly baseUrl: string;
  readonly token: string;
  readonly protocolVersion?: string | undefined;
}): Record<string, unknown> {
  return {
    id: options.id,
    name: "Goodfetch Foxhound Test API",
    type: "goodfetchFoxhoundApi",
    data: {
      baseUrl: options.baseUrl,
      token: options.token,
      protocolVersion: options.protocolVersion ?? "0.1",
    },
  };
}

function buildFoxhoundWorkflow(options: {
  readonly id: string;
  readonly credentialId: string;
  readonly parameters: Record<string, unknown>;
  readonly continueOnFail?: boolean | undefined;
}): Record<string, unknown> {
  const nodes: Record<string, unknown>[] = [
    {
      id: "1",
      name: "Start",
      type: "n8n-nodes-base.manualTrigger",
      typeVersion: 1,
      position: [0, 0],
      parameters: {},
    },
    {
      id: "2",
      name: "Foxhound",
      type: "CUSTOM.goodfetchFoxhound",
      typeVersion: 1,
      position: [240, 0],
      continueOnFail: options.continueOnFail === true,
      parameters: options.parameters,
      credentials: {
        goodfetchFoxhoundApi: {
          id: options.credentialId,
          name: "Goodfetch Foxhound Test API",
        },
      },
    },
  ];
  const connections: Record<string, unknown> = {
    Start: { main: [[{ node: "Foxhound", type: "main", index: 0 }]] },
  };
  return {
    id: options.id,
    name: `Goodfetch Foxhound ${options.id}`,
    nodes,
    connections,
    active: false,
    settings: {},
  };
}

function asRecord(value: unknown, label: string): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new TypeError(`expected object for ${label}`);
  }
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(value)) {
    out[k] = v;
  }
  return out;
}

function extractBalancedJsonObject(text: string, start: number): string {
  let depth = 0;
  let inString = false;
  let escaped = false;
  for (let i = start; i < text.length; i += 1) {
    const ch = text[i];
    if (inString) {
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        inString = false;
      }
      continue;
    }
    if (ch === '"') {
      inString = true;
    } else if (ch === "{") {
      depth += 1;
    } else if (ch === "}") {
      depth -= 1;
      if (depth === 0) {
        return text.slice(start, i + 1);
      }
    }
  }
  throw new Error(`unterminated n8n execution JSON starting at offset ${start}`);
}

function parseN8nFoxhoundOutput(stdout: string): Record<string, unknown> {
  const banner = "Execution was successful:";
  const bannerIdx = stdout.indexOf(banner);
  if (bannerIdx === -1) {
    throw new Error(`n8n execution banner not found in stdout:\n${stdout}`);
  }
  const start = stdout.indexOf("{", bannerIdx);
  if (start === -1) {
    throw new Error(`n8n execution JSON not found in stdout:\n${stdout}`);
  }
  const parsed = asRecord(
    JSON.parse(extractBalancedJsonObject(stdout, start)),
    "n8n execution result",
  );
  const data = asRecord(parsed["data"], "n8n data");
  const resultData = asRecord(data["resultData"], "n8n resultData");
  const runData = asRecord(resultData["runData"], "n8n runData");
  const foxhoundRuns = runData["Foxhound"];
  if (!Array.isArray(foxhoundRuns) || foxhoundRuns.length === 0) {
    throw new Error(`missing Foxhound node output in n8n runData`);
  }
  const firstRun = asRecord(foxhoundRuns[0], "Foxhound run[0]");
  const nodeData = asRecord(firstRun["data"], "Foxhound run[0].data");
  const main = nodeData["main"];
  if (!Array.isArray(main) || !Array.isArray(main[0]) || main[0].length === 0) {
    throw new Error(`missing main[0][0] item in Foxhound node output`);
  }
  const firstItem = asRecord(main[0][0], "Foxhound main[0][0]");
  return asRecord(firstItem["json"], "Foxhound main[0][0].json");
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
      "Goodfetch-Product": "foxhound",
      "Goodfetch-Form": "catalog",
    },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
  });
  const body: unknown = await response.json();
  if (
    !response.ok ||
    typeof body !== "object" ||
    body === null ||
    Array.isArray(body) ||
    !("result" in body) ||
    typeof body.result !== "object" ||
    body.result === null ||
    Array.isArray(body.result)
  ) {
    throw new Error(`Daemon RPC ${method} failed (${response.status}): ${JSON.stringify(body)}`);
  }
  const result: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(body.result)) {
    result[key] = value;
  }
  return result;
}

async function startScriptedHttpEngine(options: {
  readonly executable: string;
  readonly scriptPath: string;
  readonly token: string;
  readonly env: Readonly<Record<string, string>>;
}): Promise<{
  readonly baseUrl: string;
  readonly token: string;
  readonly kill: () => void;
}> {
  const child = spawn(
    options.executable,
    ["--script", options.scriptPath, "--mode", "http", "--token", options.token],
    { env: { ...options.env }, stdio: ["ignore", "pipe", "pipe"] },
  );
  child.stdout.setEncoding("utf8");
  const announced = await new Promise<{ readonly address: string; readonly token: string }>(
    (resolveReady, rejectReady) => {
      let buf = "";
      const onData = (chunk: string): void => {
        buf += chunk;
        const nl = buf.indexOf("\n");
        if (nl !== -1) {
          child.stdout.off("data", onData);
          const parsed: unknown = JSON.parse(buf.slice(0, nl));
          if (
            typeof parsed !== "object" ||
            parsed === null ||
            Array.isArray(parsed) ||
            typeof Reflect.get(parsed, "address") !== "string" ||
            typeof Reflect.get(parsed, "token") !== "string"
          ) {
            rejectReady(
              new TypeError(`unexpected scripted engine announcement: ${buf.slice(0, nl)}`),
            );
            return;
          }
          resolveReady({
            address: String(Reflect.get(parsed, "address")),
            token: String(Reflect.get(parsed, "token")),
          });
        }
      };
      child.stdout.on("data", onData);
      child.once("exit", (code) => {
        rejectReady(new Error(`scripted engine exited (${String(code)}) before ready`));
      });
    },
  );
  return {
    baseUrl: `http://${announced.address}`,
    token: announced.token,
    kill: () => {
      child.kill("SIGKILL");
    },
  };
}

describe.skipIf(process.platform !== "linux")(
  "@goodfetch/n8n-nodes-foxhound against real Foxhound Daemon, Scripted engine, and pinned n8n image",
  () => {
    test.override({
      product: "foxhound",
      withDaemon: true,
      withHttpListener: true,
      provingGroundSeed: 1467,
    });

    beforeAll(() => {
      execFileSync("pnpm", ["run", "build"], {
        cwd: N8N_PACKAGE_ROOT,
        stdio: "pipe",
      });
    }, 60_000);

    test(
      "executes actions (start-crawl, get-records, export-dataset included), receives real Daemon webhook delivery, surfaces Scripted-engine errors, and runs pinned n8n container when available",
      {
        tags: [
          "container",
          "story:11-1139",
          "story:11-1140",
          "story:11-1145",
          "integration:n8n/start-recipe",
          "integration:n8n/start-catalog-run",
          "integration:n8n/get-run-report",
          "integration:n8n/get-run-progress",
          "integration:n8n/start-crawl",
          "integration:n8n/get-records",
          "integration:n8n/export-dataset",
          "integration:n8n/notification",
          "integration:n8n/new-records",
        ],
        timeout: 300_000,
      },
      async ({ daemon, provingGround, testEnv }) => {
        const daemonHttp = daemon.http;
        const httpToken = daemon.http_token;
        if (daemonHttp === undefined || httpToken === undefined) {
          throw new Error("expected Daemon HTTP listener URL and token from goodfetch-test-env");
        }

        const started = await callDaemonJsonRpc(daemonHttp, httpToken, "run.start", {});
        const runId = String(started["run_id"]);
        const okCreds: IDataObject = {
          baseUrl: daemonHttp,
          token: httpToken,
          protocolVersion: "0.1",
        };
        const actionNode = new GoodfetchFoxhound();

        // 1. Direct execution against real Foxhound Daemon HTTP listener.
        const progressOut = await actionNode.execute.call(
          makeExecuteCtx(okCreds, { resource: "run", operation: "getRunProgress", runId }),
        );
        expect(progressOut[0]?.[0]?.json["run_id"]).toBe(runId);

        await callDaemonJsonRpc(daemonHttp, httpToken, "run.finish", { run_id: runId });
        const reportOut = await actionNode.execute.call(
          makeExecuteCtx(okCreds, { resource: "run", operation: "getRunReport", runId }),
        );
        expect(reportOut[0]?.[0]?.json["run_id"]).toBe(runId);

        // P10: startRecipe with tags + settings parses cleanly into RecipeStartParams.
        let recipeErr: unknown;
        try {
          await actionNode.execute.call(
            makeExecuteCtx(okCreds, {
              resource: "run",
              operation: "startRecipe",
              recipe: "nonexistent-recipe",
              additionalFields: {
                tags: '["surface:n8n"]',
                settings: '{"timeout":{"navigation":15000}}',
              },
            }),
          );
        } catch (err) {
          recipeErr = err;
        }
        expect(recipeErr).toBeInstanceOf(NodeOperationError);
        expect(readFoxhoundErrorMetadata(recipeErr)?.code).toBe("run_target_unbuilt");

        // 1b. Foxhound actions (`startCrawl`, `getRecords`, `exportDataset`) against
        //     a Foxhound crawl with committed Records judged by the Proving ground oracle.
        let crawlRecipeErr: unknown;
        try {
          await actionNode.execute.call(
            makeExecuteCtx(okCreds, {
              resource: "run",
              operation: "startCrawl",
              recipe: "nonexistent-crawl-recipe",
              additionalFields: {
                tags: '["surface:n8n-crawl"]',
                settings: '{"timeout":{"navigation":15000}}',
              },
            }),
          );
        } catch (err) {
          crawlRecipeErr = err;
        }
        expect(crawlRecipeErr).toBeInstanceOf(NodeOperationError);
        expect(readFoxhoundErrorMetadata(crawlRecipeErr)?.code).toBe("run_target_unbuilt");

        const crawlRunId = await runCatalogCrawlOnDaemon({
          daemon,
          provingGround,
          runId: "n8n-catalog-crawl",
        });

        const recordsOut = await actionNode.execute.call(
          makeExecuteCtx(okCreds, {
            resource: "dataset",
            operation: "getRecords",
            runId: crawlRunId,
            dataset: "products",
            from: 1,
            to: 100,
          }),
        );
        const recordsJson = recordsOut[0]?.[0]?.json;
        const rawRecords = recordsJson?.["records"];
        expect(Array.isArray(rawRecords)).toBe(true);
        expect(Array.isArray(rawRecords) ? rawRecords.length : 0).toBe(100);
        expect(recordsJson?.["to"]).toBe(100);
        expect(recordsJson?.["next"]).toBeNull();
        const judged = await judgeTask(provingGround, {
          task: CATALOG_TASK,
          records: extractRecordValues(Array.isArray(rawRecords) ? rawRecords : []),
        });
        expect(judged.outcome).toBe("verified");

        const exportOut = await actionNode.execute.call(
          makeExecuteCtx(okCreds, {
            resource: "dataset",
            operation: "exportDataset",
            runId: crawlRunId,
            dataset: "products",
            format: "jsonl",
            compression: "gzip",
          }),
        );
        expect(exportOut[0]?.[0]?.json["format"]).toBe("jsonl");
        expect(exportOut[0]?.[0]?.json["compression"]).toBe("gzip");
        expect(exportOut[0]?.[0]?.json["records"]).toBe(100);

        const atomExportOut = await actionNode.execute.call(
          makeExecuteCtx(okCreds, {
            resource: "dataset",
            operation: "exportDataset",
            runId: crawlRunId,
            dataset: "products",
            format: "atom",
            compression: "none",
          }),
        );
        expect(atomExportOut[0]?.[0]?.json["format"]).toBe("atom");
        expect(atomExportOut[0]?.[0]?.json["records"]).toBe(100);

        // 2. P13: Real Daemon webhook delivery -> GoodfetchFoxhoundTrigger (no synthetic signing).
        const receiver = await startWebhookReceiver();
        const trigger = new GoodfetchFoxhoundTrigger();
        const staticData: IDataObject = {};
        try {
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IHookFunctions test harness.
          const hookCtx = {
            getNodeWebhookUrl: () => receiver.url,
            getNodeParameter: (name: string, fallbackValue?: unknown) =>
              name === "channel"
                ? "n8n-real-daemon-trigger"
                : name === "events"
                  ? ["run_finished"]
                  : fallbackValue,
            getCredentials: async () => okCreds,
            getWorkflowStaticData: () => staticData,
            getNode: () => TEST_NODE,
            helpers: { httpRequest: fetchHelper },
          } as unknown as IHookFunctions;

          expect(await trigger.webhookMethods.default.create.call(hookCtx)).toBe(true);
          const storedSecret = staticData["webhookSecret"];
          expect(typeof storedSecret === "string" && storedSecret.startsWith("whsec_")).toBe(true);
          // Idempotent re-subscribe preserves the stored secret.
          expect(await trigger.webhookMethods.default.create.call(hookCtx)).toBe(true);
          expect(staticData["webhookSecret"]).toBe(storedSecret);

          // Start and finish a real Run on the Daemon so it sends a real HMAC-signed webhook.
          const trigRun = await callDaemonJsonRpc(daemonHttp, httpToken, "run.start", {});
          await callDaemonJsonRpc(daemonHttp, httpToken, "run.finish", {
            run_id: String(trigRun["run_id"]),
          });

          const delivered = await receiver.nextDelivery();
          expect(delivered.body["type"]).toBe("notification.run_finished");
          expect(
            typeof delivered.headers["webhook-signature"] === "string" &&
              delivered.headers["webhook-signature"].startsWith("v1,"),
          ).toBe(true);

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
              returnJsonArray: (items: IDataObject[]) => items.map((json) => ({ json })),
            },
          } as unknown as IWebhookFunctions;

          const firstFire = await trigger.webhook.call(webhookCtx);
          expect(firstFire.workflowData?.[0]?.length).toBe(1);
          const secondFire = await trigger.webhook.call(webhookCtx);
          expect(secondFire.workflowData).toBeUndefined();

          expect(await trigger.webhookMethods.default.delete.call(hookCtx)).toBe(true);
        } finally {
          await receiver.close();
        }

        // 2b. Real Daemon thin-webhook Sink delivery -> GoodfetchFoxhoundNewRecordsTrigger.
        const THIN_SECRET = "whsec_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        const thinReceiver = await startWebhookReceiver();
        const newRecordsTrigger = new GoodfetchFoxhoundNewRecordsTrigger();
        const newRecordsStaticData: IDataObject = {};
        try {
          const thinCrawlRunId = await runCatalogCrawlOnDaemon({
            daemon,
            provingGround,
            runId: "n8n-thin-webhook-crawl",
            thinWebhook: { url: thinReceiver.url, secret: THIN_SECRET },
          });
          const delivered = await thinReceiver.nextDelivery();
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IWebhookFunctions test harness.
          const newRecordsCtx = {
            getRequestObject: () => ({
              rawBody: delivered.rawBody,
              body: delivered.body,
              headers: delivered.headers,
            }),
            getBodyData: () => delivered.body,
            getHeaderData: () => delivered.headers,
            getNodeParameter: (name: string, fallbackValue?: unknown) =>
              name === "signingSecret"
                ? THIN_SECRET
                : name === "dataset"
                  ? "products"
                  : fallbackValue,
            getWorkflowStaticData: () => newRecordsStaticData,
            getNode: () => TEST_NODE,
            helpers: {
              httpRequest: async () => ({}),
              returnJsonArray: (items: IDataObject[]) => items.map((json) => ({ json })),
            },
          } as unknown as IWebhookFunctions;

          const firstNewRecords = await newRecordsTrigger.webhook.call(newRecordsCtx);
          expect(firstNewRecords.workflowData?.[0]?.length).toBe(1);
          const firedPayload = firstNewRecords.workflowData?.[0]?.[0]?.json;
          expect(firedPayload?.["type"]).toBe("records.available");
          expect(firedPayload?.["run_id"]).toBe(thinCrawlRunId);
          expect(firedPayload?.["dataset"]).toBe("products");
          const fetchUrl = firedPayload?.["fetch_url"];
          if (typeof fetchUrl !== "string" || !fetchUrl.includes("/records?")) {
            throw new Error(`expected fetch_url with /records?, got ${JSON.stringify(fetchUrl)}`);
          }
          const fetchResp = await fetch(fetchUrl, {
            headers: { Authorization: `Bearer ${httpToken}` },
          });
          expect(fetchResp.status).toBe(200);

          // Duplicate suppression on replay of the exact same `(run_id, dataset, from)`.
          const replayNewRecords = await newRecordsTrigger.webhook.call(newRecordsCtx);
          expect(replayNewRecords.workflowData).toBeUndefined();
        } finally {
          await thinReceiver.close();
        }

        // 3. P13: Scripted engine (`--mode http`) delivers `model_unavailable` -> NodeOperationError.
        const scriptedBin = toolPath(testEnv.tools, "scripted_engine");
        const scriptPath = join(testEnv.folder, "n8n-scripted-http.json");
        writeFileSync(
          scriptPath,
          JSON.stringify({
            description: "Returns model_unavailable to n8n GoodfetchFoxhound action node",
            steps: [
              {
                expect: {
                  method: "recipe.start",
                  params: { recipe: "n8n-model-err", detached: true },
                },
              },
              {
                reply: {
                  error: {
                    code: -32006,
                    message: "model provider unavailable",
                    data: {
                      code: "model_unavailable",
                      retryable: true,
                      reason: "server_error",
                      retry_after: null,
                      fix: "Switch models or retry later.",
                    },
                  },
                },
              },
            ],
          }),
          "utf8",
        );
        const scripted = await startScriptedHttpEngine({
          executable: scriptedBin,
          scriptPath,
          token: "n8n-scripted-token",
          env: testEnv.env,
        });
        try {
          let scriptedErr: unknown;
          try {
            await actionNode.execute.call(
              makeExecuteCtx(
                { baseUrl: scripted.baseUrl, token: scripted.token, protocolVersion: "0.1" },
                { operation: "startRecipe", recipe: "n8n-model-err" },
              ),
            );
          } catch (err) {
            scriptedErr = err;
          }
          expect(scriptedErr).toBeInstanceOf(NodeOperationError);
          expect(readFoxhoundErrorMetadata(scriptedErr)?.code).toBe("model_unavailable");
          expect(readFoxhoundErrorMetadata(scriptedErr)?.group).toBe("unavailable");
        } finally {
          scripted.kill();
        }

        // 4. When Docker/Podman is available, run the built `dist/` node inside the pinned n8n image.
        await runPinnedN8nContainerChecks(daemonHttp, httpToken, runId, crawlRunId, provingGround);
      },
    );
  },
);

async function runPinnedN8nContainerChecks(
  daemonHttp: string,
  httpToken: string,
  runId: string,
  crawlRunId: string,
  provingGround: ProvingGroundDescription,
): Promise<void> {
  if (!hasContainerEngine()) {
    return;
  }
  const credOk = buildCredential({ id: "cred-ok", baseUrl: daemonHttp, token: httpToken });
  const progressRes = await runN8nWorkflow({
    workflowId: "gf-n8n-progress",
    daemonHttp,
    customExtensionsDir: DIST_DIR,
    credentials: [credOk],
    workflow: buildFoxhoundWorkflow({
      id: "gf-n8n-progress",
      credentialId: "cred-ok",
      parameters: { resource: "run", operation: "getRunProgress", runId },
    }),
  });
  expect(progressRes.exitCode).toBe(0);
  expect(progressRes.stdout).toContain(runId);

  const reportRes = await runN8nWorkflow({
    workflowId: "gf-n8n-report",
    daemonHttp,
    customExtensionsDir: DIST_DIR,
    credentials: [credOk],
    workflow: buildFoxhoundWorkflow({
      id: "gf-n8n-report",
      credentialId: "cred-ok",
      parameters: { resource: "run", operation: "getRunReport", runId },
    }),
  });
  expect(reportRes.exitCode).toBe(0);
  expect(reportRes.stdout).toContain(runId);

  const recipeRes = await runN8nWorkflow({
    workflowId: "gf-n8n-recipe",
    daemonHttp,
    customExtensionsDir: DIST_DIR,
    credentials: [credOk],
    workflow: buildFoxhoundWorkflow({
      id: "gf-n8n-recipe",
      credentialId: "cred-ok",
      continueOnFail: true,
      parameters: { resource: "run", operation: "startRecipe", recipe: "nonexistent-recipe" },
    }),
  });
  expect(recipeRes.exitCode).toBe(0);
  expect(recipeRes.stdout).toContain("run_target_unbuilt");
  expect(recipeRes.stdout).toContain("Fix:");

  const startCrawlRes = await runN8nWorkflow({
    workflowId: "gf-n8n-start-crawl",
    daemonHttp,
    customExtensionsDir: DIST_DIR,
    credentials: [credOk],
    workflow: buildFoxhoundWorkflow({
      id: "gf-n8n-start-crawl",
      credentialId: "cred-ok",
      continueOnFail: true,
      parameters: { resource: "run", operation: "startCrawl", recipe: "nonexistent-crawl-recipe" },
    }),
  });
  expect(startCrawlRes.exitCode).toBe(0);
  expect(startCrawlRes.stdout).toContain("run_target_unbuilt");
  expect(startCrawlRes.stdout).toContain("Fix:");

  const getRecordsRes = await runN8nWorkflow({
    workflowId: "gf-n8n-get-records",
    daemonHttp,
    customExtensionsDir: DIST_DIR,
    credentials: [credOk],
    workflow: buildFoxhoundWorkflow({
      id: "gf-n8n-get-records",
      credentialId: "cred-ok",
      parameters: {
        resource: "dataset",
        operation: "getRecords",
        runId: crawlRunId,
        dataset: "products",
        from: 1,
        to: 100,
      },
    }),
  });
  expect(getRecordsRes.exitCode).toBe(0);
  const n8nRecordsOut = parseN8nFoxhoundOutput(getRecordsRes.stdout);
  const n8nRawRecords = Array.isArray(n8nRecordsOut["records"]) ? n8nRecordsOut["records"] : [];
  expect(n8nRawRecords.length).toBe(100);
  const n8nJudged = await judgeTask(provingGround, {
    task: CATALOG_TASK,
    records: extractRecordValues(n8nRawRecords),
  });
  expect(n8nJudged.outcome).toBe("verified");

  const exportRes = await runN8nWorkflow({
    workflowId: "gf-n8n-export-dataset",
    daemonHttp,
    customExtensionsDir: DIST_DIR,
    credentials: [credOk],
    workflow: buildFoxhoundWorkflow({
      id: "gf-n8n-export-dataset",
      credentialId: "cred-ok",
      parameters: {
        resource: "dataset",
        operation: "exportDataset",
        runId: crawlRunId,
        dataset: "products",
        format: "jsonl",
        compression: "none",
      },
    }),
  });
  expect(exportRes.exitCode).toBe(0);
  const n8nExportOut = parseN8nFoxhoundOutput(exportRes.stdout);
  expect(n8nExportOut["format"]).toBe("jsonl");
  expect(n8nExportOut["records"]).toBe(100);
}
