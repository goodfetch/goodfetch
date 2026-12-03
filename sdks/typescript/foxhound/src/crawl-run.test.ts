// A crawl's own report and progress (ADR 0120) on the Scripted engine (ADR
// 0069): `startCrawl` sends the crawl's Run ID, tags and Limits, and its
// Run's `progress()`, `stop()`, `report()` and `finish()` answer Foxhound's
// `CrawlRunProgress` and `CrawlRunReport`, the crawl's own parts in
// camelCase and its instants as dates, beside every Run's parts.
import { playScript, test } from "@goodfetch/test-support";
import { describe, expect, expectTypeOf } from "vitest";
import { crawl, listing } from "../tests/programs/two-page-types.ts";
import {
  AttemptEndedError,
  Crawl,
  RetryRequestedError,
  seed,
  type CrawlRun,
  type CrawlRunProgress,
  type CrawlRunReport,
  type ResponseUnavailableError,
} from "./index.ts";
import { z } from "zod";
import { connectOver } from "./testing.ts";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

describe("a crawl's Run", () => {
  test(
    "reads its progress until idle, then its stop and its report answer the crawl's report",
    { tags: ["story:11-1080", "story:11-1081", "story:11-1082"] },
    async () => {
      const played = playScript("run/foxhound-crawl-report-and-progress.json");
      const foxhound = await connectOver(played.transport);
      const run = await foxhound.startCrawl(crawl, {
        seeds: [seed("https://shop.test/catalog/1", listing)],
        runId: "kept",
        tags: ["crawls"],
        limits: { requests: 10 },
      });

      let idle: CrawlRunProgress | undefined;
      for await (const value of run.progress()) {
        if (value.idle === true) {
          idle = value;
          break;
        }
      }
      const stopped = await run.stop();
      const report = await run.report();
      const finished = await run.finish();

      expect(idle).toMatchObject({
        idle: true,
        requests: {
          inHumanPause: 0,
          succeeded: 1,
          bySkipReason: [{ name: "max_requests", count: 1 }],
        },
        inFlight: [
          { requestId: "1", phase: "handling", startedAt: new Date("2026-01-01T00:00:01Z") },
        ],
        concurrency: { handlers: 1, handlerConcurrency: 8 },
      });
      expect(stopped).toMatchObject({
        lifecycle: "stopped",
        stopReason: { kind: "abort", by: "program" },
        completeness: "incomplete",
        completenessReasons: [{ code: "crawl.max_requests", count: 1 }],
        endedAt: new Date("2026-01-01T00:00:05Z"),
        checkpoint: { runId: "kept", journalPosition: 7, time: new Date("2026-01-01T00:00:05Z") },
        requests: { succeeded: 1, skipped: 1, bySkipReason: [{ name: "max_requests", count: 1 }] },
        records: [{ dataset: "products", committed: 1, dropped: 0, rejected: 0 }],
        learnedRules: [],
      });
      expect(report).toEqual(stopped);
      expect(finished).toEqual(stopped);
      await foxhound.close();
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test("types its report and progress as the crawl's", () => {
    expectTypeOf<CrawlRun["finish"]>().returns.resolves.toEqualTypeOf<CrawlRunReport>();
    expectTypeOf<CrawlRun["stop"]>().returns.resolves.toEqualTypeOf<CrawlRunReport>();
    expectTypeOf<CrawlRun["report"]>().returns.resolves.toEqualTypeOf<CrawlRunReport>();
    expectTypeOf<CrawlRun["progress"]>().returns.toExtend<AsyncIterable<CrawlRunProgress>>();
  });

  test("types each point in time as a Date", () => {
    expectTypeOf<CrawlRunReport["startedAt"]>().toEqualTypeOf<Date>();
    expectTypeOf<CrawlRunReport["endedAt"]>().toEqualTypeOf<Date>();
    expectTypeOf<CrawlRunProgress["at"]>().toEqualTypeOf<Date>();
    expectTypeOf<ResponseUnavailableError["retryAfter"]>().toEqualTypeOf<Date | null>();
  });

  test("wires each handler's page.session().newPage() with its attempt pair and omits it on program run.newPage()", async () => {
    const encoder = new TextEncoder();
    const decoder = new TextDecoder();
    let emit: ((chunk: Uint8Array) => void) | undefined;
    let closeReadable: (() => void) | undefined;
    const readable = new ReadableStream<Uint8Array>({
      start(controller) {
        emit = (chunk) => controller.enqueue(chunk);
        closeReadable = () => controller.close();
      },
    });
    const send = (message: Record<string, unknown>): void => {
      emit?.(encoder.encode(`${JSON.stringify(message)}\n`));
    };
    const sessionNewPages: Record<string, unknown>[] = [];
    const runNewPages: Record<string, unknown>[] = [];
    let handled = 0;
    let resolveHandled: (() => void) | undefined;
    const allHandled = new Promise<void>((resolve) => {
      resolveHandled = resolve;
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
          const parsed: unknown = JSON.parse(line);
          if (!isRecord(parsed)) continue;
          const method = parsed["method"];
          const id = parsed["id"];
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
          } else if (method === "crawl.start") {
            send({
              jsonrpc: "2.0",
              id,
              result: {
                run_id: "run-ts-attempt",
                lifecycle: "running",
                needs: "foxhound",
                started_as: "new",
                seeds: [],
              },
            });
            for (const [reqId, epoch] of [
              ["req-a", 1],
              ["req-b", 2],
            ] as const) {
              send({
                jsonrpc: "2.0",
                id: `handle-${reqId}`,
                method: "crawl_request.handle",
                params: {
                  run_id: "run-ts-attempt",
                  crawl_request: {
                    id: reqId,
                    url: `https://shop.test/${reqId}`,
                    label: "page",
                    method: "GET",
                  },
                  attempt: 1,
                  lease_epoch: epoch,
                  page_id: `page-${reqId}`,
                  session: { id: "session-1" },
                  tier: "browser",
                },
              });
            }
          } else if (method === "session.new_page") {
            const params = parsed["params"];
            if (!isRecord(params)) continue;
            sessionNewPages.push(params);
            send({
              jsonrpc: "2.0",
              id,
              result: {
                page_id: `opened-${sessionNewPages.length}`,
                session_id: params["session_id"],
              },
            });
          } else if (method === "run.new_page") {
            const params = parsed["params"];
            if (!isRecord(params)) continue;
            runNewPages.push(params);
            send({
              jsonrpc: "2.0",
              id,
              result: {
                page_id: `program-${runNewPages.length}`,
                session_id: "session-1",
              },
            });
          } else if (method === "run.abort") {
            send({ jsonrpc: "2.0", id, result: {} });
          } else if (method === undefined && typeof id === "string") {
            handled += 1;
            if (handled === 2) resolveHandled?.();
          }
        }
      },
      close() {
        closeReadable?.();
      },
    });

    const attemptCrawl = new Crawl();
    const pageLabel = attemptCrawl.label("page");
    attemptCrawl.handle(pageLabel, async (ctx) => {
      await ctx.page.session().newPage();
    });

    const foxhound = await connectOver({ readable, writable });
    const run = await foxhound.startCrawl(attemptCrawl, {
      seeds: [seed("https://shop.test/req-a", pageLabel)],
      runId: "run-ts-attempt",
    });
    await allHandled;
    await run.newPage();
    await run.close();
    await foxhound.close();

    expect(sessionNewPages).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          session_id: "session-1",
          attempt: { crawl_request_id: "req-a", lease_epoch: 1 },
        }),
        expect.objectContaining({
          session_id: "session-1",
          attempt: { crawl_request_id: "req-b", lease_epoch: 2 },
        }),
      ]),
    );
    expect(sessionNewPages).toHaveLength(2);
    expect(runNewPages).toHaveLength(1);
    expect(runNewPages[0]).not.toHaveProperty("attempt");
  });

  test(
    "exposes typed payload, depth, attempt, tier(), response, skip() and retry() on CrawlContext",
    { tags: ["story:11-1026", "story:11-1029", "story:11-1032"] },
    async () => {
      const encoder = new TextEncoder();
      const decoder = new TextDecoder();
      let emit: ((chunk: Uint8Array) => void) | undefined;
      let closeReadable: (() => void) | undefined;
      const readable = new ReadableStream<Uint8Array>({
        start(controller) {
          emit = (chunk) => controller.enqueue(chunk);
          closeReadable = () => controller.close();
        },
      });
      const send = (message: Record<string, unknown>): void => {
        emit?.(encoder.encode(`${JSON.stringify(message)}\n`));
      };
      const replies = new Map<string, Record<string, unknown>>();
      let resolveHandled: (() => void) | undefined;
      const allHandled = new Promise<void>((resolve) => {
        resolveHandled = resolve;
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
            if (!line.trim()) continue;
            const parsed: unknown = JSON.parse(line);
            if (!isRecord(parsed)) continue;
            const id = parsed["id"];
            const method = parsed["method"];
            if (method === "hello") {
              send({
                jsonrpc: "2.0",
                id,
                result: {
                  protocol_version: "0.1",
                  product: "foxhound",
                  product_version: "0.0.0",
                  engine_instance: "inst",
                },
              });
            } else if (method === "crawl.start") {
              send({
                jsonrpc: "2.0",
                id,
                result: {
                  run_id: "run-ctx",
                  lifecycle: "running",
                  needs: "foxhound",
                  started_as: "new",
                },
              });
              for (const [reqId, depth, attempt, tier] of [
                ["req-skip", 2, 1, "http"],
                ["req-retry", 3, 2, "custom_tier"],
              ] as const) {
                send({
                  jsonrpc: "2.0",
                  id: `srv-${reqId}`,
                  method: "crawl_request.handle",
                  params: {
                    run_id: "run-ctx",
                    crawl_request: {
                      id: reqId,
                      url: `https://shop.test/${reqId}`,
                      label: "book",
                      method: "GET",
                      depth,
                      payload: { sku: reqId },
                    },
                    attempt,
                    lease_epoch: 1,
                    page_id: `page-${reqId}`,
                    session: { id: "session-1", proxy_tier: "none", revalidate: false },
                    tier,
                    response: {
                      url: `https://shop.test/final/${reqId}`,
                      status: 200,
                      status_text: "OK",
                      headers: { "content-type": "text/html" },
                      encoding: "UTF-8",
                      request_id: `doc-${reqId}`,
                      from_service_worker: false,
                      redirect_chain: [
                        { url: `https://shop.test/${reqId}`, status: 302, refresh: false },
                        { url: `https://shop.test/bounce/${reqId}`, status: 200, refresh: true },
                      ],
                    },
                  },
                });
              }
            } else if (method === "run.abort") {
              send({ jsonrpc: "2.0", id, result: {} });
            } else if (method === undefined && typeof id === "string") {
              replies.set(id, parsed);
              if (replies.size === 2) resolveHandled?.();
            }
          }
        },
        close() {
          closeReadable?.();
        },
      });

      const c = new Crawl();
      const book = c.label("book", { payload: z.object({ sku: z.string() }) });
      const observed: unknown[] = [];
      let caughtSkip: unknown;
      let postSkipError: unknown;
      let caughtRetry: unknown;
      c.handle(book, async (ctx) => {
        for (const forbidden of [
          "log",
          "session",
          "sendRequest",
          "locator",
          "$",
          "extendTimeout",
        ]) {
          expect(forbidden in ctx).toBe(false);
        }
        observed.push({
          sku: ctx.request.payload.sku,
          depth: ctx.request.depth,
          attempt: ctx.request.attempt,
          tier: ctx.tier(),
          status: ctx.response.status(),
          url: ctx.response.url(),
          hops: ctx.response.redirectChain(),
        });
        if (ctx.request.id === "req-skip") {
          try {
            ctx.skip("out of stock");
          } catch (err) {
            caughtSkip = err;
            try {
              await ctx.enqueue("/after", book, { sku: "after" });
            } catch (afterErr) {
              postSkipError = afterErr;
            }
          }
          return;
        }
        try {
          ctx.retry("rate limited");
        } catch (err) {
          caughtRetry = err;
        }
      });

      const foxhound = await connectOver({ readable, writable });
      const run = await foxhound.startCrawl(c, {
        seeds: [seed("https://shop.test/req-skip", book, { sku: "req-skip" })],
        runId: "run-ctx",
      });
      await allHandled;
      await run.close();
      await foxhound.close();

      expect(caughtSkip).toBeInstanceOf(AttemptEndedError);
      expect(postSkipError).toBeInstanceOf(AttemptEndedError);
      expect(caughtRetry).toBeInstanceOf(RetryRequestedError);

      expect(observed).toEqual([
        {
          sku: "req-skip",
          depth: 2,
          attempt: 1,
          tier: "http",
          status: 200,
          url: "https://shop.test/final/req-skip",
          hops: [
            { url: "https://shop.test/req-skip", status: 302, refresh: false },
            { url: "https://shop.test/bounce/req-skip", status: 200, refresh: true },
          ],
        },
        {
          sku: "req-retry",
          depth: 3,
          attempt: 2,
          tier: "custom_tier",
          status: 200,
          url: "https://shop.test/final/req-retry",
          hops: [
            { url: "https://shop.test/req-retry", status: 302, refresh: false },
            { url: "https://shop.test/bounce/req-retry", status: 200, refresh: true },
          ],
        },
      ]);
      expect(replies.get("srv-req-skip")).toMatchObject({
        result: { skipped: { message: "out of stock" } },
      });
      expect(replies.get("srv-req-retry")).toMatchObject({
        error: {
          message: expect.stringContaining("rate limited"),
          data: { code: "retry_requested", retryable: true },
        },
      });
    },
  );
});
