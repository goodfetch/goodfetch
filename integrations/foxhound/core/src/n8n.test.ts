// Unit tests for `@goodfetch/n8n-nodes-foxhound` (ADRs 0027, 0070, 0072, 0090,
// 0095; spec #611, issue 1524): official strict `n8n-node lint`, complete
// Foxhound catalog Error code mapping, P10 `RecipeStartParams` alignment,
// refused token and protocol version errors, S2 fail-closed webhook trigger
// verification + idempotent re-subscribe + single-fire dedup, and Foxhound's
// `startCrawl`, `getRecords` and `exportDataset`.
import { execFileSync } from "node:child_process";
import { createHmac } from "node:crypto";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  GoodfetchFoxhound,
  GoodfetchFoxhoundApi,
  GoodfetchFoxhoundNewRecordsTrigger,
  GoodfetchFoxhoundTrigger,
  mapCatalogErrorToN8n,
  readFoxhoundErrorMetadata,
} from "@goodfetch/n8n-nodes-foxhound";
import {
  NodeOperationError,
  type IDataObject,
  type IExecuteFunctions,
  type IHookFunctions,
  type IHttpRequestOptions,
  type INode,
  type IWebhookFunctions,
} from "n8n-workflow";
import { describe, expect, test } from "vitest";

const REPO_ROOT = resolve(fileURLToPath(new URL("../../../..", import.meta.url)));
const N8N_PACKAGE_ROOT = join(REPO_ROOT, "integrations", "foxhound", "n8n");

const TEST_NODE: INode = {
  id: "foxhound-1",
  name: "Goodfetch Foxhound",
  type: "CUSTOM.goodfetchFoxhound",
  typeVersion: 1,
  position: [0, 0],
  parameters: {},
};

function readJson(path: string): Record<string, unknown> {
  const parsed: unknown = JSON.parse(readFileSync(path, "utf8"));
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new TypeError(`expected JSON object at ${path}`);
  }
  const result: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(parsed)) {
    result[key] = value;
  }
  return result;
}

function signStandardWebhookV1(
  secret: string,
  id: string,
  timestamp: number,
  body: string,
): string {
  const key = Buffer.from(secret.slice("whsec_".length), "base64");
  const digest = createHmac("sha256", key).update(`${id}.${timestamp}.${body}`).digest("base64");
  return `v1,${digest}`;
}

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

function makeExecuteContext(options: {
  readonly params: Record<string, unknown>;
  readonly credentials?: IDataObject | undefined;
  readonly httpRequest: (req: IHttpRequestOptions) => Promise<unknown>;
  readonly continueOnFail?: boolean | undefined;
}): IExecuteFunctions {
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IExecuteFunctions test harness.
  return {
    getInputData: () => [{ json: {} }],
    getNodeParameter: (name: string, _index: number, fallbackValue?: unknown) =>
      name in options.params ? options.params[name] : fallbackValue,
    getCredentials: async () =>
      options.credentials ?? {
        baseUrl: "http://127.0.0.1:7801",
        token: "test-token-0000",
        protocolVersion: "0.1",
      },
    getNode: () => TEST_NODE,
    continueOnFail: () => options.continueOnFail === true,
    helpers: {
      httpRequest: options.httpRequest,
    },
  } as unknown as IExecuteFunctions;
}

describe("@goodfetch/n8n-nodes-foxhound", () => {
  test(
    "passes official strict n8n-node lint (zero runtime deps, verified-node cloud rules)",
    { tags: ["story:11-1139"] },
    () => {
      // `eslint-plugin-n8n-nodes-base` mocks filenames when `NODE_ENV=test` (Vitest).
      const lintEnv: NodeJS.ProcessEnv = { ...process.env };
      delete lintEnv["NODE_ENV"];
      execFileSync("pnpm", ["--dir", N8N_PACKAGE_ROOT, "run", "lint"], {
        stdio: "pipe",
        timeout: 60_000,
        env: lintEnv,
      });

      const pkg = readJson(join(N8N_PACKAGE_ROOT, "package.json"));
      expect(pkg["dependencies"]).toBeUndefined();

      const creds = new GoodfetchFoxhoundApi();
      expect(creds.name).toBe("goodfetchFoxhoundApi");
      expect(creds.authenticate.properties.headers?.["Goodfetch-Product"]).toBe("foxhound");
      expect(creds.authenticate.properties.headers?.["Goodfetch-Form"]).toBe("catalog");

      const node = new GoodfetchFoxhound();
      expect(node.description.name).toBe("goodfetchFoxhound");
      expect(node.description.usableAsTool).toBe(true);

      const trigger = new GoodfetchFoxhoundTrigger();
      expect(trigger.description.name).toBe("goodfetchFoxhoundTrigger");
    },
  );

  test(
    "maps every Error code in Foxhound's catalog to a NodeOperationError with code, group, and fix",
    { tags: ["story:11-1139"] },
    () => {
      const catalog = readJson(
        join(REPO_ROOT, "crates", "goodfetch-protocol", "generated", "foxhound.json"),
      );
      const rawErrors = catalog["error_codes"];
      expect(Array.isArray(rawErrors)).toBe(true);
      if (!Array.isArray(rawErrors)) {
        throw new Error("expected error_codes array in foxhound.json");
      }
      expect(rawErrors.length).toBeGreaterThan(50);

      for (const raw of rawErrors) {
        if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
          throw new TypeError("expected error code object");
        }
        const name = Reflect.get(raw, "name");
        const group = Reflect.get(raw, "group");
        const description = Reflect.get(raw, "description");
        if (typeof name !== "string" || typeof group !== "string") {
          throw new TypeError("missing name or group in error_codes entry");
        }
        const mapped = mapCatalogErrorToN8n(
          {
            code: name,
            group,
            description: typeof description === "string" ? description : undefined,
          },
          TEST_NODE,
        );
        expect(mapped).toBeInstanceOf(NodeOperationError);
        const meta = readFoxhoundErrorMetadata(mapped);
        expect(meta?.code).toBe(name);
        expect(meta?.group).toBe(group);
        expect((meta?.fix ?? "").length).toBeGreaterThan(0);
      }
    },
  );

  test(
    "executes all four actions without sending unknown recipe.start fields and surfaces refused errors with fix",
    {
      tags: [
        "story:11-1139",
        "integration:n8n/start-recipe",
        "integration:n8n/start-catalog-run",
        "integration:n8n/get-run-report",
        "integration:n8n/get-run-progress",
      ],
    },
    async () => {
      const node = new GoodfetchFoxhound();
      const seenRequests: Array<{
        readonly method: string;
        readonly params: Record<string, unknown>;
      }> = [];

      const okCtx = (params: Record<string, unknown>) =>
        makeExecuteContext({
          params,
          httpRequest: async (req) => {
            expect(req.headers?.["Goodfetch-Product"]).toBe("foxhound");
            expect(req.headers?.["Goodfetch-Form"]).toBe("catalog");
            expect(req.headers?.["Authorization"]).toBe("Bearer test-token-0000");
            const body = expectRecord(req.body, "request body");
            const method = typeof body["method"] === "string" ? body["method"] : "";
            seenRequests.push({ method, params: expectRecord(body["params"], "request params") });
            return {
              statusCode: 200,
              body: { jsonrpc: "2.0", id: 1, result: { ok: true, method } },
            };
          },
        });

      const r1 = await node.execute.call(
        okCtx({
          operation: "startRecipe",
          recipe: "checkout",
          additionalFields: {
            tags: '["env:test"]',
            settings: '{"timeout":{"navigation":15000}}',
          },
        }),
      );
      const r2 = await node.execute.call(
        okCtx({
          operation: "startCatalogRun",
          catalogTarget: '{"kind":"extract","url":"https://example.com","schema":{}}',
        }),
      );
      const r3 = await node.execute.call(okCtx({ operation: "getRunReport", runId: "r_1" }));
      const r4 = await node.execute.call(okCtx({ operation: "getRunProgress", runId: "r_1" }));

      expect(seenRequests.map((r) => r.method)).toEqual([
        "recipe.start",
        "catalog_run.start",
        "run.report",
        "run.progress",
      ]);
      // P10: `recipe.start` must match `RecipeStartParams` (no unknown `params` field).
      expect(seenRequests[0]?.params["params"]).toBeUndefined();
      expect(seenRequests[0]?.params["recipe"]).toBe("checkout");
      expect(seenRequests[0]?.params["detached"]).toBe(true);
      expect(seenRequests[0]?.params["tags"]).toEqual(["env:test"]);
      expect(seenRequests[0]?.params["settings"]).toEqual({ timeout: { navigation: 15000 } });

      expect(r1[0]?.[0]?.json["method"]).toBe("recipe.start");
      expect(r2[0]?.[0]?.json["method"]).toBe("catalog_run.start");
      expect(r3[0]?.[0]?.json["method"]).toBe("run.report");
      expect(r4[0]?.[0]?.json["method"]).toBe("run.progress");

      const badTokenCtx = makeExecuteContext({
        params: { operation: "getRunProgress", runId: "r_1" },
        httpRequest: async () => ({
          statusCode: 401,
          body: {
            error: {
              code: -32002,
              message: "unauthorized",
              data: { code: "unauthorized", group: "refused" },
            },
          },
        }),
      });
      let tokenErr: unknown;
      try {
        await node.execute.call(badTokenCtx);
      } catch (error) {
        tokenErr = error;
      }
      expect(tokenErr).toBeInstanceOf(NodeOperationError);
      const tokenMeta = readFoxhoundErrorMetadata(tokenErr);
      expect(tokenMeta?.code).toBe("unauthorized");
      expect(tokenMeta?.group).toBe("refused");
      expect((tokenMeta?.fix ?? "").length).toBeGreaterThan(0);

      const badVersionCtx = makeExecuteContext({
        params: { operation: "getRunProgress", runId: "r_1" },
        credentials: {
          baseUrl: "http://127.0.0.1:7801",
          token: "test-token-0000",
          protocolVersion: "99.0",
        },
        httpRequest: async () => ({
          statusCode: 400,
          body: {
            jsonrpc: "2.0",
            id: 1,
            error: {
              code: -32001,
              message: "protocol version 99.0 is not supported",
              data: { code: "protocol_version_unsupported", group: "program" },
            },
          },
        }),
      });
      let versionErr: unknown;
      try {
        await node.execute.call(badVersionCtx);
      } catch (error) {
        versionErr = error;
      }
      expect(versionErr).toBeInstanceOf(NodeOperationError);
      const versionMeta = readFoxhoundErrorMetadata(versionErr);
      expect(versionMeta?.code).toBe("protocol_version_unsupported");
      expect(versionMeta?.group).toBe("program");
      expect((versionMeta?.fix ?? "").length).toBeGreaterThan(0);
    },
  );

  test(
    "trigger fails closed without stored secret, preserves secret on idempotent re-subscribe, verifies HMAC, and deduplicates",
    { tags: ["story:11-1139", "integration:n8n/notification"] },
    async () => {
      const trigger = new GoodfetchFoxhoundTrigger();
      const staticData: IDataObject = {};
      const fakeSecret = `whsec_${Buffer.alloc(32, 0x42).toString("base64")}`;
      const rpcCalls: string[] = [];
      let subscribeCount = 0;

      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IHookFunctions test harness.
      const hookCtx = {
        getNodeWebhookUrl: () => "https://hooks.example.com/n8n-trigger",
        getNodeParameter: (name: string, fallbackValue?: unknown) =>
          name === "channel" ? "n8n-ch-1" : name === "events" ? ["run_finished"] : fallbackValue,
        getCredentials: async () => ({
          baseUrl: "http://127.0.0.1:7801",
          token: "test-token-0000",
          protocolVersion: "0.1",
        }),
        getWorkflowStaticData: () => staticData,
        getNode: () => TEST_NODE,
        helpers: {
          httpRequest: async (req: IHttpRequestOptions) => {
            const body = expectRecord(req.body, "hook request body");
            const method = typeof body["method"] === "string" ? body["method"] : "";
            rpcCalls.push(method);
            if (method === "notification.subscribe") {
              subscribeCount += 1;
              return {
                statusCode: 200,
                body: {
                  jsonrpc: "2.0",
                  id: 1,
                  result:
                    subscribeCount === 1
                      ? { channel: "n8n-ch-1", created: true, secret: fakeSecret }
                      : { channel: "n8n-ch-1", created: false },
                },
              };
            }
            return {
              statusCode: 200,
              body: { jsonrpc: "2.0", id: 1, result: { channel: "n8n-ch-1", removed: true } },
            };
          },
        },
      } as unknown as IHookFunctions;

      const now = Math.floor(Date.now() / 1000);
      const eventId = "evt_01JN8NTRIGGER0000000000001";
      const payload: IDataObject = {
        type: "notification.run_finished",
        timestamp: new Date(now * 1000).toISOString(),
        format: "0.1",
        data: {
          event_id: eventId,
          event: "run_finished",
          run_id: "r_01JN8NRUN00000000000000001",
          schedule_id: null,
          product: "foxhound",
          link: null,
        },
      };
      const rawBody = JSON.stringify(payload);
      const validSig = signStandardWebhookV1(fakeSecret, eventId, now, rawBody);

      const makeWebhookCtx = (
        sig: string,
        dataStore: IDataObject = staticData,
      ): IWebhookFunctions =>
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IWebhookFunctions test harness.
        ({
          getRequestObject: () => ({
            rawBody,
            body: payload,
            headers: {
              "webhook-id": eventId,
              "webhook-timestamp": String(now),
              "webhook-signature": sig,
            },
          }),
          getBodyData: () => payload,
          getHeaderData: () => ({
            "webhook-id": eventId,
            "webhook-timestamp": String(now),
            "webhook-signature": sig,
          }),
          getNodeParameter: (name: string, fallbackValue?: unknown) =>
            name === "events" ? ["run_finished"] : fallbackValue,
          getWorkflowStaticData: () => dataStore,
          getNode: () => TEST_NODE,
          helpers: {
            httpRequest: async () => ({}),
            returnJsonArray: (items: IDataObject[]) => items.map((json) => ({ json })),
          },
        }) as unknown as IWebhookFunctions;

      // S2: missing stored secret MUST fail closed (reject delivery).
      const emptyStatic: IDataObject = {};
      const rejectedMissingSecret = await trigger.webhook.call(
        makeWebhookCtx(validSig, emptyStatic),
      );
      expect(rejectedMissingSecret.workflowData).toBeUndefined();

      expect(await trigger.webhookMethods.default.checkExists.call(hookCtx)).toBe(false);
      expect(await trigger.webhookMethods.default.create.call(hookCtx)).toBe(true);
      expect(await trigger.webhookMethods.default.checkExists.call(hookCtx)).toBe(true);
      expect(staticData["webhookSecret"]).toBe(fakeSecret);

      // Idempotent re-subscribe (`created: false`, no secret) preserves stored secret.
      expect(await trigger.webhookMethods.default.create.call(hookCtx)).toBe(true);
      expect(staticData["webhookSecret"]).toBe(fakeSecret);

      // Invalid signature is rejected (fires 0 times).
      const badRes = await trigger.webhook.call(makeWebhookCtx("v1,AAAA"));
      expect(badRes.workflowData).toBeUndefined();

      // First valid delivery fires once.
      const firstRes = await trigger.webhook.call(makeWebhookCtx(validSig));
      expect(firstRes.workflowData?.[0]?.length).toBe(1);

      // Duplicate delivery with same event_id does not fire a second time.
      const dupRes = await trigger.webhook.call(makeWebhookCtx(validSig));
      expect(dupRes.workflowData).toBeUndefined();

      expect(await trigger.webhookMethods.default.delete.call(hookCtx)).toBe(true);
      expect(await trigger.webhookMethods.default.checkExists.call(hookCtx)).toBe(false);
      expect(rpcCalls).toEqual([
        "notification.subscribe",
        "notification.subscribe",
        "notification.unsubscribe",
      ]);
    },
  );

  test(
    "startCrawl, getRecords and exportDataset announce Foxhound and read a range in pages of at most 1,000",
    {
      tags: [
        "story:11-1139",
        "story:11-1145",
        "integration:n8n/start-crawl",
        "integration:n8n/get-records",
        "integration:n8n/export-dataset",
      ],
    },
    async () => {
      const node = new GoodfetchFoxhound();
      const seen: Array<{ readonly method: string; readonly params: Record<string, unknown> }> = [];
      const ctx = (params: Record<string, unknown>) =>
        makeExecuteContext({
          params,
          httpRequest: async (req) => {
            expect(req.headers?.["Goodfetch-Product"]).toBe("foxhound");
            const body = expectRecord(req.body, "request body");
            const method = typeof body["method"] === "string" ? body["method"] : "";
            const rpcParams = expectRecord(body["params"], "request params");
            seen.push({ method, params: rpcParams });
            const result =
              method === "dataset.page"
                ? {
                    records: [{ number: 1001 }, { number: 1002 }],
                    through: 2500,
                    next: 2000,
                  }
                : { ok: true, method };
            return { statusCode: 200, body: { jsonrpc: "2.0", id: 1, result } };
          },
        });

      const crawl = await node.execute.call(ctx({ operation: "startCrawl", recipe: "shop-crawl" }));
      expect(crawl[0]?.[0]?.json["method"]).toBe("recipe.start");
      expect(seen[0]?.params).toEqual({ recipe: "shop-crawl", detached: true });

      const records = await node.execute.call(
        ctx({ operation: "getRecords", runId: "r_1", dataset: "products", from: 1001, to: 2500 }),
      );
      expect(seen[1]).toEqual({
        method: "dataset.page",
        params: { run_id: "r_1", dataset: "products", after: 1000, through: 2500, limit: 1000 },
      });
      expect(records[0]?.[0]?.json).toEqual({
        dataset: "products",
        from: 1001,
        to: 2500,
        records: [{ number: 1001 }, { number: 1002 }],
        next: 2001,
      });

      const exported = await node.execute.call(
        ctx({ operation: "exportDataset", runId: "r_1", dataset: "products", format: "csv" }),
      );
      expect(exported[0]?.[0]?.json["method"]).toBe("run.export");
      expect(seen[2]?.params).toEqual({ run_id: "r_1", dataset: "products", format: "csv" });

      let rangeError: unknown;
      try {
        await node.execute.call(
          ctx({ operation: "getRecords", runId: "r_1", dataset: "products", from: 5, to: 4 }),
        );
      } catch (error) {
        rangeError = error;
      }
      expect(readFoxhoundErrorMetadata(rangeError)?.code).toBe("invalid_params");
      expect(seen).toHaveLength(3);
    },
  );

  test(
    "new-records trigger changes no engine configuration, verifies thin-webhook signatures fail-closed, and deduplicates on (run_id, dataset, from) across resumes",
    { tags: ["story:11-1140", "integration:n8n/new-records"] },
    async () => {
      const trigger = new GoodfetchFoxhoundNewRecordsTrigger();
      // Static webhook trigger: no remote subscribe/unsubscribe hook methods (changes no engine config).
      expect("webhookMethods" in trigger).toBe(false);
      expect(trigger.description.webhooks?.[0]?.path).toBe("new-records");

      const secret = `whsec_${Buffer.alloc(32, 0x45).toString("base64")}`;
      const now = Math.floor(Date.now() / 1000);
      const staticData: IDataObject = {};
      const makeDelivery = (runEpoch: number, webhookId: string, from: number, to: number) => {
        const body: IDataObject = {
          run_epoch: runEpoch,
          data: {
            type: "records.available",
            run_id: "r_resume_1",
            dataset: "products",
            from,
            to,
            count: to - from + 1,
            fetch_url: `http://127.0.0.1:7801/v1/runs/r_resume_1/datasets/products/records?from=${from}&to=${to}`,
          },
        };
        const rawBody = JSON.stringify(body);
        const headers = {
          "webhook-id": webhookId,
          "webhook-timestamp": String(now),
          "webhook-signature": signStandardWebhookV1(secret, webhookId, now, rawBody),
        };
        return { body, rawBody, headers };
      };
      const makeCtx = (
        delivery: ReturnType<typeof makeDelivery>,
        params: { readonly signingSecret: string; readonly dataset?: string },
      ): IWebhookFunctions =>
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IWebhookFunctions test harness.
        ({
          getRequestObject: () => ({
            rawBody: delivery.rawBody,
            body: delivery.body,
            headers: delivery.headers,
          }),
          getBodyData: () => delivery.body,
          getHeaderData: () => delivery.headers,
          getNodeParameter: (name: string, fallbackValue?: unknown) =>
            name === "signingSecret"
              ? params.signingSecret
              : name === "dataset"
                ? (params.dataset ?? "")
                : fallbackValue,
          getWorkflowStaticData: () => staticData,
          getNode: () => TEST_NODE,
          helpers: {
            returnJsonArray: (items: IDataObject[]) => items.map((json) => ({ json })),
          },
        }) as unknown as IWebhookFunctions;

      const first = makeDelivery(1, "r_resume_1/hooks/products/1-10", 1, 10);

      // Fail closed with missing secret, empty `whsec_`, fractional timestamp, or invalid signature.
      expect(
        (await trigger.webhook.call(makeCtx(first, { signingSecret: "" }))).workflowData,
      ).toBeUndefined();
      expect(
        (await trigger.webhook.call(makeCtx(first, { signingSecret: "whsec_" }))).workflowData,
      ).toBeUndefined();
      const fractionalTs = {
        ...first,
        headers: { ...first.headers, "webhook-timestamp": `${now}.5` },
      };
      expect(
        (await trigger.webhook.call(makeCtx(fractionalTs, { signingSecret: secret }))).workflowData,
      ).toBeUndefined();
      const tampered = { ...first, headers: { ...first.headers, "webhook-signature": "v1,AAAA" } };
      expect(
        (await trigger.webhook.call(makeCtx(tampered, { signingSecret: secret }))).workflowData,
      ).toBeUndefined();

      // Parses from verified `rawBody`, ignoring any mismatched `getBodyData()` object.
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IWebhookFunctions test harness.
      const mismatchedBodyCtx = {
        ...makeCtx(first, { signingSecret: secret, dataset: "products" }),
        getBodyData: () => ({
          run_epoch: 1,
          data: {
            type: "records.available",
            run_id: "r_forged",
            dataset: "products",
            from: 999,
            to: 999,
            count: 1,
            fetch_url: "http://evil.invalid/steal",
          },
        }),
      } as unknown as IWebhookFunctions;
      const verifiedFromRaw = await trigger.webhook.call(mismatchedBodyCtx);
      expect(verifiedFromRaw.workflowData?.[0]?.[0]?.json["run_id"]).toBe("r_resume_1");
      // Reset staticData so the rest of the lifecycle checks start fresh.
      delete staticData["seenRecordRanges"];

      // Ed25519 `v2a` (`whpk_`) verification succeeds with endpointId and fails without it.
      const pair = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]);
      const rawPub = new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey));
      const whpk = `whpk_${Buffer.from(rawPub).toString("base64")}`;
      const endpointId = "ep_n8n_1";
      const v2aId = "r_resume_1/hooks/products/100-105";
      const v2aBody = JSON.stringify({
        run_epoch: 1,
        data: {
          type: "records.available",
          run_id: "r_v2a_1",
          dataset: "products",
          from: 100,
          to: 105,
          count: 6,
          fetch_url:
            "http://127.0.0.1:7801/v1/runs/r_v2a_1/datasets/products/records?from=100&to=105",
        },
      });
      const v2aDigest = new Uint8Array(
        await crypto.subtle.digest(
          "SHA-256",
          new TextEncoder().encode(`${endpointId}.${v2aId}.${now}.${v2aBody}`),
        ),
      );
      const v2aSig = new Uint8Array(
        await crypto.subtle.sign("Ed25519", pair.privateKey, v2aDigest),
      );
      const v2aHeaders = {
        "webhook-id": v2aId,
        "webhook-timestamp": String(now),
        "webhook-signature": `v2a,${Buffer.from(v2aSig).toString("base64")}`,
      };
      const v2aCtx = (ep: string): IWebhookFunctions =>
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IWebhookFunctions test harness.
        ({
          getRequestObject: () => ({ rawBody: v2aBody, headers: v2aHeaders }),
          getBodyData: () => ({}),
          getHeaderData: () => v2aHeaders,
          getNodeParameter: (name: string, fallbackValue?: unknown) =>
            name === "signingSecret"
              ? whpk
              : name === "endpointId"
                ? ep
                : name === "dataset"
                  ? "products"
                  : fallbackValue,
          getWorkflowStaticData: () => staticData,
          getNode: () => TEST_NODE,
          helpers: {
            returnJsonArray: (items: IDataObject[]) => items.map((json) => ({ json })),
          },
        }) as unknown as IWebhookFunctions;
      expect((await trigger.webhook.call(v2aCtx(""))).workflowData).toBeUndefined();
      const v2aFired = await trigger.webhook.call(v2aCtx(endpointId));
      expect(v2aFired.workflowData?.[0]?.[0]?.json["run_id"]).toBe("r_v2a_1");
      delete staticData["seenRecordRanges"];

      // Dataset filter ignores non-matching datasets without consuming dedup state.
      expect(
        (await trigger.webhook.call(makeCtx(first, { signingSecret: secret, dataset: "other" })))
          .workflowData,
      ).toBeUndefined();

      // First valid delivery fires once.
      const fired = await trigger.webhook.call(
        makeCtx(first, { signingSecret: secret, dataset: "products" }),
      );
      expect(fired.workflowData?.[0]?.[0]?.json).toMatchObject({
        type: "records.available",
        run_id: "r_resume_1",
        dataset: "products",
        from: 1,
        to: 10,
        count: 10,
      });

      // Resumed Run (`run_epoch = 2`, new `webhook-id`) re-delivering same (run_id, dataset, from) never fires twice.
      const resumedDuplicate = makeDelivery(2, "r_resume_1/hooks/products/1-12-resumed", 1, 12);
      expect(
        (await trigger.webhook.call(makeCtx(resumedDuplicate, { signingSecret: secret })))
          .workflowData,
      ).toBeUndefined();

      // Next committed range (`from = 11`) fires cleanly.
      const nextRange = makeDelivery(2, "r_resume_1/hooks/products/11-20", 11, 20);
      const secondFire = await trigger.webhook.call(makeCtx(nextRange, { signingSecret: secret }));
      expect(secondFire.workflowData?.[0]?.[0]?.json["from"]).toBe(11);
    },
  );
});
