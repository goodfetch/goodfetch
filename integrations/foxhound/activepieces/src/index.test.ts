// Unit tests for Activepieces piece `goodfetch-foxhound` (ADRs 0027, 0070, 0072,
// 0090, 0095; spec #611, issue 1524): official `@activepieces/pieces-framework`
// `Piece` validation, export format & compression metadata, complete Foxhound
// catalog Error code mapping with `fix`, and fail-closed `notification` and
// `new-records` trigger verification + single-fire deduplication (no stub HTTP
// RPC server; live Daemon & Scripted engine RPC tests live in
// `tests/integration.test.ts`).
import { createHmac } from "node:crypto";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  createMockActionContext,
  Piece,
  type Store,
  type TriggerHookContext,
  type TestOrRunHookContext,
  type TriggerStrategy,
} from "@activepieces/pieces-framework";
import { describe, expect, test } from "vitest";
import { lintActivepiecesPiece } from "../scripts/activepieces-lint.ts";
import {
  ActivepiecesFoxhoundError,
  exportDatasetAction,
  getRunProgressAction,
  goodfetchFoxhoundAuth,
  goodfetchFoxhoundPiece,
  mapCatalogErrorToActivepieces,
  newRecordsTrigger,
  notificationTrigger,
} from "./index.ts";

const PACKAGE_ROOT = resolve(fileURLToPath(new URL("..", import.meta.url)));
const REPO_ROOT = resolve(PACKAGE_ROOT, "../../..");

function readJson(path: string): Record<string, unknown> {
  const parsed: unknown = JSON.parse(readFileSync(path, "utf8"));
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new TypeError(`expected JSON object at ${path}`);
  }
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(parsed)) {
    out[k] = v;
  }
  return out;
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

type FoxhoundActionAuth = Parameters<typeof getRunProgressAction.run>[0]["auth"];

function makeAuth(
  baseUrl: string,
  token = "test-token-0000",
  protocolVersion = "0.1",
): FoxhoundActionAuth {
  return {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- Activepieces AppConnectionType enum string literal.
    type: "CUSTOM_AUTH" as FoxhoundActionAuth["type"],
    props: { baseUrl, token, protocolVersion },
  };
}

function makeTriggerRunContext(params: {
  readonly baseUrl: string;
  readonly channel: string;
  readonly events?: string[] | undefined;
  readonly store: Store;
  readonly body: unknown;
  readonly rawBody: string;
  readonly headers: Record<string, string>;
}): TestOrRunHookContext<
  typeof goodfetchFoxhoundAuth,
  typeof notificationTrigger.props,
  TriggerStrategy.WEBHOOK
> {
  const base = createMockActionContext({
    propsValue: {
      channel: params.channel,
      events: params.events ?? ["run_finished"],
    },
  });
  return {
    ...base,
    auth: makeAuth(params.baseUrl),
    propsValue: {
      channel: params.channel,
      events: params.events ?? ["run_finished"],
    },
    store: params.store,
    webhookUrl: "https://hooks.example.com/ap-trigger",
    payload: {
      body: params.body,
      rawBody: params.rawBody,
      headers: params.headers,
      queryParams: {},
    },
  };
}

describe("goodfetch-foxhound (Activepieces piece)", () => {
  test(
    "is an official @activepieces/pieces-framework Piece passing lint with all seven actions, all 12 export formats + compression, and both triggers",
    { tags: ["story:11-1139"] },
    () => {
      const lint = lintActivepiecesPiece(PACKAGE_ROOT);
      expect(lint.violations).toEqual([]);
      expect(lint.ok).toBe(true);
      expect(goodfetchFoxhoundPiece).toBeInstanceOf(Piece);
      expect(Object.keys(goodfetchFoxhoundPiece.actions())).toEqual([
        "start-recipe",
        "start-catalog-run",
        "get-run-report",
        "get-run-progress",
        "start-crawl",
        "get-records",
        "export-dataset",
      ]);
      expect(Object.keys(goodfetchFoxhoundPiece.triggers())).toEqual([
        "notification",
        "new-records",
      ]);
      expect(exportDatasetAction.props.format.options.options.map((o) => o.value)).toEqual([
        "jsonl",
        "json",
        "csv",
        "xlsx",
        "html_table",
        "markdown",
        "xml",
        "parquet",
        "avro",
        "arrow_ipc",
        "rss",
        "atom",
      ]);
      expect(exportDatasetAction.props.compression.options.options.map((o) => o.value)).toEqual([
        "none",
        "gzip",
        "zstd",
      ]);
    },
  );

  test(
    "maps every Error code in Foxhound's catalog to an Activepieces error with code, group, and fix",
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
        const mapped = mapCatalogErrorToActivepieces({
          code: name,
          group,
          description: typeof description === "string" ? description : undefined,
        });
        expect(mapped).toBeInstanceOf(ActivepiecesFoxhoundError);
        expect(mapped.code).toBe(name);
        expect(mapped.group).toBe(group);
        expect(mapped.fix.length).toBeGreaterThan(0);
      }
    },
  );

  test(
    "notification trigger fails closed when secret is missing, verifies HMAC, and deduplicates",
    { tags: ["story:11-1139", "integration:activepieces/notification"] },
    async () => {
      const fakeSecret = `whsec_${Buffer.alloc(32, 0x43).toString("base64")}`;
      const baseUrl = "http://127.0.0.1:7801";
      const now = Math.floor(Date.now() / 1000);
      const eventId = "evt_01JAPTRIGGER00000000000001";
      const body = {
        type: "notification.run_finished",
        timestamp: new Date(now * 1000).toISOString(),
        format: "0.1",
        data: {
          event_id: eventId,
          event: "run_finished",
          run_id: "r_01JAPRUN000000000000000001",
          schedule_id: null,
          product: "foxhound",
          link: null,
        },
      };
      const rawBody = JSON.stringify(body);
      const sig = signStandardWebhookV1(fakeSecret, eventId, now, rawBody);

      // S2: missing stored secret MUST fail closed (reject delivery).
      const emptyStore = createMemoryStore();
      const rejectedWithoutSecret = await notificationTrigger.run(
        makeTriggerRunContext({
          baseUrl,
          channel: "ap-ch-1",
          store: emptyStore,
          body,
          rawBody,
          headers: {
            "webhook-id": eventId,
            "webhook-timestamp": String(now),
            "webhook-signature": sig,
          },
        }),
      );
      expect(rejectedWithoutSecret).toEqual([]);

      const store = createMemoryStore();
      await store.put("goodfetch_foxhound_secret", fakeSecret);

      // Bad signature is rejected (0 items).
      const badItems = await notificationTrigger.run(
        makeTriggerRunContext({
          baseUrl,
          channel: "ap-ch-1",
          store,
          body,
          rawBody,
          headers: {
            "webhook-id": eventId,
            "webhook-timestamp": String(now),
            "webhook-signature": "v1,AAAA",
          },
        }),
      );
      expect(badItems).toEqual([]);

      // First valid delivery fires once.
      const firstItems = await notificationTrigger.run(
        makeTriggerRunContext({
          baseUrl,
          channel: "ap-ch-1",
          store,
          body,
          rawBody,
          headers: {
            "webhook-id": eventId,
            "webhook-timestamp": String(now),
            "webhook-signature": sig,
          },
        }),
      );
      expect(firstItems.length).toBe(1);

      // Duplicate delivery with same event_id does not fire again.
      const dupItems = await notificationTrigger.run(
        makeTriggerRunContext({
          baseUrl,
          channel: "ap-ch-1",
          store,
          body,
          rawBody,
          headers: {
            "webhook-id": eventId,
            "webhook-timestamp": String(now),
            "webhook-signature": sig,
          },
        }),
      );
      expect(dupItems).toEqual([]);
    },
  );

  test(
    "new-records trigger changes no engine configuration on enable/disable, verifies thin-webhook signatures fail-closed, and deduplicates on (run_id, dataset, from) across resumes",
    { tags: ["story:11-1140", "integration:activepieces/new-records"] },
    async () => {
      const auth = makeAuth("http://127.0.0.1:1");
      const store = createMemoryStore();
      const secret = `whsec_${Buffer.alloc(32, 0x46).toString("base64")}`;
      const hookCtx: TriggerHookContext<
        typeof goodfetchFoxhoundAuth,
        typeof newRecordsTrigger.props,
        TriggerStrategy.WEBHOOK
      > = {
        ...createMockActionContext({
          propsValue: { signingSecret: secret, dataset: "products" },
        }),
        auth,
        propsValue: { instructions: undefined, signingSecret: secret, dataset: "products" },
        store,
        webhookUrl: "https://ap.example.test/hooks/new-records",
        payload: { body: {}, headers: {}, queryParams: {} },
      };

      // Enable & disable succeed without contacting any Daemon (port 1 is unreachable).
      await newRecordsTrigger.onEnable(hookCtx);
      await newRecordsTrigger.onDisable(hookCtx);

      const now = Math.floor(Date.now() / 1000);
      const makeRunCtx = (
        runEpoch: number,
        webhookId: string,
        from: number,
        to: number,
        overrideSecret?: string,
        overrideSig?: string,
        datasetFilter?: string,
      ): TestOrRunHookContext<
        typeof goodfetchFoxhoundAuth,
        typeof newRecordsTrigger.props,
        TriggerStrategy.WEBHOOK
      > => {
        const body = {
          run_epoch: runEpoch,
          data: {
            type: "records.available",
            run_id: "r_ap_resume_1",
            dataset: "products",
            from,
            to,
            count: to - from + 1,
            fetch_url: `http://127.0.0.1:7801/v1/runs/r_ap_resume_1/datasets/products/records?from=${from}&to=${to}`,
          },
        };
        const rawBody = JSON.stringify(body);
        return {
          ...createMockActionContext({
            propsValue: {
              signingSecret: overrideSecret ?? secret,
              dataset: datasetFilter,
            },
          }),
          auth,
          propsValue: {
            instructions: undefined,
            signingSecret: overrideSecret ?? secret,
            dataset: datasetFilter,
          },
          store,
          webhookUrl: "https://ap.example.test/hooks/new-records",
          payload: {
            body,
            rawBody,
            headers: {
              "webhook-id": webhookId,
              "webhook-timestamp": String(now),
              "webhook-signature":
                overrideSig ?? signStandardWebhookV1(secret, webhookId, now, rawBody),
            },
            queryParams: {},
          },
        };
      };

      // Fail closed when secret is missing or signature is invalid.
      expect(await newRecordsTrigger.run(makeRunCtx(1, "d1", 1, 5, ""))).toEqual([]);
      expect(await newRecordsTrigger.run(makeRunCtx(1, "d1", 1, 5, secret, "v1,AAAA"))).toEqual([]);

      // Dataset filter skips non-matching datasets.
      expect(
        await newRecordsTrigger.run(makeRunCtx(1, "d1", 1, 5, secret, undefined, "other")),
      ).toEqual([]);

      // Valid delivery fires once.
      const first = await newRecordsTrigger.run(
        makeRunCtx(1, "r_ap_resume_1/hooks/products/1-5", 1, 5, secret, undefined, "products"),
      );
      expect(first).toHaveLength(1);
      expect(first[0]).toMatchObject({
        type: "records.available",
        run_id: "r_ap_resume_1",
        dataset: "products",
        from: 1,
        to: 5,
        count: 5,
      });

      // Resumed Run (`run_epoch = 2`, new webhook-id) re-delivering same (run_id, dataset, from) never fires twice.
      const dup = await newRecordsTrigger.run(
        makeRunCtx(2, "r_ap_resume_1/hooks/products/1-7-resumed", 1, 7),
      );
      expect(dup).toEqual([]);

      // Next range (`from = 6`) fires cleanly.
      const next = await newRecordsTrigger.run(
        makeRunCtx(2, "r_ap_resume_1/hooks/products/6-10", 6, 10),
      );
      expect(next).toHaveLength(1);
      expect(next[0]).toMatchObject({ from: 6, to: 10 });
    },
  );
});
