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
  BrowserRequiredError,
  Crawl,
  LabelUnknownError,
  PayloadInvalidError,
  ResponseNotDocumentError,
  ResponsesNotKeptError,
  RetryRequestedError,
  SitePreferencesRefusedError,
  seed,
  type AbortedDiscoveryRequest,
  type CrawlContext,
  type CrawlRun,
  type CrawlRunProgress,
  type CrawlRunReport,
  type DiscoveryClickRefusal,
  type EnqueuedLinksByClickingElements,
  type FetchTier,
  type ResponseUnavailableError,
} from "./index.ts";
import type { InFlightWait } from "./generated/types.ts";
import { z } from "zod";
import { connectOver } from "./testing.ts";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function endedReasonOf(error: unknown): string | undefined {
  if (!(error instanceof AttemptEndedError)) return undefined;
  return typeof error.details?.reason === "string" ? error.details.reason : undefined;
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

  test(
    "handles crawl.content_types response_not_document and keptResponse/keptResponses with responses_not_kept",
    { tags: ["story:11-1030", "story:11-1031"] },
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
      let startParams: Record<string, unknown> | undefined;
      let resolveHandled: (() => void) | undefined;
      const allHandled = new Promise<void>((resolve) => {
        resolveHandled = resolve;
      });
      let buffer = "";
      const pdfBytes = encoder.encode("%PDF-1.7\nbody");
      const jsonBytes = encoder.encode('{"items":[1,2]}');
      const tmp = await import("node:fs/promises");
      const os = await import("node:os");
      const path = await import("node:path");
      const dir = await tmp.mkdtemp(path.join(os.tmpdir(), "gf-ts-1476-"));
      const pdfPath = path.join(dir, "report.pdf");
      const jsonPath = path.join(dir, "data.json");
      await tmp.writeFile(pdfPath, pdfBytes);
      await tmp.writeFile(jsonPath, jsonBytes);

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
            const params = isRecord(parsed["params"]) ? parsed["params"] : undefined;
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
              startParams = params;
              send({
                jsonrpc: "2.0",
                id,
                result: {
                  run_id: "run-1476",
                  lifecycle: "running",
                  needs: "foxhound",
                  started_as: "new",
                },
              });
              for (const [reqId, label, url, ct] of [
                ["req-pdf", "pdf", "https://files.test/report.pdf", "application/pdf"],
                ["req-keep", "keeping", "https://access.test/page-events", "text/html"],
                ["req-none", "not_keeping", "https://access.test/plain", "text/html"],
              ] as const) {
                send({
                  jsonrpc: "2.0",
                  id: `srv-${reqId}`,
                  method: "crawl_request.handle",
                  params: {
                    run_id: "run-1476",
                    crawl_request: {
                      id: reqId,
                      url,
                      label,
                      method: "GET",
                      depth: 0,
                    },
                    attempt: 1,
                    lease_epoch: 1,
                    page_id: `page-${reqId}`,
                    session: { id: "session-1", proxy_tier: "none", revalidate: false },
                    tier: label === "pdf" ? "http" : "browser",
                    response: {
                      url,
                      status: 200,
                      status_text: "OK",
                      headers: { "content-type": ct },
                      encoding: null,
                      request_id: `doc-${reqId}`,
                      from_service_worker: false,
                      redirect_chain: [],
                    },
                  },
                });
              }
            } else if (method === "page.content" || method === "locator.wait_for") {
              send({
                jsonrpc: "2.0",
                id,
                error: {
                  code: -32000,
                  message: `\`${method}\` reads the page's document, but its response is \`application/pdf\`, which holds none.`,
                  data: {
                    code: "response_not_document",
                    group: "program",
                    retryable: false,
                    content_type: "application/pdf",
                    call: method,
                    fix: "Read the body from the handler's response (`ctx.response`); its page holds no document.",
                  },
                },
              });
            } else if (method === "response.body") {
              const reqId = params?.["request_id"];
              const isPdf = reqId === "doc-req-pdf";
              send({
                jsonrpc: "2.0",
                id,
                result: {
                  run_id: "run-1476",
                  body: isPdf ? "a".repeat(64) : "b".repeat(64),
                  path: isPdf ? pdfPath : jsonPath,
                  size: isPdf ? pdfBytes.byteLength : jsonBytes.byteLength,
                  encoding: "UTF-8",
                },
              });
            } else if (method === "crawl_request.kept_response") {
              if (params?.["crawl_request_id"] === "req-none") {
                send({
                  jsonrpc: "2.0",
                  id,
                  error: {
                    code: -32000,
                    message: "The Label `not_keeping` keeps no responses.",
                    data: {
                      code: "responses_not_kept",
                      group: "program",
                      retryable: false,
                      label: "not_keeping",
                      fix: "set `fetch.kept_responses.urls` on the Label `not_keeping` or on the Run",
                    },
                  },
                });
              } else {
                send({
                  jsonrpc: "2.0",
                  id,
                  result: {
                    url: "https://access.test/page-events/data.json",
                    status: 200,
                    status_text: "OK",
                    headers: { "content-type": "application/json" },
                    encoding: "UTF-8",
                    request_id: "kept-json-1",
                    from_service_worker: false,
                    redirect_chain: [],
                  },
                });
              }
            } else if (method === "crawl_request.kept_responses") {
              if (params?.["crawl_request_id"] === "req-none") {
                send({
                  jsonrpc: "2.0",
                  id,
                  error: {
                    code: -32000,
                    message: "The Label `not_keeping` keeps no responses.",
                    data: {
                      code: "responses_not_kept",
                      group: "program",
                      retryable: false,
                      label: "not_keeping",
                      fix: "set `fetch.kept_responses.urls` on the Label `not_keeping` or on the Run",
                    },
                  },
                });
              } else {
                send({
                  jsonrpc: "2.0",
                  id,
                  result: {
                    responses: [
                      {
                        url: "https://access.test/page-events/data.json",
                        status: 200,
                        status_text: "OK",
                        headers: { "content-type": "application/json" },
                        encoding: "UTF-8",
                        request_id: "kept-json-1",
                        from_service_worker: false,
                        redirect_chain: [],
                      },
                    ],
                  },
                });
              }
            } else if (method === "run.abort") {
              send({ jsonrpc: "2.0", id, result: {} });
            } else if (method === undefined && typeof id === "string") {
              replies.set(id, parsed);
              if (replies.size === 3) resolveHandled?.();
            }
          }
        },
        close() {
          closeReadable?.();
        },
      });

      const c = new Crawl();
      const pdf = c.label("pdf", {
        settings: { crawl: { contentTypes: ["application/pdf"] } },
      });
      const keeping = c.label("keeping", {
        settings: {
          fetch: {
            tier: "browser",
            keptResponses: { urls: ["**/page-events/data.json"] },
          },
        },
      });
      const notKeeping = c.label("not_keeping", {
        settings: { fetch: { tier: "browser" } },
      });

      let readPdf: Uint8Array | undefined;
      const docErrors: ResponseNotDocumentError[] = [];
      let keptJson: unknown;
      let listedCount = 0;
      const notKeptErrors: ResponsesNotKeptError[] = [];

      c.handle(pdf, async (ctx) => {
        readPdf = await ctx.response.body();
        for (const call of [() => ctx.page.content(), () => ctx.page.locator("body").waitFor()]) {
          try {
            await call();
          } catch (err) {
            if (!(err instanceof ResponseNotDocumentError)) throw err;
            docErrors.push(err);
          }
        }
      });
      c.handle(keeping, async (ctx) => {
        const resp = await ctx.keptResponse({ kind: "glob", pattern: "**/page-events/data.json" });
        keptJson = await resp.json();
        const listed = await ctx.keptResponses();
        listedCount = listed.length;
      });
      c.handle(notKeeping, async (ctx) => {
        for (const call of [
          () => ctx.keptResponse({ kind: "glob", pattern: "**/page-events/data.json" }),
          () => ctx.keptResponses(),
        ]) {
          try {
            await call();
          } catch (err) {
            if (!(err instanceof ResponsesNotKeptError)) throw err;
            notKeptErrors.push(err);
          }
        }
      });

      const foxhound = await connectOver({ readable, writable });
      const run = await foxhound.startCrawl(c, {
        seeds: [seed("https://files.test/report.pdf", pdf)],
        runId: "run-1476",
      });
      await allHandled;
      await run.close();
      await foxhound.close();
      await tmp.rm(dir, { recursive: true, force: true });

      expect(startParams).toMatchObject({
        labels: {
          pdf: { settings: { crawl: { content_types: ["application/pdf"] } } },
          keeping: {
            settings: {
              fetch: {
                tier: "browser",
                kept_responses: { urls: ["**/page-events/data.json"] },
              },
            },
          },
        },
      });
      expect(readPdf).toBeInstanceOf(Uint8Array);
      expect(Array.from(readPdf ?? [])).toEqual(Array.from(pdfBytes));
      expect(docErrors).toHaveLength(2);
      for (const err of docErrors) {
        expect(err).toBeInstanceOf(ResponseNotDocumentError);
        expect(err.typedDetails?.contentType).toBe("application/pdf");
        expect(err.fix).toContain("ctx.response");
      }
      expect(keptJson).toEqual({ items: [1, 2] });
      expect(listedCount).toBe(1);
      expect(notKeptErrors).toHaveLength(2);
      for (const err of notKeptErrors) {
        expect(err).toBeInstanceOf(ResponsesNotKeptError);
        expect(err.typedDetails?.label).toBe("not_keeping");
        expect(err.fix).toContain("fetch.kept_responses.urls");
      }
    },
  );

  test(
    "fails stale contexts and un-awaited enqueues with attempt_ended reason, unwinds skip/retry, and preserves GoodfetchError vs handler_failed",
    { tags: ["story:11-1033", "story:11-1034", "story:11-1035"] },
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
      const enqueueCalls: string[] = [];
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
            if (newline === -1) break;
            const line = buffer.slice(0, newline);
            buffer = buffer.slice(newline + 1);
            if (!line.trim()) continue;
            const parsed: unknown = JSON.parse(line);
            if (!isRecord(parsed)) continue;
            const id = parsed.id;
            const method = parsed.method;
            if (typeof method === "string" && id !== undefined) {
              if (method === "hello") {
                send({
                  jsonrpc: "2.0",
                  id,
                  result: {
                    protocol_version: "0.1",
                    product: "foxhound",
                    product_version: "0.1.0",
                    engine_instance: "01J0000000000000000000000",
                    resolved_settings: [],
                  },
                });
              } else if (method === "crawl.start") {
                send({
                  jsonrpc: "2.0",
                  id,
                  result: {
                    run_id: "run-1477",
                    lifecycle: "running",
                    started_as: "new",
                    needs: "foxhound",
                    seeds: [{ added: true, id: "1", url: "https://shop.test/store" }],
                  },
                });
                const dispatch = (
                  srvId: string,
                  reqId: string,
                  url: string,
                  label: string,
                  epoch: number,
                ): void => {
                  send({
                    jsonrpc: "2.0",
                    id: srvId,
                    method: "crawl_request.handle",
                    params: {
                      run_id: "run-1477",
                      crawl_request: {
                        id: reqId,
                        url,
                        label,
                        method: "GET",
                        depth: 0,
                      },
                      attempt: 1,
                      lease_epoch: epoch,
                      page_id: `page-${reqId}`,
                      session: { id: "s1", pool: "run" },
                      tier: "http",
                    },
                  });
                };
                dispatch("srv-store", "req-store", "https://shop.test/store", "page", 1);
              } else if (method === "crawl_request.enqueue") {
                if (isRecord(parsed.params) && typeof parsed.params.crawl_request_id === "string") {
                  enqueueCalls.push(parsed.params.crawl_request_id);
                }
                // Deliberately hold reply until aborted by handler return to test
                // un-awaited `ctx.enqueue(...)` failing with `attempt_ended`.
              } else if (
                method === "run.close" ||
                method === "run.abort" ||
                method === "connection.close"
              ) {
                send({ jsonrpc: "2.0", id, result: {} });
              }
            } else if (typeof id === "string") {
              replies.set(id, parsed);
              if (id === "srv-store") {
                for (const [srvId, reqId, url, label, epoch] of [
                  ["srv-stale", "req-stale", "https://shop.test/stale", "page", 2],
                  ["srv-skip", "req-skip", "https://shop.test/skip", "page", 3],
                  ["srv-retry", "req-retry", "https://shop.test/retry", "page", 4],
                  ["srv-bug", "req-bug", "https://shop.test/bug", "page", 5],
                  ["srv-gf", "req-gf", "https://shop.test/gf", "page", 6],
                ] as const) {
                  send({
                    jsonrpc: "2.0",
                    id: srvId,
                    method: "crawl_request.handle",
                    params: {
                      run_id: "run-1477",
                      crawl_request: { id: reqId, url, label, method: "GET", depth: 0 },
                      attempt: 1,
                      lease_epoch: epoch,
                      page_id: `page-${reqId}`,
                      session: { id: "s1", pool: "run" },
                      tier: "http",
                    },
                  });
                }
              }
              if (replies.size === 6) resolveHandled?.();
            }
          }
        },
        close() {
          closeReadable?.();
        },
      });

      const c = new Crawl();
      const page = c.label("page");
      let storedCtx: CrawlContext | undefined;
      let unawaitedPromise: Promise<unknown> | undefined;
      let staleError: unknown;
      let postSkipError: unknown;
      let postRetryError: unknown;

      c.handle(page, async (ctx) => {
        expectTypeOf<ReturnType<CrawlContext["skip"]>>().toBeNever();
        expectTypeOf<ReturnType<CrawlContext["retry"]>>().toBeNever();

        if (ctx.request.id === "req-store") {
          storedCtx = ctx;
          // Intentionally un-awaited enqueue: must reject with AttemptEndedError
          // once the handler returns.
          unawaitedPromise = ctx.enqueue("https://shop.test/unawaited", page);
          return;
        }
        if (ctx.request.id === "req-stale") {
          try {
            await storedCtx?.enqueue("https://shop.test/from-stale", page);
          } catch (err) {
            staleError = err;
          }
          return;
        }
        if (ctx.request.id === "req-skip") {
          try {
            ctx.skip("not wanted");
          } catch {
            try {
              await ctx.enqueue("https://shop.test/after-skip", page);
            } catch (err) {
              postSkipError = err;
            }
          }
          return;
        }
        if (ctx.request.id === "req-retry") {
          try {
            ctx.retry("try later");
          } catch {
            try {
              await ctx.enqueue("https://shop.test/after-retry", page);
            } catch (err) {
              postRetryError = err;
            }
          }
          return;
        }
        if (ctx.request.id === "req-bug") {
          const bug = new TypeError("missing sku");
          bug.stack = "TypeError: missing sku\n    at handler (shop.ts:12:5)";
          throw bug;
        }
        if (ctx.request.id === "req-gf") {
          throw new ResponsesNotKeptError("not kept", { details: { label: "page" } });
        }
      });

      const foxhound = await connectOver({ readable, writable });
      const run = await foxhound.startCrawl(c, {
        seeds: [seed("https://shop.test/store", page)],
        runId: "run-1477",
      });
      await allHandled;
      let unawaitedError: unknown;
      try {
        await unawaitedPromise;
      } catch (err) {
        unawaitedError = err;
      }
      await run.close();
      await foxhound.close();

      expect(unawaitedError).toBeInstanceOf(AttemptEndedError);
      expect(endedReasonOf(unawaitedError)).toBe("returned");
      expect(staleError).toBeInstanceOf(AttemptEndedError);
      expect(endedReasonOf(staleError)).toBe("returned");
      expect(postSkipError).toBeInstanceOf(AttemptEndedError);
      expect(endedReasonOf(postSkipError)).toBe("skipped");
      expect(postRetryError).toBeInstanceOf(AttemptEndedError);
      expect(endedReasonOf(postRetryError)).toBe("retry_requested");
      // The stale context call never even reached the wire.
      expect(enqueueCalls).toEqual(["req-store"]);

      expect(replies.get("srv-skip")).toMatchObject({
        result: { skipped: { message: "not wanted" } },
      });
      expect(replies.get("srv-retry")).toMatchObject({
        error: {
          message: expect.stringContaining("try later"),
          data: { code: "retry_requested", retryable: true },
        },
      });
      expect(replies.get("srv-bug")).toMatchObject({
        error: {
          data: {
            code: "handler_failed",
            exception_type: "TypeError",
            exception_message: "missing sku",
            exception_stack: expect.stringContaining("shop.ts:12:5"),
          },
        },
      });
      expect(replies.get("srv-gf")).toMatchObject({
        error: {
          data: {
            code: "responses_not_kept",
            retryable: false,
          },
        },
      });
    },
  );

  test(
    "forwards escaped SitePreferencesRefusedError with { url, reason }, exposes page.lend() and types inFlight waiting",
    { tags: ["story:11-1038", "story:11-1039", "story:11-1040"] },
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
      const handled = new Promise<void>((resolve) => {
        resolveHandled = resolve;
      });
      let buffer = "";
      const writable = new WritableStream<Uint8Array>({
        write(chunk) {
          buffer += decoder.decode(chunk, { stream: true });
          for (;;) {
            const newline = buffer.indexOf("\n");
            if (newline === -1) break;
            const line = buffer.slice(0, newline);
            buffer = buffer.slice(newline + 1);
            if (!line.trim()) continue;
            const parsed: unknown = JSON.parse(line);
            if (!isRecord(parsed)) continue;
            const id = parsed.id;
            const method = parsed.method;
            if (typeof method === "string" && id !== undefined) {
              if (method === "hello") {
                send({
                  jsonrpc: "2.0",
                  id,
                  result: {
                    protocol_version: "0.1",
                    product: "foxhound",
                    product_version: "0.1.0",
                    engine_instance: "01J0000000000000000000000",
                    resolved_settings: [],
                  },
                });
              } else if (method === "crawl.start") {
                send({
                  jsonrpc: "2.0",
                  id,
                  result: {
                    run_id: "run-1479",
                    lifecycle: "running",
                    started_as: "new",
                    needs: "foxhound",
                    seeds: [
                      { added: true, id: "1", url: "https://1.access-policy.test/catalog/1" },
                    ],
                  },
                });
                send({
                  jsonrpc: "2.0",
                  id: "srv-refused",
                  method: "crawl_request.handle",
                  params: {
                    run_id: "run-1479",
                    crawl_request: {
                      id: "req-refused",
                      url: "https://1.access-policy.test/catalog/1",
                      label: "page",
                      method: "GET",
                      depth: 0,
                    },
                    attempt: 1,
                    lease_epoch: 1,
                    tier: "http",
                    page_id: "page-1",
                    session: { id: "s1", pool: "run" },
                    response: {
                      url: "https://1.access-policy.test/catalog/1",
                      status: 200,
                      headers: [],
                      body_id: "body-1",
                      redirect_chain: [],
                    },
                  },
                });
              } else if (method === "page.goto") {
                send({
                  jsonrpc: "2.0",
                  id,
                  error: {
                    code: -32004,
                    message: "disallowed by robots.txt",
                    data: {
                      code: "site_preferences_refused",
                      retryable: false,
                      url: "https://1.access-policy.test/private/catalog/2",
                      reason: "robots_txt",
                    },
                  },
                });
              } else if (method === "run.progress") {
                send({
                  jsonrpc: "2.0",
                  id,
                  result: {
                    run_id: "run-1479",
                    lifecycle: "running",
                    at: "2026-01-01T00:00:02Z",
                    epoch: 1,
                    pauses: [],
                    position: 1,
                    writer: "live",
                    in_flight: [
                      {
                        request_id: "req-refused",
                        url: "https://1.access-policy.test/catalog/1",
                        phase: "waiting_for_permit",
                        tier: "http",
                        attempt: 1,
                        started_at: "2026-01-01T00:00:01Z",
                        waiting: {
                          reason: "domain_delay",
                          setting: {
                            key: "politeness.domain.delay",
                            value: 3500,
                            layer: "run",
                          },
                        },
                      },
                    ],
                    last: true,
                  },
                });
              } else if (
                method === "run.close" ||
                method === "run.abort" ||
                method === "connection.close"
              ) {
                send({ jsonrpc: "2.0", id, result: {} });
              } else {
                send({ jsonrpc: "2.0", id, result: {} });
              }
            } else if (typeof id === "string" && id === "srv-refused") {
              replies.set(id, parsed);
              resolveHandled?.();
            }
          }
        },
        close() {
          closeReadable?.();
        },
      });

      const c = new Crawl();
      const page = c.label("page");
      let sawLend = false;
      c.handle(page, async (ctx) => {
        sawLend = typeof ctx.page.lend === "function";
        await ctx.page.goto("https://1.access-policy.test/private/catalog/2");
      });

      const foxhound = await connectOver({ readable, writable });
      const run = await foxhound.startCrawl(c, {
        seeds: [seed("https://1.access-policy.test/catalog/1", page)],
        runId: "run-1479",
      });
      await handled;
      let observedWait: InFlightWait | null | undefined;
      for await (const step of run.progress()) {
        observedWait = step.inFlight?.[0]?.waiting;
        break;
      }
      await run.close();
      await foxhound.close();

      expect(sawLend).toBe(true);
      expect(replies.get("srv-refused")).toMatchObject({
        error: {
          data: {
            code: "site_preferences_refused",
            retryable: false,
            url: "https://1.access-policy.test/private/catalog/2",
            reason: "robots_txt",
          },
        },
      });
      expect(observedWait).toEqual({
        reason: "domain_delay",
        setting: {
          key: "politeness.domain.delay",
          value: 3500,
          layer: "run",
        },
      });
      expectTypeOf<CrawlContext<unknown>["page"]["lend"]>().toBeFunction();
      expectTypeOf(
        new SitePreferencesRefusedError("refused"),
      ).toEqualTypeOf<SitePreferencesRefusedError>();
    },
  );

  test(
    "same handler reads a book through ctx.page.getByRole, getByText, and page.read on http and browser with identical Records in one Run",
    { tags: ["story:11-1026", "story:11-1027"] },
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

      const seenCalls: { method: string; params: Record<string, unknown> }[] = [];
      const pushedByTier = new Map<string, Record<string, unknown>[]>();
      const replies = new Map<string, Record<string, unknown>>();
      let resolveHandled: (() => void) | undefined;
      const handled = new Promise<void>((resolve) => {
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
            const params = isRecord(parsed["params"]) ? parsed["params"] : {};
            if (typeof method === "string") {
              seenCalls.push({ method, params });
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
                    run_id: "run-1474-ts",
                    lifecycle: "running",
                    needs: "foxhound",
                    started_as: "new",
                  },
                });
                for (const [reqId, tier, pageId] of [
                  ["req-http", "http", "page-http"],
                  ["req-browser", "browser", "page-browser"],
                ] as const) {
                  send({
                    jsonrpc: "2.0",
                    id: `srv-${reqId}`,
                    method: "crawl_request.handle",
                    params: {
                      run_id: "run-1474-ts",
                      crawl_request: {
                        id: reqId,
                        url: "https://sitemap-seed.test/books/1",
                        label: "book",
                        method: "GET",
                        depth: 0,
                      },
                      attempt: 1,
                      lease_epoch: 1,
                      tier,
                      page_id: pageId,
                      session: { id: "s1", proxy_tier: "none", revalidate: false },
                      response: {
                        url: "https://sitemap-seed.test/books/1",
                        status: 200,
                        status_text: "OK",
                        headers: { "content-type": "text/html" },
                        encoding: "UTF-8",
                        request_id: `doc-${reqId}`,
                        from_service_worker: false,
                        redirect_chain: [],
                      },
                    },
                  });
                }
              } else if (method === "locator.count") {
                send({ jsonrpc: "2.0", id, result: { count: 1 } });
              } else if (method === "locator.is_visible") {
                send({ jsonrpc: "2.0", id, result: { value: true } });
              } else if (method === "locator.is_hidden") {
                send({ jsonrpc: "2.0", id, result: { value: false } });
              } else if (method === "page.read") {
                send({
                  jsonrpc: "2.0",
                  id,
                  result: {
                    values: { title: "The Monograph" },
                    value_transforms: {},
                    unread: [],
                  },
                });
              } else if (method === "crawl_request.push") {
                const reqId = String(params["crawl_request_id"]);
                const tier = reqId === "req-http" ? "http" : "browser";
                const records = Array.isArray(params["records"])
                  ? params["records"].filter(isRecord)
                  : [];
                pushedByTier.set(tier, records);
                send({ jsonrpc: "2.0", id, result: {} });
              } else {
                send({ jsonrpc: "2.0", id, result: {} });
              }
            } else if (typeof id === "string" && id.startsWith("srv-")) {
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
      const book = c.label("book");
      const books = c.dataset("books", {
        schema: z.object({
          title: z.string(),
          headingCount: z.number(),
          headingVisible: z.boolean(),
          headingHidden: z.boolean(),
          textVisible: z.boolean(),
        }),
      });
      c.handle(book, async (ctx) => {
        const heading = ctx.page.getByRole("heading", { level: 1 });
        const headingCount = await heading.count();
        const headingVisible = await heading.isVisible();
        const headingHidden = await heading.isHidden();
        const read = await ctx.page.read({
          title: { locator: { kind: "css", selector: "h1.title" } },
        });
        const title = String(read.values["title"]);
        const textVisible = await ctx.page.getByText(title, { exact: true }).isVisible();
        await ctx.push(books, {
          title,
          headingCount,
          headingVisible,
          headingHidden,
          textVisible,
        });
      });

      const foxhound = await connectOver({ readable, writable });
      const run = await foxhound.startCrawl(c, {
        seeds: [seed("https://sitemap-seed.test/books/1", book)],
        runId: "run-1474-ts",
      });
      await handled;
      await run.close();
      await foxhound.close();

      expect(pushedByTier.get("http")).toEqual(pushedByTier.get("browser"));
      expect(pushedByTier.get("http")).toEqual([
        {
          title: "The Monograph",
          headingCount: 1,
          headingVisible: true,
          headingHidden: false,
          textVisible: true,
        },
      ]);
      // Locator calls bound to each attempt's page without opening a second Run.
      expect(seenCalls.filter((entry) => entry.method === "run.start")).toHaveLength(0);
      expect(seenCalls.filter((entry) => entry.method === "locator.count")).toEqual([
        {
          method: "locator.count",
          params: {
            locator: {
              page_id: "page-http",
              selector: "",
              by: { kind: "role", role: "heading", level: 1 },
            },
          },
        },
        {
          method: "locator.count",
          params: {
            locator: {
              page_id: "page-browser",
              selector: "",
              by: { kind: "role", role: "heading", level: 1 },
            },
          },
        },
      ]);
    },
  );

  test(
    "enqueueLinksByClickingElements sends options/payload, returns links/aborted/refused, and validates label/payload",
    {
      tags: ["story:11-1028", "operation:crawl_request.enqueue_links_by_clicking_elements"],
    },
    async () => {
      const encoder = new TextEncoder();
      const decoder = new TextDecoder();
      let controllerRef: ReadableStreamDefaultController<Uint8Array> | undefined;
      let closeReadable: (() => void) | undefined;
      const send = (message: Record<string, unknown>) => {
        controllerRef?.enqueue(encoder.encode(`${JSON.stringify(message)}\n`));
      };
      const readable = new ReadableStream<Uint8Array>({
        start(controller) {
          controllerRef = controller;
          closeReadable = () => {
            try {
              controller.close();
            } catch {
              // already closed
            }
          };
        },
      });

      const seenCalls: Array<{ method: string; params: Record<string, unknown> }> = [];
      let resolveHandled: (() => void) | undefined;
      const handled = new Promise<void>((resolve) => {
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
            const raw: unknown = JSON.parse(line);
            if (!isRecord(raw)) continue;
            const parsed = raw;
            const id = parsed["id"];
            const method = parsed["method"];
            const params = isRecord(parsed["params"]) ? parsed["params"] : {};
            if (typeof method === "string") {
              seenCalls.push({ method, params });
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
                    run_id: "run-1475-click-ts",
                    lifecycle: "running",
                    needs: "foxhound",
                    started_as: "new",
                  },
                });
                send({
                  jsonrpc: "2.0",
                  id: "srv-browser",
                  method: "crawl_request.handle",
                  params: {
                    run_id: "run-1475-click-ts",
                    crawl_request: {
                      id: "req-browser",
                      url: "https://shop.test/",
                      label: "home",
                      method: "GET",
                      depth: 0,
                    },
                    attempt: 1,
                    lease_epoch: 1,
                    tier: "browser",
                    page_id: "page-browser",
                    session: { id: "s1", proxy_tier: "none", revalidate: false },
                    response: {
                      url: "https://shop.test/",
                      status: 200,
                      status_text: "OK",
                      headers: { "content-type": "text/html" },
                      encoding: "UTF-8",
                      request_id: "doc-browser",
                      from_service_worker: false,
                      redirect_chain: [],
                    },
                  },
                });
              } else if (method === "crawl_request.enqueue_links_by_clicking_elements") {
                send({
                  jsonrpc: "2.0",
                  id,
                  result: {
                    links: [
                      {
                        kind: "added",
                        id: "cr-1",
                        url: "https://shop.test/item/1",
                      },
                    ],
                    aborted: [
                      {
                        kind: "unsafe_request_aborted",
                        method: "POST",
                        url: "https://shop.test/place-order",
                      },
                    ],
                    refused: [
                      {
                        index: 2,
                        code: "deadline_exceeded",
                        message: "element disabled",
                      },
                    ],
                  },
                });
              } else {
                send({ jsonrpc: "2.0", id, result: {} });
              }
            } else if (id === "srv-browser") {
              resolveHandled?.();
            }
          }
        },
        close() {
          closeReadable?.();
        },
      });

      const otherCrawl = new Crawl();
      const foreign = otherCrawl.label("foreign");

      const c = new Crawl();
      const home = c.label("home");
      const item = c.label("item", { payload: z.object({ source: z.string() }) });
      let clickResult: EnqueuedLinksByClickingElements | undefined;
      let unknownError: unknown;
      let invalidError: unknown;

      c.handle(home, async (ctx) => {
        const buttons = ctx.page.locator("button.nav");
        try {
          await ctx.enqueueLinksByClickingElements(buttons, foreign);
        } catch (error) {
          unknownError = error;
        }
        try {
          // @ts-expect-error runtime payload schema refusal check
          await ctx.enqueueLinksByClickingElements(buttons, item, { source: 42 });
        } catch (error) {
          invalidError = error;
        }
        clickResult = await ctx.enqueueLinksByClickingElements(
          buttons,
          item,
          { source: "click" },
          {
            include: ["/item/*"],
            exclude: ["/item/excluded"],
            limit: 5,
            priority: 3,
          },
        );
      });
      c.handle(item, async () => undefined);

      const foxhound = await connectOver({ readable, writable });
      const run = await foxhound.startCrawl(c, {
        seeds: [seed("https://shop.test/", home)],
        runId: "run-1475-click-ts",
      });
      await handled;
      await run.close();
      await foxhound.close();

      expect(unknownError).toBeInstanceOf(LabelUnknownError);
      expect(invalidError).toBeInstanceOf(PayloadInvalidError);
      expect(clickResult).toEqual({
        links: [
          {
            kind: "added",
            id: "cr-1",
            url: "https://shop.test/item/1",
          },
        ],
        aborted: [
          {
            kind: "unsafe_request_aborted",
            method: "POST",
            url: "https://shop.test/place-order",
          },
        ],
        refused: [
          {
            index: 2,
            code: "deadline_exceeded",
            message: "element disabled",
          },
        ],
      });
      const aborted: AbortedDiscoveryRequest | undefined = clickResult?.aborted?.[0];
      const refused: DiscoveryClickRefusal | undefined = clickResult?.refused?.[0];
      expect(aborted?.kind).toBe("unsafe_request_aborted");
      expect(refused?.index).toBe(2);

      expect(
        seenCalls.filter(
          (entry) => entry.method === "crawl_request.enqueue_links_by_clicking_elements",
        ),
      ).toEqual([
        {
          method: "crawl_request.enqueue_links_by_clicking_elements",
          params: {
            run_id: "run-1475-click-ts",
            crawl_request_id: "req-browser",
            lease_epoch: 1,
            locator: { page_id: "page-browser", selector: "button.nav" },
            label: "item",
            payload: { source: "click" },
            include: ["/item/*"],
            exclude: ["/item/excluded"],
            limit: 5,
            priority: 3,
          },
        },
      ]);
    },
  );

  test(
    "escalates under auto with attempt unchanged, refuses forced http with browser_required, and keeps questions/page.request on http",
    {
      tags: ["story:11-1028", "operation:crawl_request.enqueue_links_by_clicking_elements"],
    },
    async () => {
      const encoder = new TextEncoder();
      const decoder = new TextDecoder();
      let controllerRef: ReadableStreamDefaultController<Uint8Array> | undefined;
      let closeReadable: (() => void) | undefined;
      const send = (message: Record<string, unknown>) => {
        controllerRef?.enqueue(encoder.encode(`${JSON.stringify(message)}\n`));
      };
      const readable = new ReadableStream<Uint8Array>({
        start(controller) {
          controllerRef = controller;
          closeReadable = () => {
            try {
              controller.close();
            } catch {
              // already closed
            }
          };
        },
      });

      const replies = new Map<string, Record<string, unknown>>();
      let resolveHandled: (() => void) | undefined;
      const handled = new Promise<void>((resolve) => {
        resolveHandled = resolve;
      });
      let buffer = "";
      const deliver = (
        srvId: string,
        reqId: string,
        label: string,
        tier: string,
        pageId: string,
        leaseEpoch: number,
      ) => {
        send({
          jsonrpc: "2.0",
          id: srvId,
          method: "crawl_request.handle",
          params: {
            run_id: "run-1475-esc-ts",
            crawl_request: {
              id: reqId,
              url: "https://shop.test/page",
              label,
              method: "GET",
              depth: 0,
            },
            attempt: 1,
            lease_epoch: leaseEpoch,
            tier,
            page_id: pageId,
            session: { id: "s1", proxy_tier: "none", revalidate: false },
            response: {
              url: "https://shop.test/page",
              status: 200,
              status_text: "OK",
              headers: { "content-type": "text/html" },
              encoding: "UTF-8",
              request_id: `doc-${srvId}`,
              from_service_worker: false,
              redirect_chain: [],
            },
          },
        });
      };

      const writable = new WritableStream<Uint8Array>({
        write(chunk) {
          buffer += decoder.decode(chunk, { stream: true });
          for (;;) {
            const newline = buffer.indexOf("\n");
            if (newline < 0) break;
            const line = buffer.slice(0, newline);
            buffer = buffer.slice(newline + 1);
            if (!line.trim()) continue;
            const raw: unknown = JSON.parse(line);
            if (!isRecord(raw)) continue;
            const parsed = raw;
            const id = parsed["id"];
            const method = parsed["method"];
            const params = isRecord(parsed["params"]) ? parsed["params"] : {};
            if (typeof method === "string") {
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
                    run_id: "run-1475-esc-ts",
                    lifecycle: "running",
                    needs: "foxhound",
                    started_as: "new",
                  },
                });
                deliver("srv-auto-http", "req-auto", "auto_label", "http", "page-auto-http", 1);
                deliver(
                  "srv-forced-http",
                  "req-forced",
                  "forced_label",
                  "http",
                  "page-forced-http",
                  1,
                );
                deliver("srv-open-tier", "req-open", "open_label", "custom_tier", "page-open", 1);
              } else if (method === "locator.count") {
                send({ jsonrpc: "2.0", id, result: { count: 2 } });
              } else if (method === "locator.is_visible") {
                send({ jsonrpc: "2.0", id, result: { value: true } });
              } else if (method === "page.request") {
                send({
                  jsonrpc: "2.0",
                  id,
                  result: {
                    url: "https://shop.test/api/status",
                    status: 200,
                    status_text: "OK",
                    headers: { "content-type": "application/json" },
                    encoding: "UTF-8",
                    request_id: "sub-1",
                    from_service_worker: false,
                    redirect_chain: [],
                  },
                });
              } else if (method === "crawl_request.enqueue_links_by_clicking_elements") {
                const locator = isRecord(params["locator"]) ? params["locator"] : {};
                const pageId = locator["page_id"];
                if (pageId === "page-auto-http") {
                  send({
                    jsonrpc: "2.0",
                    id,
                    error: {
                      code: -32000,
                      message: "escalated to browser",
                      data: {
                        code: "attempt_ended",
                        group: "program",
                        retryable: false,
                        reason: "escalated",
                        call: "crawl_request.enqueue_links_by_clicking_elements",
                        tier: "http",
                      },
                    },
                  });
                } else if (pageId === "page-forced-http") {
                  send({
                    jsonrpc: "2.0",
                    id,
                    error: {
                      code: -32000,
                      message: "browser required",
                      data: {
                        code: "browser_required",
                        group: "program",
                        retryable: false,
                        key: "fetch.tier",
                        tier: "http",
                        label: "forced_label",
                        call: "crawl_request.enqueue_links_by_clicking_elements",
                        fix: "`fetch.tier: auto` or `fetch.tier: browser`",
                      },
                    },
                  });
                } else {
                  send({
                    jsonrpc: "2.0",
                    id,
                    result: {
                      links: [
                        {
                          kind: "added",
                          id: "cr-esc",
                          url: "https://shop.test/found",
                        },
                      ],
                    },
                  });
                }
              } else {
                send({ jsonrpc: "2.0", id, result: {} });
              }
            } else if (typeof id === "string" && id.startsWith("srv-")) {
              replies.set(id, parsed);
              if (id === "srv-auto-http") {
                deliver(
                  "srv-auto-browser",
                  "req-auto",
                  "auto_label",
                  "browser",
                  "page-auto-browser",
                  2,
                );
              }
              if (replies.size === 4) resolveHandled?.();
            }
          }
        },
        close() {
          closeReadable?.();
        },
      });

      const autoSeen: Array<{ tier: FetchTier; attempt: number }> = [];
      let forcedError: unknown;
      let openTierSeen: FetchTier | undefined;
      let questionAndRequestOnHttp: [number, boolean, number] | undefined;

      const c = new Crawl();
      const autoLabel = c.label("auto_label");
      const forcedLabel = c.label("forced_label");
      const openLabel = c.label("open_label");
      const foundLabel = c.label("found");

      c.handle(autoLabel, async (ctx) => {
        autoSeen.push({ tier: ctx.tier(), attempt: ctx.request.attempt });
        await ctx.enqueueLinksByClickingElements(ctx.page.locator("button"), foundLabel);
      });
      c.handle(forcedLabel, async (ctx) => {
        const count = await ctx.page.locator("button").count();
        const visible = await ctx.page.locator("button").isVisible();
        const sub = await ctx.page.request("https://shop.test/api/status");
        questionAndRequestOnHttp = [count, visible, sub.status()];
        try {
          await ctx.enqueueLinksByClickingElements(ctx.page.locator("button"), foundLabel);
        } catch (error) {
          forcedError = error;
          throw error;
        }
      });
      c.handle(openLabel, async (ctx) => {
        openTierSeen = ctx.tier();
      });
      c.handle(foundLabel, async () => undefined);

      const foxhound = await connectOver({ readable, writable });
      const run = await foxhound.startCrawl(c, {
        seeds: [seed("https://shop.test/page", autoLabel)],
        runId: "run-1475-esc-ts",
      });
      await handled;
      await run.close();
      await foxhound.close();

      expect(autoSeen).toEqual([
        { tier: "http", attempt: 1 },
        { tier: "browser", attempt: 1 },
      ]);
      expect(questionAndRequestOnHttp).toEqual([2, true, 200]);
      expect(openTierSeen).toBe("custom_tier");
      expect(forcedError).toBeInstanceOf(BrowserRequiredError);
      const browserRequired = forcedError instanceof BrowserRequiredError ? forcedError : undefined;
      expect(browserRequired?.typedDetails?.tier).toBe("http");
      expect(browserRequired?.typedDetails?.label).toBe("forced_label");
      expect(browserRequired?.typedDetails?.key).toBe("fetch.tier");
      expect(browserRequired?.fix).toContain("fetch.tier");
    },
  );
});
