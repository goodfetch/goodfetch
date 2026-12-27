// Collie n8n Integration (ADR 0070). Only the pinned image needs a container.
import { execFileSync } from "node:child_process";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  GoodfetchCollie,
  GoodfetchCollieTrigger,
  readCollieErrorMetadata,
} from "@goodfetch/n8n-nodes-collie";
import {
  daemonHttpListener,
  integrationContainerEngine,
  runN8nWorkflow,
  startWebhookReceiver,
  test,
  withScriptedHttpEngine,
} from "@goodfetch/test-support";
import {
  NodeOperationError,
  type IDataObject,
  type IExecuteFunctions,
  type IHookFunctions,
  type IHttpRequestOptions,
  type INode,
  type IWebhookFunctions,
} from "n8n-workflow";
import { describe, expect } from "vitest";

const REPO_ROOT = resolve(fileURLToPath(new URL("../../../..", import.meta.url)));
const N8N_PACKAGE_ROOT = join(REPO_ROOT, "integrations", "collie", "n8n");
const DIST_DIR = join(N8N_PACKAGE_ROOT, "dist");

const TEST_NODE: INode = {
  id: "collie-int-1",
  name: "Goodfetch Collie",
  type: "CUSTOM.goodfetchCollie",
  typeVersion: 1,
  position: [0, 0],
  parameters: {},
};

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
    name: "Goodfetch Collie Test API",
    type: "goodfetchCollieApi",
    data: {
      baseUrl: options.baseUrl,
      token: options.token,
      protocolVersion: options.protocolVersion ?? "0.1",
    },
  };
}

function buildCollieWorkflow(options: {
  readonly id: string;
  readonly credentialId: string;
  readonly parameters: Record<string, unknown>;
  readonly continueOnFail?: boolean | undefined;
}): Record<string, unknown> {
  return {
    id: options.id,
    name: `Goodfetch Collie ${options.id}`,
    nodes: [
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
        name: "Collie",
        type: "CUSTOM.goodfetchCollie",
        typeVersion: 1,
        position: [240, 0],
        continueOnFail: options.continueOnFail === true,
        parameters: options.parameters,
        credentials: {
          goodfetchCollieApi: {
            id: options.credentialId,
            name: "Goodfetch Collie Test API",
          },
        },
      },
    ],
    connections: {
      Start: { main: [[{ node: "Collie", type: "main", index: 0 }]] },
    },
    active: false,
    settings: {},
  };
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

describe.skipIf(process.platform !== "linux")("@goodfetch/n8n-nodes-collie", () => {
  test(
    "maps a Scripted HTTP recipe failure to model_unavailable",
    { tags: ["hermetic", "integration:n8n/start-recipe"] },
    async ({ testEnv, processes }) => {
      await withScriptedHttpEngine(
        testEnv,
        processes,
        "integrations/model-unavailable.json",
        "n8n-scripted-token",
        async (scripted) => {
          let scriptedErr: unknown;
          try {
            await new GoodfetchCollie().execute.call(
              makeExecuteCtx(
                { ...scripted, protocolVersion: "0.1" },
                { operation: "startRecipe", recipe: "scripted-model-err" },
              ),
            );
          } catch (err) {
            scriptedErr = err;
          }
          expect(scriptedErr).toBeInstanceOf(NodeOperationError);
          expect(readCollieErrorMetadata(scriptedErr)?.code).toBe("model_unavailable");
          expect(readCollieErrorMetadata(scriptedErr)?.group).toBe("unavailable");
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
          "story:11-249",
          "integration:n8n/start-recipe",
          "integration:n8n/get-run-report",
          "integration:n8n/get-run-progress",
        ],
      },
      async ({ daemon }) => {
        const { baseUrl: daemonHttp, token: httpToken } = daemonHttpListener(daemon);
        const started = await callDaemonJsonRpc(daemonHttp, httpToken, "run.start", {});
        const runId = String(started["run_id"]);
        const okCreds: IDataObject = {
          baseUrl: daemonHttp,
          token: httpToken,
          protocolVersion: "0.1",
        };
        const actionNode = new GoodfetchCollie();

        const progressOut = await actionNode.execute.call(
          makeExecuteCtx(okCreds, { operation: "getRunProgress", runId }),
        );
        expect(progressOut[0]?.[0]?.json["run_id"]).toBe(runId);

        await callDaemonJsonRpc(daemonHttp, httpToken, "run.finish", { run_id: runId });
        const reportOut = await actionNode.execute.call(
          makeExecuteCtx(okCreds, { operation: "getRunReport", runId }),
        );
        expect(reportOut[0]?.[0]?.json["run_id"]).toBe(runId);

        // startRecipe with tags + settings parses cleanly into RecipeStartParams.
        let recipeErr: unknown;
        try {
          await actionNode.execute.call(
            makeExecuteCtx(okCreds, {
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
        expect(readCollieErrorMetadata(recipeErr)?.code).toBe("run_target_unbuilt");
      },
    );

    test(
      "reports invalid_params for an unsupported catalog target",
      { tags: ["hermetic", "integration:n8n/start-catalog-run"] },
      async ({ daemon }) => {
        const credentials = { ...daemonHttpListener(daemon), protocolVersion: "0.1" };
        const error = await new GoodfetchCollie().execute
          .call(
            makeExecuteCtx(credentials, {
              operation: "startCatalogRun",
              catalogTarget: '{"kind":"nonexistent_target"}',
            }),
          )
          .catch((cause: unknown) => cause);
        expect(error).toBeInstanceOf(NodeOperationError);
        expect(readCollieErrorMetadata(error)?.code).toBe("invalid_params");
      },
    );

    test(
      "fires the notification trigger once when a Run finishes",
      { tags: ["hermetic", "integration:n8n/notification"] },
      async ({ daemon }) => {
        const { baseUrl: daemonHttp, token: httpToken } = daemonHttpListener(daemon);
        const okCreds: IDataObject = {
          baseUrl: daemonHttp,
          token: httpToken,
          protocolVersion: "0.1",
        };
        const receiver = await startWebhookReceiver();
        const trigger = new GoodfetchCollieTrigger();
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

          // Start and finish a real Run on the Daemon so it sends a real HMAC-signed webhook.
          const trigRun = await callDaemonJsonRpc(daemonHttp, httpToken, "run.start", {});
          await callDaemonJsonRpc(daemonHttp, httpToken, "run.finish", {
            run_id: String(trigRun["run_id"]),
          });

          const delivered = await receiver.firstDelivery();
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
      },
    );

    test(
      "runs the compiled node in the pinned n8n image",
      {
        tags: [
          "container",
          "story:11-249",
          "integration:n8n/start-recipe",
          "integration:n8n/get-run-report",
          "integration:n8n/get-run-progress",
        ],
      },
      async ({ daemon, skip }) => {
        const engine = integrationContainerEngine(skip);
        execFileSync("pnpm", ["run", "build"], {
          cwd: N8N_PACKAGE_ROOT,
          stdio: "pipe",
          timeout: 60_000,
        });
        const { baseUrl: daemonHttp, token: httpToken } = daemonHttpListener(daemon);

        const started = await callDaemonJsonRpc(daemonHttp, httpToken, "run.start", {});
        const runId = String(started["run_id"]);
        await callDaemonJsonRpc(daemonHttp, httpToken, "run.finish", { run_id: runId });

        const credOk = buildCredential({ id: "cred-ok", baseUrl: daemonHttp, token: httpToken });
        const progressRes = await runN8nWorkflow({
          engine,
          workflowId: "gf-n8n-progress",
          daemonHttp,
          customExtensionsDir: DIST_DIR,
          credentials: [credOk],
          workflow: buildCollieWorkflow({
            id: "gf-n8n-progress",
            credentialId: "cred-ok",
            parameters: { operation: "getRunProgress", runId },
          }),
        });
        expect(progressRes.exitCode).toBe(0);
        expect(progressRes.stdout).toContain(runId);

        const reportRes = await runN8nWorkflow({
          engine,
          workflowId: "gf-n8n-report",
          daemonHttp,
          customExtensionsDir: DIST_DIR,
          credentials: [credOk],
          workflow: buildCollieWorkflow({
            id: "gf-n8n-report",
            credentialId: "cred-ok",
            parameters: { operation: "getRunReport", runId },
          }),
        });
        expect(reportRes.exitCode).toBe(0);
        expect(reportRes.stdout).toContain(runId);

        const recipeRes = await runN8nWorkflow({
          engine,
          workflowId: "gf-n8n-recipe",
          daemonHttp,
          customExtensionsDir: DIST_DIR,
          credentials: [credOk],
          workflow: buildCollieWorkflow({
            id: "gf-n8n-recipe",
            credentialId: "cred-ok",
            continueOnFail: true,
            parameters: { operation: "startRecipe", recipe: "nonexistent-recipe" },
          }),
        });
        expect(recipeRes.exitCode).toBe(0);
        expect(recipeRes.stdout).toContain("run_target_unbuilt");
        expect(recipeRes.stdout).toContain("Fix:");
      },
    );
  });
});
