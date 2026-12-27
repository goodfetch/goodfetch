// Unit tests for `@goodfetch/foxhound-integrations-core` (ADRs 0027, 0056, 0070,
// 0072, 0095; spec #611, issue 1524): generated-surface kept-off check, zero
// Foxhound dependencies, complete catalog Error code mapping table, and
// Standard Webhooks delivery verification.
import { createHmac } from "node:crypto";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, test } from "vitest";
import {
  INTEGRATION_ACTIONS,
  INTEGRATION_FORM,
  INTEGRATION_PRODUCT,
  INTEGRATION_TRIGGERS,
  IntegrationToolError,
  parseRecordsAvailablePayload,
  parseRpcError,
  rangePageParams,
  recordsAnswer,
  recordsAvailableDedupKey,
  KEPT_OFF_INTEGRATION_OPERATIONS,
  mapCatalogError,
  verifyNotificationDelivery,
  verifyRecordsAvailableDelivery,
} from "./index.ts";

const REPO_ROOT = resolve(fileURLToPath(new URL("../../../..", import.meta.url)));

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
  body: string | Uint8Array,
): string {
  const key = Buffer.from(secret.slice("whsec_".length), "base64");
  const digest = createHmac("sha256", key)
    .update(`${id}.${timestamp}.`)
    .update(body)
    .digest("base64");
  return `v1,${digest}`;
}

describe("@goodfetch/foxhound-integrations-core", () => {
  test(
    "announces form catalog and Product foxhound, exposes no kept-off entry, and depends on no Foxhound package",
    { tags: ["story:11-1139", "story:11-1145"] },
    () => {
      expect(INTEGRATION_PRODUCT).toBe("foxhound");
      expect(INTEGRATION_FORM).toBe("catalog");
      expect(INTEGRATION_ACTIONS.map((action) => action.id)).toEqual([
        "start-recipe",
        "start-catalog-run",
        "get-run-report",
        "get-run-progress",
        "start-crawl",
        "get-records",
        "export-dataset",
      ]);
      expect(INTEGRATION_TRIGGERS.map((trigger) => trigger.id)).toEqual([
        "notification",
        "new-records",
      ]);

      const keptOff = new Set(KEPT_OFF_INTEGRATION_OPERATIONS);
      for (const action of INTEGRATION_ACTIONS) {
        expect(keptOff.has(action.operation), `${action.operation} must not be kept-off`).toBe(
          false,
        );
      }
      expect(keptOff.has("notification.subscribe")).toBe(true);
      expect(keptOff.has("notification.unsubscribe")).toBe(true);

      const pkg = readJson(join(REPO_ROOT, "integrations", "foxhound", "core", "package.json"));
      const deps = pkg["dependencies"];
      const depNames =
        typeof deps === "object" && deps !== null && !Array.isArray(deps) ? Object.keys(deps) : [];
      for (const dep of depNames) {
        expect(dep.toLowerCase(), `Foxhound Integration must not depend on ${dep}`).not.toContain(
          "foxhound",
        );
      }
    },
  );

  test(
    "maps every Error code in Foxhound's catalog to code, group, and fix",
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
        const mapped = mapCatalogError({
          code: name,
          group,
          description: typeof description === "string" ? description : undefined,
        });
        expect(mapped.code).toBe(name);
        expect(mapped.group).toBe(group);
        expect(mapped.fix.length).toBeGreaterThan(0);
      }
    },
  );

  test(
    "verifies thin Standard Webhooks deliveries with the SDK helper and rejects bad signatures",
    { tags: ["story:11-1145"] },
    async () => {
      const fakeSecret = `whsec_${Buffer.alloc(32, 0x41).toString("base64")}`;
      const eventId = "evt_01JTESTINTEGRATION00000001";
      const signedAt = 1_760_000_000;
      const body = JSON.stringify({
        type: "notification.run_finished",
        timestamp: new Date(signedAt * 1000).toISOString(),
        format: "0.1",
        data: {
          event_id: eventId,
          event: "run_finished",
          run_id: "r_01JTESTRUN0000000000000001",
          schedule_id: null,
          product: "foxhound",
          link: null,
        },
      });
      const sig = signStandardWebhookV1(fakeSecret, eventId, signedAt, body);
      const headers = {
        "webhook-id": eventId,
        "webhook-timestamp": String(signedAt),
        "webhook-signature": sig,
      };

      const verified = await verifyNotificationDelivery(body, headers, fakeSecret, {
        at: new Date(signedAt * 1000),
      });
      expect(verified.type).toBe("notification.run_finished");

      await expect(
        verifyNotificationDelivery(
          body,
          { ...headers, "webhook-signature": "v1,AAAA" },
          fakeSecret,
          {
            at: new Date(signedAt * 1000),
          },
        ),
      ).rejects.toThrow("signature");
    },
  );

  test(
    "parses refused token, protocol version, and not_in_product JSON-RPC errors with fix",
    { tags: ["story:11-1139"] },
    () => {
      const versionErr = parseRpcError(
        {
          jsonrpc: "2.0",
          id: 1,
          error: {
            code: -32006,
            message: "protocol version 99.0 is not supported",
            data: {
              code: "protocol_version_unsupported",
              retryable: false,
            },
          },
        },
        400,
      );
      expect(versionErr).toBeInstanceOf(IntegrationToolError);
      expect(versionErr.code).toBe("protocol_version_unsupported");
      expect(versionErr.group).toBe("unavailable");
      expect(versionErr.fix.length).toBeGreaterThan(0);

      const authErr = parseRpcError(
        {
          jsonrpc: "2.0",
          id: null,
          error: {
            code: -32600,
            message: "unauthorized",
            data: { code: "invalid_request", retryable: false },
          },
        },
        401,
      );
      expect(authErr.code).toBe("invalid_request");
      expect(authErr.group).toBe("refused");
      expect(authErr.fix.length).toBeGreaterThan(0);

      const productErr = parseRpcError(
        {
          jsonrpc: "2.0",
          id: 1,
          error: {
            code: -32006,
            message: "Foxhound operation on Collie engine",
            data: { code: "not_in_product", retryable: false },
          },
        },
        400,
      );
      expect(productErr.code).toBe("not_in_product");
      expect(productErr.group).toBe("unavailable");
      expect(productErr.fix.length).toBeGreaterThan(0);
    },
  );

  test(
    "dataset.page omits the cursor when reading from the first Record",
    { tags: ["story:11-1139"] },
    () => {
      expect(rangePageParams("r_1", "products", { from: 1, to: 10 })).toEqual({
        run_id: "r_1",
        dataset: "products",
        through: 10,
        limit: 10,
      });
    },
  );

  test(
    "dataset.page caps the page at 1,000 Records and keeps the requested upper bound",
    { tags: ["story:11-1139"] },
    () => {
      expect(rangePageParams("r_1", "products", { from: 501, to: 5000 })).toEqual({
        run_id: "r_1",
        dataset: "products",
        after: 500,
        through: 5000,
        limit: 1000,
      });
    },
  );

  test.for([
    { from: 0, to: 1 },
    { from: 3, to: 2 },
    { from: 1.5, to: 2 },
    { from: 1, to: Number.MAX_SAFE_INTEGER + 1 },
  ])("rejects the Record range $from to $to", { tags: ["story:11-1139"] }, (range) => {
    let rangeError: unknown;
    try {
      rangePageParams("r_1", "products", range);
    } catch (error) {
      rangeError = error;
    }
    expect(rangeError).toBeInstanceOf(IntegrationToolError);
    expect(rangeError).toMatchObject({ code: "invalid_params" });
  });

  test.for([
    {
      name: "more Records",
      page: { records: [{ number: 501 }, { number: 1500 }], next: 1500 },
      to: 1500,
      next: 1501,
    },
    {
      name: "range exhausted",
      page: { records: [{ number: 5000 }], next: 5000 },
      to: 5000,
      next: null,
    },
    { name: "no cursor", page: { records: [{ number: 1500 }] }, to: 1500, next: null },
    { name: "empty page", page: { records: [], next: 900 }, to: 5000, next: null },
  ])("get-records continuation with $name", { tags: ["story:11-1139"] }, ({ page, to, next }) => {
    expect(recordsAnswer("products", { from: 501, to: 5000 }, page)).toMatchObject({ to, next });
  });

  const committedRange = {
    type: "records.available",
    run_id: "r_1",
    dataset: "products",
    from: 2,
    to: 5,
    count: 3,
    fetch_url: "/records",
  };
  test.for([
    {
      name: "ignores an invalid optional epoch on a direct payload",
      input: { ...committedRange, run_epoch: 1.5 },
      expected: committedRange,
    },
    {
      name: "rejects a reversed range in the Sink envelope",
      input: { data: { ...committedRange, to: 1 } },
      expected: undefined,
    },
    {
      name: "rejects an empty range",
      input: { ...committedRange, count: 0 },
      expected: undefined,
    },
    {
      name: "rejects a missing fetch URL",
      input: { ...committedRange, fetch_url: "" },
      expected: undefined,
    },
  ])("records.available $name", { tags: ["story:11-1140"] }, ({ input, expected }) => {
    expect(parseRecordsAvailablePayload(input)).toStrictEqual(expected);
  });

  test(
    "verifies signed records.available thin-webhook deliveries and deduplicates on (run_id, dataset, from)",
    { tags: ["story:11-1140"] },
    async () => {
      const fakeSecret = `whsec_${Buffer.alloc(32, 0x42).toString("base64")}`;
      const signedAt = 1_760_000_000;
      const body = JSON.stringify({
        run_epoch: 1,
        data: {
          type: "records.available",
          run_id: "r_01JTHINWEBHOOK000000000001",
          dataset: "products",
          from: 1,
          to: 25,
          count: 25,
          fetch_url:
            "http://127.0.0.1:7801/v1/runs/r_01JTHINWEBHOOK000000000001/datasets/products/records?from=1&to=25",
        },
      });
      const id = "r_01JTHINWEBHOOK000000000001/hooks/products/1-25";
      const headers = {
        "webhook-id": id,
        "webhook-timestamp": String(signedAt),
        "webhook-signature": signStandardWebhookV1(fakeSecret, id, signedAt, body),
      };

      const verified = await verifyRecordsAvailableDelivery(body, headers, fakeSecret, {
        at: new Date(signedAt * 1000),
      });
      expect(verified).toEqual({
        type: "records.available",
        run_id: "r_01JTHINWEBHOOK000000000001",
        dataset: "products",
        from: 1,
        to: 25,
        count: 25,
        fetch_url:
          "http://127.0.0.1:7801/v1/runs/r_01JTHINWEBHOOK000000000001/datasets/products/records?from=1&to=25",
        run_epoch: 1,
      });
      expect(recordsAvailableDedupKey(verified)).toBe(
        "r_01JTHINWEBHOOK000000000001\u0000products\u00001",
      );
      expect(recordsAvailableDedupKey(verified)).not.toBe(
        recordsAvailableDedupKey({
          run_id: "r_01JTHINWEBHOOK000000000001",
          dataset: "products",
          from: 26,
        }),
      );

      await expect(
        verifyRecordsAvailableDelivery(
          body,
          { ...headers, "webhook-signature": "v1,AAAA" },
          fakeSecret,
          { at: new Date(signedAt * 1000) },
        ),
      ).rejects.toThrow("signature");

      // Empty `whsec_` secret, unprefixed secret, lax timestamp, and invalid UTF-8 all fail closed.
      await expect(
        verifyRecordsAvailableDelivery(body, headers, "whsec_", {
          at: new Date(signedAt * 1000),
        }),
      ).rejects.toThrow("key");
      await expect(
        verifyRecordsAvailableDelivery(body, headers, Buffer.alloc(32, 0x42).toString("base64"), {
          at: new Date(signedAt * 1000),
        }),
      ).rejects.toThrow("key");
      await expect(
        verifyRecordsAvailableDelivery(
          body,
          { ...headers, "webhook-timestamp": `${signedAt}.5` },
          fakeSecret,
          { at: new Date(signedAt * 1000) },
        ),
      ).rejects.toThrow("timestamp");
      const invalidUtf8 = new Uint8Array([0xff, 0xfe]);
      await expect(
        verifyRecordsAvailableDelivery(invalidUtf8, headers, fakeSecret, {
          at: new Date(signedAt * 1000),
        }),
      ).rejects.toThrow("signature");
      const signedInvalidUtf8Headers = {
        ...headers,
        "webhook-signature": signStandardWebhookV1(fakeSecret, id, signedAt, invalidUtf8),
      };
      await expect(
        verifyRecordsAvailableDelivery(invalidUtf8, signedInvalidUtf8Headers, fakeSecret, {
          at: new Date(signedAt * 1000),
        }),
      ).rejects.toThrow("UTF-8");

      // Ed25519 `v2a` (`whpk_`) verification succeeds with endpoint and rejects wrong endpoint.
      const pair = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]);
      const rawPub = new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey));
      const whpk = `whpk_${Buffer.from(rawPub).toString("base64")}`;
      const endpoint = "ep_foxhound_1";
      const v2aDigest = new Uint8Array(
        await crypto.subtle.digest(
          "SHA-256",
          new TextEncoder().encode(`${endpoint}.${id}.${signedAt}.${body}`),
        ),
      );
      const v2aSig = new Uint8Array(
        await crypto.subtle.sign("Ed25519", pair.privateKey, v2aDigest),
      );
      const v2aHeaders = {
        ...headers,
        "webhook-signature": `v2a,${Buffer.from(v2aSig).toString("base64")}`,
      };
      const verifiedV2a = await verifyRecordsAvailableDelivery(body, v2aHeaders, whpk, {
        at: new Date(signedAt * 1000),
        endpoint,
      });
      expect(verifiedV2a.run_id).toBe("r_01JTHINWEBHOOK000000000001");
      await expect(
        verifyRecordsAvailableDelivery(body, v2aHeaders, whpk, {
          at: new Date(signedAt * 1000),
          endpoint: "wrong_ep",
        }),
      ).rejects.toThrow("signature");
    },
  );
});
