// Unit tests for the TypeScript lending helpers `lendToPlaywright` and
// `lendToPuppeteer` (ADRs 0078, 0089, 0099; issue #1325): verifies safe connect
// options (`noDefaults: true` / `defaultViewport: null`), token delivery in
// headers (never URL), Puppeteer `wsOptions.headers` vs legacy top-level
// `headers` shape selection and caching, idempotent close / `await using` /
// browser-close attach teardown without closing the browser, and cleanup on
// connect failure.
import { describe, expect, test } from "vitest";
import { ClientConnection } from "./client-connection.ts";
import { isRecord } from "./framing.ts";
import {
  CapabilityUnavailableError,
  SessionReservedError,
  collieErrorClasses,
} from "./generated/errors.ts";
import { collieOperationNames } from "./generated/operations.ts";
import {
  lendToPlaywright,
  lendToPuppeteer,
  type PlaywrightBrowser,
  type PlaywrightChromium,
  type PuppeteerBrowser,
  type PuppeteerLauncher,
  type PuppeteerLegacyConnectOptions,
  type PuppeteerWsConnectOptions,
} from "./lending.ts";
import type { Transport } from "./rpc.ts";

const CANARY_TOKEN = "lend-helper-canary-3d9a8c1f4b2e";
const LEND_URL = "ws://127.0.0.1:49152/devtools/browser/page-1.lend-1";

function scriptedTransport(
  answers: Readonly<Record<string, unknown>> | ((method: string, count: number) => unknown),
): {
  readonly transport: Transport;
  readonly methods: string[];
} {
  const methods: string[] = [];
  const counts = new Map<string, number>();
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
  let buffer = "";

  const readable = new ReadableStream<Uint8Array>({
    start(ctrl) {
      controller = ctrl;
    },
  });

  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      buffer += decoder.decode(chunk, { stream: true });
      const lines = buffer.split("\n");
      buffer = lines.pop() ?? "";
      for (const line of lines) {
        if (line.trim() === "") continue;
        const parsed: unknown = JSON.parse(line);
        if (!isRecord(parsed) || typeof parsed["method"] !== "string") continue;
        const method = parsed["method"];
        const seen = (counts.get(method) ?? 0) + 1;
        counts.set(method, seen);
        methods.push(method);
        const id = parsed["id"];
        if (typeof id !== "number" && typeof id !== "string") continue;
        if (method === "hello") {
          const result = {
            protocol_version: "0.1",
            product: "collie",
            product_version: "0.0.0",
            engine_instance: "lend-helper-unit",
          };
          controller?.enqueue(
            encoder.encode(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`),
          );
          continue;
        }
        const raw = typeof answers === "function" ? answers(method, seen) : (answers[method] ?? {});
        if (isRecord(raw) && "__rpcError" in raw) {
          controller?.enqueue(
            encoder.encode(`${JSON.stringify({ jsonrpc: "2.0", id, error: raw["__rpcError"] })}\n`),
          );
        } else {
          controller?.enqueue(
            encoder.encode(`${JSON.stringify({ jsonrpc: "2.0", id, result: raw })}\n`),
          );
        }
      }
    },
    close() {
      controller?.close();
    },
  });

  return { transport: { readable, writable }, methods };
}

function defaultAnswers(): Record<string, unknown> {
  return {
    "run.start": { run_id: "run-lend-helper", lifecycle: "running", started_as: "new" },
    "run.new_page": { page_id: "page-1", session_id: "session-1" },
    "page.lend": {
      cdp_endpoint_id: "page-1.lend-1",
      url: LEND_URL,
      headers: { Authorization: `Bearer ${CANARY_TOKEN}` },
    },
    "cdp_endpoint.close": {},
    "run.stop": { run_id: "run-lend-helper", lifecycle: "stopped" },
  };
}

async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("expected promise to reject");
}

interface FakePlaywrightPage extends AsyncDisposable {
  readonly kind: "pw-page";
  rawPageCloseCalls: number;
  close(): Promise<void>;
}

function makePlaywrightFake(options?: {
  readonly emptyPages?: boolean;
  readonly failConnect?: Error;
}) {
  const connectCalls: {
    readonly endpointURL: string;
    readonly options: { readonly headers: Record<string, string>; readonly noDefaults: boolean };
  }[] = [];
  let browserCloseCalls = 0;
  let disconnectListener: (() => void) | undefined;
  let rawPage: FakePlaywrightPage | undefined;
  let browserRef: PlaywrightBrowser<FakePlaywrightPage> | undefined;

  const chromium: PlaywrightChromium<FakePlaywrightPage> = {
    async connectOverCDP(endpointURL, opts) {
      connectCalls.push({ endpointURL, options: { ...opts, headers: { ...opts.headers } } });
      if (options?.failConnect !== undefined) {
        throw options.failConnect;
      }
      const page: FakePlaywrightPage = {
        kind: "pw-page",
        rawPageCloseCalls: 0,
        async close() {
          page.rawPageCloseCalls += 1;
        },
        async [Symbol.asyncDispose]() {
          await this.close();
        },
      };
      rawPage = page;
      const pages = options?.emptyPages === true ? [] : [page];
      const browser: PlaywrightBrowser<FakePlaywrightPage> = {
        contexts: () => [{ pages: () => pages }],
        async close() {
          browserCloseCalls += 1;
        },
        on(event, listener) {
          if (event === "disconnected") {
            disconnectListener = listener;
          }
          return browser;
        },
      };
      browserRef = browser;
      return browser;
    },
  };

  return {
    chromium,
    connectCalls,
    get browserCloseCalls() {
      return browserCloseCalls;
    },
    get rawPage() {
      return rawPage;
    },
    get browser() {
      return browserRef;
    },
    emitDisconnected() {
      disconnectListener?.();
    },
  };
}

interface FakePuppeteerPage extends AsyncDisposable {
  readonly kind: "pptr-page";
  rawPageCloseCalls: number;
  close(): Promise<void>;
}

function makePuppeteerFake(mode: "wsOptions" | "legacyHeaders" | "wsOptionsFailsAfterRead") {
  const connectCalls: Record<string, unknown>[] = [];
  let browserCloseCalls = 0;
  let browserDisconnectCalls = 0;
  let disconnectListener: (() => void) | undefined;
  let rawPage: FakePuppeteerPage | undefined;
  let browserRef: PuppeteerBrowser<FakePuppeteerPage> | undefined;

  const launcher: PuppeteerLauncher<FakePuppeteerPage> = {
    async connect(
      rawOptions: PuppeteerWsConnectOptions | PuppeteerLegacyConnectOptions,
    ): Promise<PuppeteerBrowser<FakePuppeteerPage>> {
      // Simulate Puppeteer's shallow spread in Puppeteer.prototype.connect({ ...options }).
      const spread = { ...rawOptions };
      const snapshot: Record<string, unknown> = {
        browserWSEndpoint: spread.browserWSEndpoint,
        defaultViewport: spread.defaultViewport,
        hasTopLevelHeaders: "headers" in spread,
        hasWsOptions: "wsOptions" in spread,
      };
      let authHeader: string | undefined;
      if (mode === "wsOptions" || mode === "wsOptionsFailsAfterRead") {
        const wsHeaders = "wsOptions" in spread ? spread.wsOptions.headers : undefined;
        snapshot["wsOptionsHeaders"] = wsHeaders === undefined ? undefined : { ...wsHeaders };
        authHeader = wsHeaders?.["Authorization"];
        connectCalls.push(snapshot);
        if (mode === "wsOptionsFailsAfterRead") {
          throw new Error("ECONNREFUSED");
        }
      } else {
        // Legacy Puppeteer (<25.10): reads ONLY top-level `headers`, ignoring `wsOptions`.
        const topHeaders = "headers" in spread ? spread.headers : undefined;
        snapshot["topLevelHeaders"] = topHeaders === undefined ? undefined : { ...topHeaders };
        authHeader = topHeaders?.["Authorization"];
        connectCalls.push(snapshot);
      }

      if (authHeader !== `Bearer ${CANARY_TOKEN}`) {
        throw new Error("Unexpected server response: 401");
      }

      const page: FakePuppeteerPage = {
        kind: "pptr-page",
        rawPageCloseCalls: 0,
        async close() {
          page.rawPageCloseCalls += 1;
        },
        async [Symbol.asyncDispose]() {
          await this.close();
        },
      };
      rawPage = page;
      const browser: PuppeteerBrowser<FakePuppeteerPage> = {
        pages: async () => [page],
        async close() {
          browserCloseCalls += 1;
          await this.disconnect?.();
        },
        async disconnect() {
          browserDisconnectCalls += 1;
        },
        on(event, listener) {
          if (event === "disconnected") {
            disconnectListener = listener;
          }
          return browser;
        },
      };
      browserRef = browser;
      return browser;
    },
  };

  return {
    launcher,
    connectCalls,
    get browserCloseCalls() {
      return browserCloseCalls;
    },
    get browserDisconnectCalls() {
      return browserDisconnectCalls;
    },
    get rawPage() {
      return rawPage;
    },
    get browser() {
      return browserRef;
    },
    emitDisconnected() {
      disconnectListener?.();
    },
  };
}

describe("lendToPlaywright", () => {
  test("connects with noDefaults: true and header token, returns lent page, and closes attach without closing the lent tab", async () => {
    const { transport, methods } = scriptedTransport(defaultAnswers());
    const connection = await ClientConnection.open({
      transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
    });
    try {
      const run = await connection.start();
      const page = await run.newPage();
      const fake = makePlaywrightFake();

      const pwPage = await lendToPlaywright(page, fake.chromium);
      expect(pwPage).toBe(fake.rawPage);
      expect(fake.connectCalls).toEqual([
        {
          endpointURL: LEND_URL,
          options: {
            headers: { Authorization: `Bearer ${CANARY_TOKEN}` },
            noDefaults: true,
          },
        },
      ]);

      // Closing the returned page ends the attach (browser.close + cdp_endpoint.close)
      // idempotently without calling Playwright's raw page close (which would kill Collie's tab).
      await pwPage.close();
      await pwPage.close();
      await fake.browser?.close();
      expect(pwPage.rawPageCloseCalls).toBe(0);
      expect(fake.browserCloseCalls).toBe(1);
      expect(methods.filter((m) => m === "cdp_endpoint.close")).toHaveLength(1);

      // Scoped `await using` ends the attach cleanly too.
      {
        await using scoped = await lendToPlaywright(page, fake.chromium);
        expect(scoped.kind).toBe("pw-page");
      }
      expect(fake.browserCloseCalls).toBe(2);
      expect(methods.filter((m) => m === "cdp_endpoint.close")).toHaveLength(2);
    } finally {
      await connection.close();
    }
  });

  test("closes the endpoint if connectOverCDP fails or exposes no lent page", async () => {
    const { transport, methods } = scriptedTransport(defaultAnswers());
    const connection = await ClientConnection.open({
      transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
    });
    try {
      const run = await connection.start();
      const page = await run.newPage();

      const failFake = makePlaywrightFake({ failConnect: new Error("connect failed") });
      const err1 = await failure(lendToPlaywright(page, failFake.chromium));
      expect(err1).toBeInstanceOf(Error);
      expect(err1 instanceof Error ? err1.message : "").toContain("connect failed");
      expect(methods.filter((m) => m === "cdp_endpoint.close")).toHaveLength(1);

      const emptyFake = makePlaywrightFake({ emptyPages: true });
      const err2 = await failure(lendToPlaywright(page, emptyFake.chromium));
      expect(err2).toBeInstanceOf(Error);
      expect(emptyFake.browserCloseCalls).toBe(1);
      expect(methods.filter((m) => m === "cdp_endpoint.close")).toHaveLength(2);
    } finally {
      await connection.close();
    }
  });

  test("propagates SessionReservedError and CapabilityUnavailableError from page.lend()", async () => {
    const { transport } = scriptedTransport((method, count) => {
      if (method === "run.start") {
        return { run_id: "run-err", lifecycle: "running", started_as: "new" };
      }
      if (method === "run.new_page") {
        return { page_id: "page-err", session_id: "session-err" };
      }
      if (method === "page.lend" && count === 1) {
        return {
          __rpcError: {
            code: -32000,
            message: "session reserved",
            data: {
              code: "session_reserved",
              group: "refused",
              retryable: false,
              details: { session_id: "session-err" },
            },
          },
        };
      }
      if (method === "page.lend" && count === 2) {
        return {
          __rpcError: {
            code: -32000,
            message: "firefox cannot lend",
            data: {
              code: "capability_unavailable",
              group: "unavailable",
              retryable: false,
              details: { key: "page.lend", layer: "run", kind: "firefox" },
            },
          },
        };
      }
      return {};
    });
    const connection = await ClientConnection.open({
      transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
    });
    try {
      const run = await connection.start();
      const page = await run.newPage();
      const fake = makePlaywrightFake();

      expect(await failure(lendToPlaywright(page, fake.chromium))).toBeInstanceOf(
        SessionReservedError,
      );
      expect(await failure(lendToPlaywright(page, fake.chromium))).toBeInstanceOf(
        CapabilityUnavailableError,
      );
      expect(fake.connectCalls).toHaveLength(0);
    } finally {
      await connection.close();
    }
  });
});

describe("lendToPuppeteer", () => {
  test("sends token via wsOptions.headers when accepted (without top-level headers) and ends attach cleanly", async () => {
    const { transport, methods } = scriptedTransport(defaultAnswers());
    const connection = await ClientConnection.open({
      transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
    });
    try {
      const run = await connection.start();
      const page = await run.newPage();
      const fake = makePuppeteerFake("wsOptions");

      const pptrPage = await lendToPuppeteer(page, fake.launcher);
      expect(pptrPage).toBe(fake.rawPage);
      expect(fake.connectCalls).toEqual([
        {
          browserWSEndpoint: LEND_URL,
          defaultViewport: null,
          hasTopLevelHeaders: false,
          hasWsOptions: true,
          wsOptionsHeaders: { Authorization: `Bearer ${CANARY_TOKEN}` },
        },
      ]);

      await pptrPage.close();
      await pptrPage.close();
      expect(pptrPage.rawPageCloseCalls).toBe(0);
      expect(fake.browserCloseCalls).toBe(1);
      expect(fake.browserDisconnectCalls).toBe(1);
      expect(methods.filter((m) => m === "cdp_endpoint.close")).toHaveLength(1);

      // Direct browser.disconnect() also closes the endpoint idempotently.
      const pptrPage2 = await lendToPuppeteer(page, fake.launcher);
      await fake.browser?.disconnect?.();
      await pptrPage2.close();
      expect(methods.filter((m) => m === "cdp_endpoint.close")).toHaveLength(2);
    } finally {
      await connection.close();
    }
  });

  test("falls back to top-level headers when Puppeteer ignores wsOptions.headers and caches the choice", async () => {
    const { transport, methods } = scriptedTransport(defaultAnswers());
    const connection = await ClientConnection.open({
      transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
    });
    try {
      const run = await connection.start();
      const page = await run.newPage();
      const fake = makePuppeteerFake("legacyHeaders");

      // First call probes wsOptions (gets 401 without reading wsOptions.headers), then retries with top-level headers.
      const pptrPage1 = await lendToPuppeteer(page, fake.launcher);
      expect(fake.connectCalls).toEqual([
        {
          browserWSEndpoint: LEND_URL,
          defaultViewport: null,
          hasTopLevelHeaders: false,
          hasWsOptions: true,
          topLevelHeaders: undefined,
        },
        {
          browserWSEndpoint: LEND_URL,
          defaultViewport: null,
          hasTopLevelHeaders: true,
          hasWsOptions: false,
          topLevelHeaders: { Authorization: `Bearer ${CANARY_TOKEN}` },
        },
      ]);
      await pptrPage1.close();

      // Second call uses the cached legacy-headers mode directly in a single connect attempt.
      {
        await using pptrPage2 = await lendToPuppeteer(page, fake.launcher);
        expect(pptrPage2.kind).toBe("pptr-page");
      }
      expect(fake.connectCalls).toHaveLength(3);
      expect(fake.connectCalls[2]).toEqual({
        browserWSEndpoint: LEND_URL,
        defaultViewport: null,
        hasTopLevelHeaders: true,
        hasWsOptions: false,
        topLevelHeaders: { Authorization: `Bearer ${CANARY_TOKEN}` },
      });
      expect(methods.filter((m) => m === "cdp_endpoint.close")).toHaveLength(2);
    } finally {
      await connection.close();
    }
  });

  test("does not retry with deprecated top-level headers when a wsOptions-capable Puppeteer fails for another reason", async () => {
    const { transport, methods } = scriptedTransport(defaultAnswers());
    const connection = await ClientConnection.open({
      transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
    });
    try {
      const run = await connection.start();
      const page = await run.newPage();
      const fake = makePuppeteerFake("wsOptionsFailsAfterRead");

      const err = await failure(lendToPuppeteer(page, fake.launcher));
      expect(err).toBeInstanceOf(Error);
      expect(err instanceof Error ? err.message : "").toContain("ECONNREFUSED");
      expect(fake.connectCalls).toHaveLength(1);
      expect(methods.filter((m) => m === "cdp_endpoint.close")).toHaveLength(1);
    } finally {
      await connection.close();
    }
  });
});
