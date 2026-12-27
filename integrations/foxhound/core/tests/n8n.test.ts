// Unit tests for `@goodfetch/n8n-nodes-foxhound` (ADRs 0027, 0070, 0072, 0090,
// 0095; spec #611, issue 1524): official strict `n8n-node lint`, complete
// Foxhound catalog Error code mapping, P10 `RecipeStartParams` alignment,
// refused token and protocol version errors, S2 fail-closed webhook trigger
// verification + idempotent re-subscribe + single-fire dedup, and Foxhound's
// `startCrawl`, `getRecords` and `exportDataset`.
import { createHmac } from "node:crypto";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseRpcError, type ExportFormat } from "@goodfetch/foxhound-integrations-core";
import {
  callFoxhoundRpc,
  fixForFoxhoundError,
  GoodfetchFoxhound,
  GoodfetchFoxhoundApi,
  GoodfetchFoxhoundNewRecordsTrigger,
  GoodfetchFoxhoundTrigger,
  mapCatalogErrorToN8n,
  parseCredentials,
  parseRpcErrorResponse,
  rangePageParams,
  readFoxhoundErrorMetadata,
  recordsAnswer,
  verifyStandardWebhookSignature,
} from "@goodfetch/n8n-nodes-foxhound";
import {
  NodeOperationError,
  type IDataObject,
  type INode,
  type IWebhookFunctions,
} from "n8n-workflow";
import { describe, expect, test } from "vitest";
import { execPnpmSync } from "../../../../sdks/typescript/collie-client/tests/helpers/pnpm.ts";
import {
  rpcErrorCases,
  webhookCases,
} from "../../../../test-support/typescript/tests/n8n-cases.ts";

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

describe("Foxhound Integration", { tags: ["hermetic", "story:11-1139"] }, () => {
  test.for(rpcErrorCases)("core $name", ({ body, status, expected }) => {
    expect(parseRpcError(body, status)).toMatchObject(expected);
  });

  test.for(rpcErrorCases)("n8n $name", ({ body, status, expected }) => {
    const error = parseRpcErrorResponse(body, status, TEST_NODE);
    expect(readFoxhoundErrorMetadata(error)).toMatchObject(expected);
  });

  test.for(webhookCases)("n8n checks Standard Webhooks $name", async ({ attempts, valid }) => {
    const accepted = await Promise.all(attempts.map(verifyStandardWebhookSignature));
    expect(accepted.includes(true)).toBe(valid);
  });
});

describe("@goodfetch/n8n-nodes-foxhound", () => {
  test(
    "passes official strict n8n-node lint with zero errors and zero warnings (zero runtime deps, verified-node cloud rules)",
    { tags: ["hermetic", "story:11-1139"] },
    () => {
      // `eslint-plugin-n8n-nodes-base` mocks filenames when `NODE_ENV=test` (Vitest).
      const lintEnv: NodeJS.ProcessEnv = { ...process.env };
      delete lintEnv["NODE_ENV"];
      const lintOutput = execPnpmSync(["--dir", N8N_PACKAGE_ROOT, "run", "lint"], {
        stdio: "pipe",
        encoding: "utf8",
        timeout: 60_000,
        env: lintEnv,
      });
      expect(lintOutput).not.toMatch(/\bwarning\b/i);

      const pkg = readJson(join(N8N_PACKAGE_ROOT, "package.json"));
      expect(pkg["dependencies"]).toBeUndefined();

      const creds = new GoodfetchFoxhoundApi();
      expect(creds.name).toBe("goodfetchFoxhoundApi");
      expect(creds.authenticate.properties.headers?.["Goodfetch-Product"]).toBe("foxhound");
      expect(creds.authenticate.properties.headers?.["Goodfetch-Form"]).toBe("catalog");

      const node = new GoodfetchFoxhound();
      expect(node.description.name).toBe("goodfetchFoxhound");
      expect(node.description.usableAsTool).toBe(true);

      const resourceProp = node.description.properties.find((p) => p.name === "resource");
      const resourceValues = (resourceProp?.options ?? []).map((opt) =>
        "value" in opt ? opt.value : undefined,
      );
      expect(resourceValues).toEqual(["dataset", "run"]);

      const formatProp = node.description.properties.find((p) => p.name === "format");
      const formatValues = (formatProp?.options ?? []).map((opt) =>
        "value" in opt ? opt.value : undefined,
      );
      expect(formatValues).toEqual([
        "arrow_ipc",
        "atom",
        "avro",
        "csv",
        "html_table",
        "json",
        "jsonl",
        "markdown",
        "parquet",
        "rss",
        "xlsx",
        "xml",
      ] satisfies ExportFormat[]);

      const compressionProp = node.description.properties.find((p) => p.name === "compression");
      const compressionValues = (compressionProp?.options ?? []).map((opt) =>
        "value" in opt ? opt.value : undefined,
      );
      expect(compressionValues).toEqual(["gzip", "none", "zstd"]);

      const trigger = new GoodfetchFoxhoundTrigger();
      expect(trigger.description.name).toBe("goodfetchFoxhoundTrigger");
    },
  );

  test(
    "maps every Error code in Foxhound's catalog to a NodeOperationError with code, group, and fix",
    { tags: ["hermetic", "story:11-1139"] },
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

  test.for([
    {
      name: "a refused token",
      status: 401,
      body: {
        jsonrpc: "2.0",
        id: null,
        error: {
          code: -32600,
          message: "unauthorized",
          data: { code: "invalid_request", retryable: false },
        },
      },
      expected: { code: "invalid_request", group: "refused" },
    },
    {
      name: "an unsupported protocol version",
      status: 400,
      body: {
        jsonrpc: "2.0",
        id: 1,
        error: {
          code: -32006,
          message: "protocol version 99.0 is not supported",
          data: { code: "protocol_version_unsupported", retryable: false },
        },
      },
      expected: { code: "protocol_version_unsupported", group: "unavailable" },
    },
  ])("reports $name to n8n", { tags: ["hermetic"] }, ({ body, status, expected }) => {
    const error = parseRpcErrorResponse(body, status, TEST_NODE);
    expect(error).toBeInstanceOf(NodeOperationError);
    const metadata = readFoxhoundErrorMetadata(error);
    expect(metadata).toMatchObject(expected);
    expect((metadata?.fix ?? "").length).toBeGreaterThan(0);
  });

  test(
    "n8n requests a capped page beginning at the first unread Record",
    { tags: ["hermetic", "story:11-1139"] },
    () => {
      expect(rangePageParams("r_1", "products", { from: 1001, to: 2500 }, TEST_NODE)).toEqual({
        run_id: "r_1",
        dataset: "products",
        after: 1000,
        through: 2500,
        limit: 1000,
      });
    },
  );

  test(
    "n8n returns the page's Records with the next unread number",
    { tags: ["hermetic", "story:11-1139"] },
    () => {
      const capped = recordsAnswer(
        "products",
        { from: 1001, to: 2500 },
        { records: [{ number: 1001 }, { number: 2000 }], through: 2500, next: 2000 },
      );
      expect(capped).toEqual({
        dataset: "products",
        from: 1001,
        to: 2000,
        records: [{ number: 1001 }, { number: 2000 }],
        next: 2001,
      });
    },
  );

  test(
    "n8n attaches an invalid Record range to the requesting node",
    { tags: ["hermetic", "story:11-1139"] },
    () => {
      let rangeError: unknown;
      try {
        rangePageParams("r_1", "products", { from: 5, to: 4 }, TEST_NODE);
      } catch (error) {
        rangeError = error;
      }
      expect(rangeError).toBeInstanceOf(NodeOperationError);
      expect(rangeError).toMatchObject({ node: { id: TEST_NODE.id } });
      expect(readFoxhoundErrorMetadata(rangeError)?.code).toBe("invalid_params");
    },
  );

  test(
    "notification trigger webhook fails closed without stored secret, verifies HMAC, and deduplicates",
    { tags: ["hermetic", "story:11-1139", "integration:n8n/notification"] },
    async () => {
      const trigger = new GoodfetchFoxhoundTrigger();
      const fakeSecret = `whsec_${Buffer.alloc(32, 0x42).toString("base64")}`;
      const staticData: IDataObject = { webhookSecret: fakeSecret };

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

      // Invalid signature is rejected (fires 0 times).
      const badRes = await trigger.webhook.call(makeWebhookCtx("v1,AAAA"));
      expect(badRes.workflowData).toBeUndefined();

      // First valid delivery fires once.
      const firstRes = await trigger.webhook.call(makeWebhookCtx(validSig));
      expect(firstRes.workflowData?.[0]?.length).toBe(1);

      // Duplicate delivery with same event_id does not fire a second time.
      const dupRes = await trigger.webhook.call(makeWebhookCtx(validSig));
      expect(dupRes.workflowData).toBeUndefined();
    },
  );

  test(
    "new-records trigger changes no engine configuration, verifies thin-webhook signatures fail-closed, and deduplicates on (run_id, dataset, from) across resumes",
    { tags: ["hermetic", "story:11-1140", "integration:n8n/new-records"] },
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

  test(
    "binds Foxhound product headers, fallback node, and product-specific error messages",
    { tags: ["hermetic", "story:11-1139"] },
    async () => {
      expect(fixForFoxhoundError("unauthorized", "refused")).toBe(
        "Verify the Foxhound Daemon HTTP listener Bearer token in your n8n credentials.",
      );
      expect(fixForFoxhoundError("protocol_version_unsupported", "unavailable")).toBe(
        "Upgrade `@goodfetch/n8n-nodes-foxhound` or the Foxhound Daemon so their protocol versions match.",
      );

      let credErr: unknown;
      try {
        parseCredentials({ baseUrl: "   " });
      } catch (error) {
        credErr = error;
      }
      expect(credErr).toBeInstanceOf(NodeOperationError);
      expect(credErr).toMatchObject({ node: { id: "goodfetch-foxhound" } });
      expect(readFoxhoundErrorMetadata(credErr)).toMatchObject({
        code: "invalid_credentials",
        group: "program",
        fix: "Set Base URL in your Goodfetch Foxhound API credentials (for example http://127.0.0.1:7801).",
      });

      const statusErr = parseRpcErrorResponse("bad gateway", 502, TEST_NODE);
      expect(statusErr.message).toContain("Foxhound Daemon HTTP listener returned status 502");
      expect(readFoxhoundErrorMetadata(statusErr)).toMatchObject({
        code: "unavailable",
        group: "unavailable",
        httpCode: "502",
      });

      let seenHeaders: IDataObject | undefined;
      let badResultErr: unknown;
      try {
        await callFoxhoundRpc({
          helpers: {
            httpRequest: async (req) => {
              seenHeaders = req.headers;
              return { statusCode: 200, body: { jsonrpc: "2.0", id: 1, result: "not-an-object" } };
            },
          },
          credentials: { baseUrl: "http://127.0.0.1:7801", token: "tok", protocolVersion: "0.1" },
          method: "run.progress",
          params: { run_id: "r_1" },
          node: TEST_NODE,
        });
      } catch (error) {
        badResultErr = error;
      }
      expect(seenHeaders?.["Goodfetch-Product"]).toBe("foxhound");
      expect(seenHeaders?.["Goodfetch-Form"]).toBe("catalog");
      expect(badResultErr).toBeInstanceOf(NodeOperationError);
      expect(badResultErr instanceof Error ? badResultErr.message : "").toContain(
        "Foxhound Daemon HTTP listener returned a non-object JSON-RPC result",
      );
      expect(readFoxhoundErrorMetadata(badResultErr)).toMatchObject({
        code: "engine_output_invalid",
        group: "internal",
        httpCode: "200",
      });
    },
  );
});
