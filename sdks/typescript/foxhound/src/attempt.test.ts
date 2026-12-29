// Unit tests for crawl handler and Hook attempt execution: drives
// `AttemptRunner` and `ActiveAttempts` over an in-memory `Transport` and a
// base Collie `Run` without constructing `CrawlRun` or `Foxhound`.
import {
  CallCancelledError,
  ClosedError,
  HookFailedError,
  ProgramError,
  Run,
} from "@goodfetch/collie-client";
import { alsoInNamespace, openOver, type Transport } from "@goodfetch/collie-client/runtime";
import { describe, expect, test, vi } from "vitest";
import { z } from "zod";
import { ClientConnection } from "../../collie-client/src/client-connection.ts";
import {
  playedEngine,
  type PlayedEngine,
} from "../../collie-client/tests/helpers/played-engine.ts";
import { ActiveAttempts, AttemptRunner } from "./attempt.ts";
import { Crawl, seed } from "./crawl.ts";
import { crawlRunHost, type CrawlReadHost } from "./crawl-reads.ts";
import { connectOver } from "./foxhound.ts";
import {
  AttemptEndedError,
  HandlerFailedError,
  ResponsesNotKeptError,
  RetryRequestedError,
} from "./generated/errors.ts";
import type {
  CrawlHookHandleParams,
  CrawlRequestHandleParams,
  Enqueued,
  FoxhoundOperationTypes,
} from "./generated/index.ts";
import { foxhoundWire } from "./generated/wire.ts";
import { foxhound } from "./product.ts";

interface WireMessage {
  readonly method: string;
  readonly id: unknown;
  readonly params: unknown;
}

type RequestAction =
  | { readonly kind: "reply"; readonly result: unknown }
  | { readonly kind: "hold" };

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function captureError(fn: () => unknown): unknown {
  try {
    fn();
  } catch (error) {
    return error;
  }
  return undefined;
}

async function captureRejection(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  return undefined;
}

function expectInstance<T extends object>(
  value: unknown,
  ctor: abstract new (...args: never[]) => T,
): T {
  expect(value).toBeInstanceOf(ctor);
  if (!(value instanceof ctor)) {
    throw new Error(`Expected instance of ${ctor.name}`);
  }
  return value;
}

function endedReason(error: unknown): string | undefined {
  if (!(error instanceof AttemptEndedError)) return undefined;
  return typeof error.details?.reason === "string" ? error.details.reason : undefined;
}

async function answerFoxhoundHello(engine: PlayedEngine): Promise<void> {
  const hello = await engine.next();
  expect(hello["method"]).toBe("hello");
  engine.send({
    jsonrpc: "2.0",
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "foxhound",
      product_version: "0.0.0",
      engine_instance: "01J0000000000000000000000",
    },
  });
}

function makeInMemoryTransport(
  onRequest?: (method: string, params: unknown) => RequestAction | undefined,
): {
  readonly transport: Transport;
  readonly messages: WireMessage[];
} {
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  const messages: WireMessage[] = [];
  let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
  let closed = false;
  const send = (payload: Record<string, unknown>): void => {
    if (closed) return;
    controller?.enqueue(encoder.encode(`${JSON.stringify(payload)}\n`));
  };
  const closeStream = (): void => {
    if (closed) return;
    closed = true;
    controller?.close();
  };
  const readable = new ReadableStream<Uint8Array>({
    start(ctrl) {
      controller = ctrl;
    },
  });
  let buffer = "";
  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      buffer += decoder.decode(chunk, { stream: true });
      for (;;) {
        const newline = buffer.indexOf("\n");
        if (newline < 0) break;
        const line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        if (line.trim() === "") continue;
        const parsed: unknown = JSON.parse(line);
        if (!isRecord(parsed)) continue;
        const method = parsed["method"];
        if (typeof method !== "string") continue;
        const id = parsed["id"];
        const params = parsed["params"];
        if (method === "hello") {
          send({
            jsonrpc: "2.0",
            id,
            result: {
              protocol_version: "0.1",
              product: "foxhound",
              product_version: "0.0.0",
              engine_instance: "01J0000000000000000000000",
              resolved_settings: [],
            },
          });
          continue;
        }
        if (method === "bye") {
          send({ jsonrpc: "2.0", id, result: {} });
          closeStream();
          continue;
        }
        messages.push({ method, id, params });
        if (id === undefined) continue;
        const action = onRequest?.(method, params);
        if (action?.kind === "hold") continue;
        send({
          jsonrpc: "2.0",
          id,
          result: action?.kind === "reply" ? action.result : {},
        });
      }
    },
    close() {
      closeStream();
    },
    abort() {
      closeStream();
    },
  });
  return { transport: { readable, writable }, messages };
}

async function openAttemptHarness(
  crawl: Crawl | undefined,
  options: {
    readonly runId?: string;
    readonly attempts?: ActiveAttempts;
    readonly onRequest?: (method: string, params: unknown) => RequestAction | undefined;
  } = {},
): Promise<{
  readonly runner: AttemptRunner;
  readonly run: Run;
  readonly connection: ClientConnection;
  readonly attempts: ActiveAttempts;
  readonly messages: readonly WireMessage[];
  readonly close: () => Promise<void>;
}> {
  const runId = options.runId ?? "run-direct";
  const { transport, messages } = makeInMemoryTransport(options.onRequest);
  const connection = await openOver(foxhound, transport, {});
  const calls = connection.caller<FoxhoundOperationTypes>(foxhoundWire);
  const crawlHost: CrawlReadHost = { connection, calls };
  const run = new Run(
    crawlRunHost(connection.runHost()),
    { runId, lifecycle: "running", startedAs: "new", needs: "foxhound" },
    true,
  );
  alsoInNamespace(run, "crawl");
  const attempts = options.attempts ?? new ActiveAttempts();
  const runner = new AttemptRunner({
    runId,
    crawl,
    crawlHost,
    run,
    attempts,
  });
  return {
    runner,
    run,
    connection,
    attempts,
    messages,
    close: async () => {
      await connection.close();
    },
  };
}

function makeHandlerRequest(
  overrides: Partial<CrawlRequestHandleParams> = {},
): CrawlRequestHandleParams {
  return {
    runId: "run-direct",
    crawlRequest: {
      id: "req-1",
      url: "https://shop.test/item/1",
      label: "page",
      method: "GET",
      headers: {},
      depth: 2,
    },
    attempt: 1,
    leaseEpoch: 3,
    pageId: "page-1",
    session: { id: "sess-1", proxyTier: "none", revalidate: false },
    tier: "http",
    response: {
      url: "https://shop.test/item/1",
      status: 200,
      statusText: "OK",
      headers: {},
      requestId: "net-1",
      fromServiceWorker: false,
    },
    ...overrides,
  };
}

function makeHookRequest(
  stage: CrawlHookHandleParams["stage"],
  hook: string,
  overrides: Partial<CrawlHookHandleParams> = {},
): CrawlHookHandleParams {
  return {
    runId: "run-direct",
    hook,
    stage,
    crawlRequest: {
      id: "req-hook-1",
      url: "https://shop.test/item/1",
      label: "page",
      method: "GET",
      headers: {},
      depth: 1,
    },
    attempt: 2,
    leaseEpoch: 4,
    tier: "http",
    ...overrides,
  };
}

describe("crawl handler attempts", () => {
  test("returns an empty reply, decodes the request Payload, and removes the active attempt", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page", { payload: z.object({ sku: z.string() }) });
    let seenTier: string | undefined;
    let seenSku: string | undefined;
    let seenRunId: string | undefined;
    crawl.handle(page, async (ctx) => {
      seenTier = ctx.tier();
      seenSku = ctx.request.payload.sku;
      seenRunId = ctx.run.id();
    });
    const harness = await openAttemptHarness(crawl);
    try {
      const result = await harness.runner.handleRequest(
        makeHandlerRequest({
          crawlRequest: {
            id: "req-1",
            url: "https://shop.test/item/1",
            label: "page",
            method: "GET",
            headers: {},
            depth: 2,
            payload: { sku: "A" },
          },
        }),
        new AbortController().signal,
      );

      expect(result).toEqual({});
      expect(seenTier).toBe("http");
      expect(seenSku).toBe("A");
      expect(seenRunId).toBe("run-direct");
      expect(harness.attempts.size).toBe(0);
    } finally {
      await harness.close();
    }
  });

  test("stages ctx.run.addSeed under the attempt lease and decodes the enqueued answer", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page", { payload: z.object({ sku: z.string() }) });
    let enqueued: Enqueued | undefined;
    crawl.handle(page, async (ctx) => {
      enqueued = await ctx.run.addSeed("https://shop.test/seed", page, { sku: "S" });
    });
    const harness = await openAttemptHarness(crawl, {
      onRequest: (method) =>
        method === "run.add_seed"
          ? {
              kind: "reply",
              result: { kind: "added", id: "seed-1", url: "https://shop.test/seed" },
            }
          : undefined,
    });
    try {
      await harness.runner.handleRequest(
        makeHandlerRequest({
          crawlRequest: {
            id: "req-1",
            url: "https://shop.test/item/1",
            label: "page",
            method: "GET",
            headers: {},
            payload: { sku: "A" },
          },
        }),
        new AbortController().signal,
      );

      expect(enqueued).toEqual({
        kind: "added",
        id: "seed-1",
        url: "https://shop.test/seed",
      });
      expect(harness.messages).toContainEqual(
        expect.objectContaining({
          method: "run.add_seed",
          params: expect.objectContaining({
            run_id: "run-direct",
            attempt: { crawl_request_id: "req-1", lease_epoch: 3 },
          }),
        }),
      );
    } finally {
      await harness.close();
    }
  });

  test("refuses ctx.run.records with closed once the underlying Run is closed", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    const items = crawl.dataset("items");
    crawl.handle(page, async (ctx) => {
      await ctx.run.records(items)[Symbol.asyncIterator]().next();
    });
    const harness = await openAttemptHarness(crawl);
    try {
      await harness.run.close();

      const thrown = await captureRejection(
        harness.runner.handleRequest(makeHandlerRequest(), new AbortController().signal),
      );

      const error = expectInstance(thrown, ClosedError);
      expect(error.code).toBe("closed");
      expect(harness.messages).toEqual([]);
    } finally {
      await harness.close();
    }
  });

  test.for([
    { requested: 10, committed: 3, expectedThrough: 3, fresh: undefined },
    { requested: 2, committed: 5, expectedThrough: 2, fresh: undefined },
    { requested: undefined, committed: 4, expectedThrough: 4, fresh: true },
  ] as const)(
    "snapshots dataset.page and clamps ctx.run.records through=$requested against committed=$committed",
    async ({ requested, committed, expectedThrough, fresh }) => {
      const crawl = new Crawl();
      const page = crawl.label("page");
      const items = crawl.dataset("items");
      crawl.handle(page, async (ctx) => {
        const collected: number[] = [];
        for await (const record of ctx.run.records(items, {
          ...(requested === undefined ? {} : { through: requested }),
          ...(fresh === undefined ? {} : { fresh }),
        })) {
          collected.push(record.number);
        }
        expect(collected).toEqual([]);
      });
      const harness = await openAttemptHarness(crawl, {
        onRequest: (method) => {
          if (method === "dataset.page") {
            return {
              kind: "reply",
              result: { records: [], through: committed },
            };
          }
          if (method === "run.records") {
            return { kind: "reply", result: { count: 0 } };
          }
          return undefined;
        },
      });
      try {
        await harness.runner.handleRequest(makeHandlerRequest(), new AbortController().signal);

        expect(harness.messages.map((message) => message.method)).toEqual([
          "dataset.page",
          "run.records",
          "$/credit",
        ]);
        expect(harness.messages[0]?.params).toEqual({
          run_id: "run-direct",
          dataset: "items",
          columns: [],
          limit: 1,
        });
        expect(harness.messages[1]?.params).toEqual({
          run_id: "run-direct",
          dataset: "items",
          through: expectedThrough,
          ...(fresh ? { fresh: true } : {}),
        });
      } finally {
        await harness.close();
      }
    },
  );

  test("forwards explicit through unchanged on follows reads without snapshotting dataset.page", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    crawl.handle(page, async () => undefined);
    const items = crawl.dataset("items");
    const { transport, messages } = makeInMemoryTransport((method) => {
      if (method === "crawl.start") {
        return {
          kind: "reply",
          result: {
            run_id: "run-direct",
            started_as: "new",
            lifecycle: "running",
            needs: "foxhound",
            seeds: [],
          },
        };
      }
      if (method === "run.records") {
        return { kind: "reply", result: { count: 0 } };
      }
      return undefined;
    });
    const client = await connectOver(transport);
    try {
      const run = await client.startCrawl(crawl, {
        seeds: [seed("https://shop.test/start", page)],
      });
      const collected: number[] = [];
      for await (const record of run.records(items, { through: 10 })) {
        collected.push(record.number);
      }
      expect(collected).toEqual([]);

      const readMessages = messages.filter((message) => message.method !== "crawl.start");
      expect(readMessages.map((message) => message.method)).toEqual(["run.records", "$/credit"]);
      expect(readMessages[0]?.params).toEqual({
        run_id: "run-direct",
        dataset: "items",
        through: 10,
      });
    } finally {
      await client.close();
    }
  });

  test("preserves clamped through on committed reconnect params before and after Record 1", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    const items = crawl.dataset("items");
    const collected: number[] = [];
    let markRecord1Seen: (() => void) | undefined;
    const record1Seen = new Promise<void>((resolve) => {
      markRecord1Seen = resolve;
    });
    crawl.handle(page, async (ctx) => {
      for await (const record of ctx.run.records(items, { through: 10, fresh: true })) {
        collected.push(record.number);
        if (record.number === 1) markRecord1Seen?.();
      }
    });

    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    const [first, second, third] = [playedEngine(), playedEngine(), playedEngine()];
    const nextLinks = [second, third];
    const opening = ClientConnection.open({
      transport: first.transport,
      needs: foxhound.needs,
      errorClasses: foxhound.errorClasses,
      operationNames: foxhound.operationNames,
      reached: { kind: "remote", home: null, url: "ws://127.0.0.1:7900" },
      reconnect: {
        operationClasses: foxhound.operationClasses,
        reopen: () => {
          const next = nextLinks.shift();
          return next === undefined
            ? Promise.reject(new Error("no link"))
            : Promise.resolve(next.transport);
        },
      },
    });
    let connection: ClientConnection | undefined;
    try {
      await answerFoxhoundHello(first);
      connection = await opening;
      const calls = connection.caller<FoxhoundOperationTypes>(foxhoundWire);
      const crawlHost: CrawlReadHost = { connection, calls };
      const run = new Run(
        crawlRunHost(connection.runHost()),
        { runId: "run-direct", lifecycle: "running", startedAs: "new", needs: "foxhound" },
        true,
      );
      alsoInNamespace(run, "crawl");
      const runner = new AttemptRunner({
        runId: "run-direct",
        crawl,
        crawlHost,
        run,
        attempts: new ActiveAttempts(),
      });

      const handled = runner.handleRequest(makeHandlerRequest(), new AbortController().signal);

      // Link 1: snapshot committed `through = 3`, start `run.records`, then drop before Record 1.
      const pageCall = await first.next();
      expect(pageCall["method"]).toBe("dataset.page");
      first.send({
        jsonrpc: "2.0",
        id: pageCall["id"],
        result: { records: [], through: 3 },
      });
      const firstRecords = await first.next();
      expect(firstRecords["method"]).toBe("run.records");
      expect(firstRecords["params"]).toEqual({
        run_id: "run-direct",
        dataset: "items",
        through: 3,
        fresh: true,
      });
      const firstCredit = await first.next();
      expect(firstCredit["method"]).toBe("$/credit");
      first.end();

      // Link 2: automatic reconnect resends clamped `through: 3` with `fresh: true` before Record 1.
      await vi.advanceTimersByTimeAsync(250);
      await answerFoxhoundHello(second);
      const secondRecords = await second.next();
      expect(secondRecords["method"]).toBe("run.records");
      expect(secondRecords["params"]).toEqual({
        run_id: "run-direct",
        dataset: "items",
        through: 3,
        fresh: true,
      });
      const secondCredit = await second.next();
      expect(secondCredit["method"]).toBe("$/credit");
      second.send({
        jsonrpc: "2.0",
        method: "$/record",
        params: {
          id: secondRecords["id"],
          record: {
            number: 1,
            value: { id: "p-1" },
            request_id: "req-1",
            url: "https://shop.test/1",
            committed_at: "2026-12-28T00:00:00Z",
            provenance: { request_id: "req-1" },
          },
        },
      });
      await record1Seen;
      second.end();

      // Link 3: automatic reconnect resends clamped `through: 3` with `after: 1` and without `fresh`.
      await vi.advanceTimersByTimeAsync(250);
      await answerFoxhoundHello(third);
      const thirdRecords = await third.next();
      expect(thirdRecords["method"]).toBe("run.records");
      expect(thirdRecords["params"]).toEqual({
        run_id: "run-direct",
        dataset: "items",
        through: 3,
        after: 1,
      });
      const thirdCredit = await third.next();
      expect(thirdCredit["method"]).toBe("$/credit");
      third.send({
        jsonrpc: "2.0",
        id: thirdRecords["id"],
        result: { count: 1 },
      });

      await handled;
      expect(collected).toEqual([1]);
    } finally {
      first.end();
      second.end();
      third.end();
      await connection?.close().catch(() => undefined);
      vi.useRealTimers();
    }
  });

  test.for([{ action: "skip" }, { action: "retry" }, { action: "enqueue" }] as const)(
    "rejects a post-return $action call with attempt_ended",
    async ({ action }) => {
      const crawl = new Crawl();
      const page = crawl.label("page");
      let invokeLater: (() => Promise<unknown>) | undefined;
      crawl.handle(page, async (ctx) => {
        if (action === "skip") {
          invokeLater = () => Promise.resolve().then(() => ctx.skip("too late"));
        } else if (action === "retry") {
          invokeLater = () => Promise.resolve().then(() => ctx.retry("too late"));
        } else {
          invokeLater = () => ctx.enqueue("https://shop.test/next", page);
        }
      });
      const harness = await openAttemptHarness(crawl);
      try {
        await harness.runner.handleRequest(makeHandlerRequest(), new AbortController().signal);

        const thrown = await captureRejection(invokeLater?.() ?? Promise.resolve());

        const error = expectInstance(thrown, AttemptEndedError);
        expect(error.code).toBe("attempt_ended");
        expect(endedReason(error)).toBe("returned");
      } finally {
        await harness.close();
      }
    },
  );

  test("returns skipped when the handler calls ctx.skip", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    crawl.handle(page, async (ctx) => {
      ctx.skip("duplicate item");
    });
    const harness = await openAttemptHarness(crawl);
    try {
      const result = await harness.runner.handleRequest(
        makeHandlerRequest(),
        new AbortController().signal,
      );

      expect(result).toEqual({ skipped: { message: "duplicate item" } });
    } finally {
      await harness.close();
    }
  });

  test("keeps skipped and rejects a subsequent ctx.enqueue with attempt_ended when ctx.skip is caught", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    let unwindError: unknown;
    let postSkipError: unknown;
    crawl.handle(page, async (ctx) => {
      unwindError = captureError(() => ctx.skip("duplicate item"));
      postSkipError = await captureRejection(ctx.enqueue("https://shop.test/after", page));
    });
    const harness = await openAttemptHarness(crawl);
    try {
      const result = await harness.runner.handleRequest(
        makeHandlerRequest(),
        new AbortController().signal,
      );

      expect(result).toEqual({ skipped: { message: "duplicate item" } });
      expect(endedReason(unwindError)).toBe("skipped");
      expect(endedReason(postSkipError)).toBe("skipped");
    } finally {
      await harness.close();
    }
  });

  test("throws retry_requested when the handler calls ctx.retry", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    crawl.handle(page, async (ctx) => {
      ctx.retry("rate limited");
    });
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleRequest(makeHandlerRequest(), new AbortController().signal),
      );

      const error = expectInstance(thrown, RetryRequestedError);
      expect(error.code).toBe("retry_requested");
      expect(error.details?.message).toBe("rate limited");
    } finally {
      await harness.close();
    }
  });

  test("keeps retry_requested and rejects a subsequent ctx.enqueue with attempt_ended when ctx.retry is caught", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    let unwindError: unknown;
    let postRetryError: unknown;
    crawl.handle(page, async (ctx) => {
      unwindError = captureError(() => ctx.retry("rate limited"));
      postRetryError = await captureRejection(ctx.enqueue("https://shop.test/after", page));
    });
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleRequest(makeHandlerRequest(), new AbortController().signal),
      );

      const error = expectInstance(thrown, RetryRequestedError);
      expect(error.code).toBe("retry_requested");
      expect(error.details?.message).toBe("rate limited");
      expect(unwindError).toBeInstanceOf(RetryRequestedError);
      expect(endedReason(postRetryError)).toBe("retry_requested");
    } finally {
      await harness.close();
    }
  });

  test("propagates AttemptEndedError thrown by a handler with its reason", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    let postReturnEnqueue: (() => Promise<Enqueued>) | undefined;
    crawl.handle(page, async (ctx) => {
      postReturnEnqueue = () => ctx.enqueue("https://shop.test/after", page);
      throw new AttemptEndedError("lease expired", { details: { reason: "lease_expired" } });
    });
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleRequest(makeHandlerRequest(), new AbortController().signal),
      );

      const error = expectInstance(thrown, AttemptEndedError);
      expect(error.code).toBe("attempt_ended");
      expect(endedReason(error)).toBe("lease_expired");
      const postError = await captureRejection(postReturnEnqueue?.() ?? Promise.resolve());
      expect(endedReason(postError)).toBe("lease_expired");
    } finally {
      await harness.close();
    }
  });

  test("propagates a GoodfetchError thrown by a handler unchanged", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    crawl.handle(page, async () => {
      throw new ResponsesNotKeptError("not kept", { details: { label: "page" } });
    });
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleRequest(makeHandlerRequest(), new AbortController().signal),
      );

      const error = expectInstance(thrown, ResponsesNotKeptError);
      expect(error.code).toBe("responses_not_kept");
    } finally {
      await harness.close();
    }
  });

  test("wraps an unexpected exception thrown by a handler in handler_failed", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    crawl.handle(page, async () => {
      const err = new TypeError("boom");
      err.stack = "TypeError: boom\n    at handler (test.ts:1:1)";
      throw err;
    });
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleRequest(makeHandlerRequest(), new AbortController().signal),
      );

      const error = expectInstance(thrown, HandlerFailedError);
      expect(error.code).toBe("handler_failed");
      expect(error.details).toMatchObject({
        exception_type: "TypeError",
        exception_message: "boom",
        exception_stack: "    at handler (test.ts:1:1)",
      });
    } finally {
      await harness.close();
    }
  });

  test("fails with handler_failed when the Crawl attaches no handler to the Label", async () => {
    const crawl = new Crawl();
    crawl.label("unhandled");
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleRequest(
          makeHandlerRequest({
            crawlRequest: {
              id: "req-unhandled",
              url: "https://shop.test/4",
              label: "unhandled",
              method: "GET",
              headers: {},
            },
          }),
          new AbortController().signal,
        ),
      );

      const error = expectInstance(thrown, HandlerFailedError);
      expect(error.code).toBe("handler_failed");
    } finally {
      await harness.close();
    }
  });

  test("aborts an in-flight ctx.enqueue when the served signal aborts", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    crawl.handle(page, async (ctx) => {
      await ctx.enqueue("https://shop.test/next", page);
    });
    let notifySent: (() => void) | undefined;
    const sent = new Promise<void>((resolve) => {
      notifySent = resolve;
    });
    const harness = await openAttemptHarness(crawl, {
      onRequest: (method) => {
        if (method === "crawl_request.enqueue") {
          notifySent?.();
          return { kind: "hold" };
        }
        return undefined;
      },
    });
    try {
      const served = new AbortController();
      const pending = harness.runner.handleRequest(makeHandlerRequest(), served.signal);
      await sent;
      const cancelled = new CallCancelledError("cancelled by engine");

      served.abort(cancelled);

      await expect(pending).rejects.toBe(cancelled);
      expect(harness.attempts.size).toBe(0);
      expect(harness.messages.some((message) => message.method === "$/cancel")).toBe(true);
    } finally {
      await harness.close();
    }
  });

  test("aborts an in-flight ctx.enqueue when ActiveAttempts.abortAll runs", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page");
    crawl.handle(page, async (ctx) => {
      await ctx.enqueue("https://shop.test/next", page);
    });
    let notifySent: (() => void) | undefined;
    const sent = new Promise<void>((resolve) => {
      notifySent = resolve;
    });
    const harness = await openAttemptHarness(crawl, {
      onRequest: (method) => {
        if (method === "crawl_request.enqueue") {
          notifySent?.();
          return { kind: "hold" };
        }
        return undefined;
      },
    });
    try {
      const pending = harness.runner.handleRequest(
        makeHandlerRequest(),
        new AbortController().signal,
      );
      await sent;
      expect(harness.attempts.size).toBe(1);
      const closed = new ClosedError("run closed");

      harness.attempts.abortAll(closed);

      expect(harness.attempts.size).toBe(0);
      await expect(pending).rejects.toBe(closed);
      expect(harness.messages.some((message) => message.method === "$/cancel")).toBe(true);
    } finally {
      await harness.close();
    }
  });
});

describe("crawl Hook attempts", () => {
  const pageRef = { pageId: "p-1", sessionId: "s-1" };

  test("dispatches before_request with previousError and tier and encodes URL, headers, and secretHeaders", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    let seenPreviousError: unknown;
    let seenTier: string | undefined;
    crawl.beforeRequest(
      (ctx) => {
        seenPreviousError = ctx.previousError;
        seenTier = ctx.tier();
        return {
          url: "https://shop.test/rewritten",
          headers: {
            "x-tag": "1",
            "x-drop": null,
            "x-secret": { form: "value", placeholder: "secret:tok" },
          },
          secretHeaders: {
            authorization: { form: "basic", username: "bot", placeholder: "secret:auth" },
          },
        };
      },
      { name: "h-before-req" },
    );
    const harness = await openAttemptHarness(crawl);
    try {
      const result = await harness.runner.handleHook(
        makeHookRequest("before_request", "h-before-req", {
          previousError: { attempt: 1, code: "response_unavailable", message: "503" },
        }),
        new AbortController().signal,
      );

      expect(seenPreviousError).toEqual({
        attempt: 1,
        code: "response_unavailable",
        message: "503",
      });
      expect(seenTier).toBe("http");
      expect(result).toEqual({
        url: "https://shop.test/rewritten",
        headers: { "x-tag": "1", "x-drop": null },
        secretHeaders: {
          "x-secret": { form: "value", placeholder: "secret:tok" },
          authorization: { form: "basic", username: "bot", placeholder: "secret:auth" },
        },
      });
    } finally {
      await harness.close();
    }
  });

  test.for([
    {
      name: "UTF-8 string",
      body: "hello",
      expectedBase64: "aGVsbG8=",
    },
    {
      name: "Uint8Array bytes",
      body: new Uint8Array([0x41, 0x42]),
      expectedBase64: "QUI=",
    },
  ])(
    "dispatches after_response with a real Response and base64-encodes a $name body",
    async ({ body, expectedBase64 }) => {
      const crawl = new Crawl();
      crawl.label("page");
      let seenStatus: number | undefined;
      crawl.afterResponse(
        (ctx) => {
          seenStatus = ctx.response.status();
          return { body };
        },
        { name: "h-after-res" },
      );
      const harness = await openAttemptHarness(crawl);
      try {
        const result = await harness.runner.handleHook(
          makeHookRequest("after_response", "h-after-res", {
            page: pageRef,
            response: {
              url: "https://shop.test/item/1",
              status: 200,
              statusText: "OK",
              headers: {},
              requestId: "r-1",
              fromServiceWorker: false,
            },
          }),
          new AbortController().signal,
        );

        expect(seenStatus).toBe(200);
        expect(result).toEqual({ body: expectedBase64 });
      } finally {
        await harness.close();
      }
    },
  );

  test.for([
    { stage: "before_navigation" },
    { stage: "after_navigation" },
    { stage: "page_ready" },
  ] as const)(
    "dispatches $stage with its stage name and a real Page bound to the attempt",
    async ({ stage }) => {
      const crawl = new Crawl();
      crawl.label("page");
      let seenStage: string | undefined;
      let seenContent: string | undefined;
      const hookFn = async (ctx: {
        readonly stage: string;
        readonly page: { content: () => Promise<string> };
      }): Promise<void> => {
        seenStage = ctx.stage;
        seenContent = await ctx.page.content();
      };
      if (stage === "before_navigation") {
        crawl.beforeNavigation(hookFn, { name: "h-page" });
      } else if (stage === "after_navigation") {
        crawl.afterNavigation(hookFn, { name: "h-page" });
      } else {
        crawl.pageReady(hookFn, { name: "h-page" });
      }
      const harness = await openAttemptHarness(crawl, {
        onRequest: (method) =>
          method === "page.content"
            ? { kind: "reply", result: { content: "<html>ok</html>" } }
            : undefined,
      });
      try {
        const result = await harness.runner.handleHook(
          makeHookRequest(stage, "h-page", { page: pageRef }),
          new AbortController().signal,
        );

        expect(result).toEqual({});
        expect(seenStage).toBe(stage);
        expect(seenContent).toBe("<html>ok</html>");
        expect(harness.messages).toContainEqual(
          expect.objectContaining({
            method: "page.content",
            params: expect.objectContaining({
              page_id: "p-1",
            }),
          }),
        );
      } finally {
        await harness.close();
      }
    },
  );

  test("returns an empty reply when before_record_commit returns an equal Record with reordered nested keys", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.dataset("items");
    let seenDataset: string | undefined;
    crawl.beforeRecordCommit(
      (ctx) => {
        seenDataset = ctx.dataset;
        return { b: 2, a: { y: 1, x: 0 } };
      },
      { name: "h-noop-record" },
    );
    const harness = await openAttemptHarness(crawl);
    try {
      const result = await harness.runner.handleHook(
        makeHookRequest("before_record_commit", "h-noop-record", {
          record: { dataset: "items", data: { a: { x: 0, y: 1 }, b: 2 } },
        }),
        new AbortController().signal,
      );

      expect(seenDataset).toBe("items");
      expect(result).toEqual({});
    } finally {
      await harness.close();
    }
  });

  test("returns the updated Record when before_record_commit modifies a field", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.dataset("items");
    crawl.beforeRecordCommit(() => ({ a: { x: 0, y: 99 }, b: 2 }), {
      name: "h-changed-record",
    });
    const harness = await openAttemptHarness(crawl);
    try {
      const result = await harness.runner.handleHook(
        makeHookRequest("before_record_commit", "h-changed-record", {
          record: { dataset: "items", data: { a: { x: 0, y: 1 }, b: 2 } },
        }),
        new AbortController().signal,
      );

      expect(result).toEqual({ record: { a: { x: 0, y: 99 }, b: 2 } });
    } finally {
      await harness.close();
    }
  });

  test("wraps a non-plain before_record_commit return value in hook_failed", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.dataset("items");
    crawl.beforeRecordCommit(() => 42, { name: "h-non-record" });
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleHook(
          makeHookRequest("before_record_commit", "h-non-record", {
            record: { dataset: "items", data: { a: 1 } },
          }),
          new AbortController().signal,
        ),
      );

      const error = expectInstance(thrown, HookFailedError);
      expect(error.code).toBe("hook_failed");
      expect(error.details?.exception_type).toBe("TypeError");
    } finally {
      await harness.close();
    }
  });

  test.for([
    {
      name: "skip",
      stage: "before_request" as const,
      expected: { ending: { kind: "skip", message: "skip-reason" } },
    },
    {
      name: "block",
      stage: "after_response" as const,
      expected: { ending: { kind: "block", cause: "captcha", message: "saw captcha" } },
    },
    {
      name: "retry",
      stage: "after_response" as const,
      expected: { ending: { kind: "retry", message: "try again" } },
    },
    {
      name: "drop",
      stage: "before_record_commit" as const,
      expected: { ending: { kind: "drop", reason: "drop-reason" } },
    },
    {
      name: "reject",
      stage: "before_record_commit" as const,
      expected: { ending: { kind: "reject", reason: "reject-reason" } },
    },
  ])("returns the $name Hook ending", async ({ name, stage, expected }) => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.dataset("items");
    if (name === "skip") {
      crawl.beforeRequest((ctx) => ctx.skip("skip-reason"), { name: "h-end" });
    } else if (name === "block") {
      crawl.afterResponse((ctx) => ctx.block("captcha", "saw captcha"), { name: "h-end" });
    } else if (name === "retry") {
      crawl.afterResponse((ctx) => ctx.retry("try again"), { name: "h-end" });
    } else if (name === "drop") {
      crawl.beforeRecordCommit((ctx) => ctx.drop("drop-reason"), { name: "h-end" });
    } else {
      crawl.beforeRecordCommit((ctx) => ctx.reject("reject-reason"), { name: "h-end" });
    }
    const harness = await openAttemptHarness(crawl);
    try {
      const result = await harness.runner.handleHook(
        makeHookRequest(stage, "h-end", {
          ...(stage === "after_response" ? { page: pageRef } : {}),
          ...(stage === "before_record_commit"
            ? { record: { dataset: "items", data: { a: 1 } } }
            : {}),
        }),
        new AbortController().signal,
      );

      expect(result).toEqual(expected);
    } finally {
      await harness.close();
    }
  });

  test("preserves the first Hook ending when the Hook catches its unwind sentinel", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.dataset("items");
    crawl.beforeRecordCommit(
      (ctx) => {
        captureError(() => ctx.drop("drop-reason"));
        return { ignored: true };
      },
      { name: "h-drop-caught" },
    );
    const harness = await openAttemptHarness(crawl);
    try {
      const result = await harness.runner.handleHook(
        makeHookRequest("before_record_commit", "h-drop-caught", {
          record: { dataset: "items", data: { a: 1 } },
        }),
        new AbortController().signal,
      );

      expect(result).toEqual({ ending: { kind: "drop", reason: "drop-reason" } });
    } finally {
      await harness.close();
    }
  });

  test.for([
    { name: "returned", expectedReason: "returned" },
    { name: "skipped", expectedReason: "skipped" },
    { name: "dropped", expectedReason: "dropped" },
  ] as const)(
    "rejects a post-close Hook ending call with attempt_ended after $name",
    async ({ name, expectedReason }) => {
      const crawl = new Crawl();
      crawl.label("page");
      crawl.dataset("items");
      let staleCall: (() => never) | undefined;
      if (name === "returned") {
        crawl.beforeRequest(
          (ctx) => {
            staleCall = () => ctx.skip("after-return");
          },
          { name: "h-post" },
        );
      } else if (name === "skipped") {
        crawl.beforeRequest(
          (ctx) => {
            staleCall = () => ctx.skip("after-skip");
            ctx.skip("skip-reason");
          },
          { name: "h-post" },
        );
      } else {
        crawl.beforeRecordCommit(
          (ctx) => {
            staleCall = () => ctx.drop("after-drop");
            ctx.drop("drop-reason");
          },
          { name: "h-post" },
        );
      }
      const harness = await openAttemptHarness(crawl);
      try {
        await harness.runner.handleHook(
          makeHookRequest(
            name === "dropped" ? "before_record_commit" : "before_request",
            "h-post",
            name === "dropped" ? { record: { dataset: "items", data: { a: 1 } } } : {},
          ),
          new AbortController().signal,
        );

        const thrown = captureError(() => staleCall?.());

        const error = expectInstance(thrown, AttemptEndedError);
        expect(error.code).toBe("attempt_ended");
        expect(endedReason(error)).toBe(expectedReason);
      } finally {
        await harness.close();
      }
    },
  );

  test("wraps a missing page on after_response as hook_failed with wrapped_code invalid_params", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.afterResponse(() => undefined, { name: "h-needs-page" });
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleHook(
          makeHookRequest("after_response", "h-needs-page"),
          new AbortController().signal,
        ),
      );

      const error = expectInstance(thrown, ProgramError);
      expect(error.code).toBe("hook_failed");
      expect(error.details?.wrapped_code).toBe("invalid_params");
    } finally {
      await harness.close();
    }
  });

  test("wraps an unsupported Hook stage as hook_failed with wrapped_code invalid_params", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.afterResponse(() => undefined, { name: "h-needs-page" });
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleHook(
          makeHookRequest("bogus_stage", "h-needs-page"),
          new AbortController().signal,
        ),
      );

      const error = expectInstance(thrown, ProgramError);
      expect(error.code).toBe("hook_failed");
      expect(error.details?.wrapped_code).toBe("invalid_params");
    } finally {
      await harness.close();
    }
  });

  test("fails with hook_failed when the Crawl declares no matching Hook", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleHook(
          makeHookRequest("before_request", "no-such-hook"),
          new AbortController().signal,
        ),
      );

      const error = expectInstance(thrown, HookFailedError);
      expect(error.code).toBe("hook_failed");
    } finally {
      await harness.close();
    }
  });

  test.for([
    { name: "call_cancelled", makeError: () => new CallCancelledError("cancelled") },
    { name: "closed", makeError: () => new ClosedError("closed") },
  ])("passes $name through a Hook unwrapped", async ({ name, makeError }) => {
    const crawl = new Crawl();
    crawl.label("page");
    const expectedError = makeError();
    crawl.beforeRequest(
      () => {
        throw expectedError;
      },
      { name: "h-pass" },
    );
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleHook(
          makeHookRequest("before_request", "h-pass"),
          new AbortController().signal,
        ),
      );

      expect(thrown).toBe(expectedError);
      expect(expectedError.code).toBe(name);
    } finally {
      await harness.close();
    }
  });

  test("wraps an ordinary exception thrown by a Hook in hook_failed with null wrapped_code", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.beforeRequest(
      () => {
        const err = new RangeError("bad range");
        err.stack = "RangeError: bad range\n    at hook (h.ts:9:3)";
        throw err;
      },
      { name: "h-plain-err" },
    );
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleHook(
          makeHookRequest("before_request", "h-plain-err"),
          new AbortController().signal,
        ),
      );

      const error = expectInstance(thrown, HookFailedError);
      expect(error.code).toBe("hook_failed");
      expect(error.details).toMatchObject({
        stage: "before_request",
        hook: "h-plain-err",
        label: "page",
        exception_type: "RangeError",
        exception_message: "bad range",
        exception_stack: "    at hook (h.ts:9:3)",
        wrapped_code: null,
      });
    } finally {
      await harness.close();
    }
  });

  test("wraps a GoodfetchError thrown by a Hook in hook_failed preserving wrapped_code", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.beforeRequest(
      () => {
        throw new ResponsesNotKeptError("not kept", { details: { label: "page" } });
      },
      { name: "h-gf-err" },
    );
    const harness = await openAttemptHarness(crawl);
    try {
      const thrown = await captureRejection(
        harness.runner.handleHook(
          makeHookRequest("before_request", "h-gf-err"),
          new AbortController().signal,
        ),
      );

      const error = expectInstance(thrown, ProgramError);
      expect(error.code).toBe("hook_failed");
      expect(error.details?.wrapped_code).toBe("responses_not_kept");
    } finally {
      await harness.close();
    }
  });
});
