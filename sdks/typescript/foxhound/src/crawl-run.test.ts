// A crawl's own report and progress (ADR 0120) on the Scripted engine (ADR
// 0069): `startCrawl` sends the crawl's Run ID, tags and Limits, and its
// Run's `progress()`, `stop()`, `report()` and `finish()` answer Foxhound's
// `CrawlRunProgress` and `CrawlRunReport`, the crawl's own parts in
// camelCase and its instants as dates, beside every Run's parts.
import { playScript, test } from "@goodfetch/test-support";
import { describe, expect, expectTypeOf } from "vitest";
import { crawl, listing } from "../tests/programs/two-page-types.ts";
import {
  Crawl,
  seed,
  type CrawlRun,
  type CrawlRunProgress,
  type CrawlRunReport,
  type ResponseUnavailableError,
} from "./index.ts";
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
});
