// Foxhound's testing kit (`TestEngine` and `runHandler`, issue 1501, ADR 0105):
// unit-tests a handler of the tracer catalog crawl on a saved document (inline
// and file-backed) in Vitest and `node:test`, checks every `ended` kind and
// unknown round-trip, checks setup errors, and verifies `await using` closes
// the connection and removes the temporary home.
import { access, writeFile } from "node:fs/promises";
import { join } from "node:path";
import {
  AttemptEndedError,
  Crawl,
  Foxhound,
  HookUnknownError,
  LabelUnhandledError,
  LabelUnknownError,
  PayloadInvalidError,
  ResponseNotRecordedError,
  SettingInvalidError,
  ClosedError,
  seed,
  type CrawlRequestOutcome,
  type CrawlSettings,
  type DatasetRecord,
} from "@goodfetch/foxhound";
import { fromWire } from "@goodfetch/collie-client/runtime";
import { TestEngine, type AttemptEnd } from "@goodfetch/foxhound/testing";
import {
  failure,
  judgeTask,
  provingGroundObservations,
  taskStartUrl,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { z } from "zod";
import { foxhoundWire } from "../src/generated/wire.ts";
import { catalog, listing, products } from "./programs/catalog.ts";

const KIT_SAMPLE = join(import.meta.dirname, "fixtures", "kit-sample");

const CATALOG_HTML = `<!doctype html>
<html>
  <body>
    <ul class="products">
      <li class="product" data-id="sku-1"><a href="/p/1">Alpha</a><span class="price">$12.50</span></li>
      <li class="product" data-id="sku-2"><a href="/p/2">Beta</a><span class="price">$19.95</span></li>
    </ul>
    <a rel="next" href="/catalog?page=2">Next</a>
  </body>
</html>`;

describe("Foxhound testing kit (TestEngine and runHandler)", { tags: ["hermetic"] }, () => {
  test.override("product", "foxhound");

  test(
    "unit-tests the tracer catalog handler on inline and file documents and keeps staged outputs on early exit",
    { tags: ["attached", "story:11-1111"] },
    async ({ env, testEnv }) => {
      const fixture = join(testEnv.home, "catalog.html");
      await writeFile(fixture, CATALOG_HTML);

      await using engine = await TestEngine.start({ env });
      const inline = await engine.runHandler(catalog, listing, {
        url: "https://shop.test/catalog",
        response: { status: 200, contentType: "text/html; charset=utf-8", body: CATALOG_HTML },
      });

      expect(inline.ended).toEqual({ kind: "returned" });
      expect(inline.tier).toBe("http");
      expect(inline.records(products)).toEqual([
        { id: "sku-1", name: "Alpha", price: "12.50" },
        { id: "sku-2", name: "Beta", price: "19.95" },
      ]);
      expect(inline.enqueued).toHaveLength(1);
      expect(inline.usage.model.calls).toBe(0);

      const fromFile = await engine.runHandler(catalog, listing, {
        url: "https://shop.test/catalog",
        response: { path: fixture },
      });
      expect(fromFile.ended).toEqual({ kind: "returned" });
      expect(fromFile.records(products)).toEqual(inline.records(products));

      // Staged Records, seeds and KV writes are kept even when the attempt ends early.
      const earlyCrawl = new Crawl();
      const item = earlyCrawl.label("item");
      const items = earlyCrawl.dataset("items", {
        schema: z.object({ id: z.string(), count: z.number() }),
      });
      earlyCrawl.handle(item, async (ctx) => {
        await ctx.push(items, { id: "a-1", count: 3 });
        await ctx.enqueue("https://shop.test/item/2", item);
        await ctx.run.addSeed(seed("https://shop.test/extra", item));
        await ctx.run.keyValueStore.set("seen", { ok: true });
        ctx.skip("ended early");
      });
      const early = await engine.runHandler(earlyCrawl, item, {
        url: "https://shop.test/item/1",
        response: { body: "<p>item</p>", contentType: "text/html" },
      });
      expect(early.ended).toEqual({ kind: "skipped", reason: "handler", message: "ended early" });
      expect(early.records(items)).toEqual([{ id: "a-1", count: 3 }]);
      expect(early.enqueued).toHaveLength(1);
      expect(early.seeds).toHaveLength(1);
      expect(early.keyValueWrites).toEqual([{ kind: "set", key: "seen", value: { ok: true } }]);

      // Concurrent runHandler calls with identical (label, url) are routed by request_id.
      const concurrentCrawl = new Crawl();
      const concurrentLabel = concurrentCrawl.label("same");
      const concurrentOut = concurrentCrawl.dataset("out", {
        schema: z.object({ tag: z.string() }),
      });
      concurrentCrawl.handle(concurrentLabel, async (ctx) => {
        const read = await ctx.page.read({ tag: { locator: { kind: "css", selector: "p" } } });
        await ctx.push(concurrentOut, { tag: String(read.values.tag) });
      });
      const [first, second] = await Promise.all([
        engine.runHandler(concurrentCrawl, concurrentLabel, {
          url: "https://shop.test/same",
          response: { body: "<p>alpha</p>", contentType: "text/html" },
        }),
        engine.runHandler(concurrentCrawl, concurrentLabel, {
          url: "https://shop.test/same",
          response: { body: "<p>beta</p>", contentType: "text/html" },
        }),
      ]);
      expect(first.ended).toEqual({ kind: "returned" });
      expect(second.ended).toEqual({ kind: "returned" });
      expect(first.records(concurrentOut)).toEqual([{ tag: "alpha" }]);
      expect(second.records(concurrentOut)).toEqual([{ tag: "beta" }]);
    },
  );

  test(
    "passes under node:test with no runner plugin",
    { tags: ["attached", "story:11-1111"] },
    async ({ env, processes }) => {
      const program = processes.spawn(
        process.execPath,
        ["--test", "--test-reporter=tap", "sample.node-test.ts"],
        { env, cwd: KIT_SAMPLE },
      );
      const stdout: Buffer[] = [];
      const stderr: Buffer[] = [];
      program.child.stdout.on("data", (bytes: Buffer) => stdout.push(bytes));
      program.child.stderr.on("data", (bytes: Buffer) => stderr.push(bytes));
      program.child.stdin.end();
      const { code, signal } = await program.exit;
      const out = Buffer.concat(stdout).toString();
      const err = Buffer.concat(stderr).toString();
      expect({ code, signal, out, err }).toMatchObject({ code: 0, signal: null });
      expect(out).toContain("# pass 1");
      expect(out).toContain("# fail 0");
    },
  );

  test(
    "produces every ended kind, round-trips unknown kinds, and throws setup errors",
    { tags: ["attached", "story:11-1112"] },
    async ({ env }) => {
      // Unknown AttemptEnd kind is kept as received and round-trips through JSON (ADR 0079).
      const unknownSent = { kind: "future_end", extra: 1 };
      const unknownRead = fromWire(unknownSent, { type: "AttemptEnd" }, foxhoundWire.types);
      expect(unknownRead).toEqual({ kind: "unknown", tag: "future_end", extra: 1 });
      expect(JSON.parse(JSON.stringify(unknownRead))).toEqual({
        kind: "unknown",
        tag: "future_end",
        extra: 1,
      });
      const typedUnknown: AttemptEnd = { kind: "unknown", tag: "future_end", extra: 1 };
      expect(typedUnknown.kind).toBe("unknown");

      const crawl = new Crawl();
      const skipped = crawl.label("skipped");
      const retried = crawl.label("retried");
      const escalated = crawl.label("escalated");
      const forcedHttp = crawl.label("forced_http", { settings: { fetch: { tier: "http" } } });
      const failing = crawl.label("failing");
      const unhandled = crawl.label("unhandled");
      const withPayload = crawl.label("with_payload", {
        payload: z.object({ page: z.number().int() }),
      });

      crawl.handle(skipped, (ctx) => {
        ctx.skip("duplicate");
      });
      crawl.handle(retried, (ctx) => {
        ctx.retry("back off");
      });
      crawl.handle(escalated, async (ctx) => {
        await ctx.page.evaluate("() => 1");
      });
      crawl.handle(forcedHttp, async (ctx) => {
        await ctx.page.evaluate("() => 1");
      });
      crawl.handle(failing, () => {
        throw new Error("boom in ts handler");
      });
      crawl.handle(withPayload, () => {});

      const okHtml = { body: "<html><body>ok</body></html>", contentType: "text/html" };
      await using engine = await TestEngine.start({ env });

      expect(
        (await engine.runHandler(crawl, skipped, { url: "https://shop.test/s", response: okHtml }))
          .ended,
      ).toEqual({ kind: "skipped", reason: "handler", message: "duplicate" });

      expect(
        (await engine.runHandler(crawl, retried, { url: "https://shop.test/r", response: okHtml }))
          .ended,
      ).toEqual({ kind: "retry_requested", message: "back off" });

      expect(
        (
          await engine.runHandler(crawl, escalated, {
            url: "https://shop.test/e",
            response: okHtml,
          })
        ).ended,
      ).toEqual({ kind: "escalated", call: "evaluate" });

      const forcedRes = await engine.runHandler(crawl, forcedHttp, {
        url: "https://shop.test/fh",
        response: okHtml,
      });
      expect(forcedRes.ended).toMatchObject({
        kind: "failed",
        error: { code: "browser_required" },
      });

      const blockedRes = await engine.runHandler(crawl, failing, {
        url: "https://shop.test/cf",
        response: {
          status: 403,
          headers: { "cf-mitigated": "challenge" },
          contentType: "text/html",
          body: "<title>Just a moment...</title>",
        },
      });
      expect(blockedRes.ended).toMatchObject({ kind: "blocked" });

      const failedRes = await engine.runHandler(crawl, failing, {
        url: "https://shop.test/f",
        response: okHtml,
      });
      expect(failedRes.ended).toMatchObject({
        kind: "failed",
        error: { code: "handler_failed" },
      });

      // tier != forced tier -> SettingInvalidError naming fetch.tier
      const tierErr = await failure(
        engine.runHandler(crawl, forcedHttp, {
          url: "https://shop.test/fh",
          tier: "browser",
          response: okHtml,
        }),
      );
      expect(tierErr).toBeInstanceOf(SettingInvalidError);
      if (!(tierErr instanceof SettingInvalidError)) {
        throw new Error("expected SettingInvalidError");
      }
      expect(tierErr.details.key).toBe("fetch.tier");

      // payload on Label with none -> PayloadInvalidError
      expect(
        await failure(
          engine.runHandler(crawl, skipped, {
            url: "https://shop.test/s",
            // @ts-expect-error runtime guard for passing a payload to a Label with none
            payload: { unexpected: 1 },
            response: okHtml,
          }),
        ),
      ).toBeInstanceOf(PayloadInvalidError);

      // unrecorded document -> ResponseNotRecordedError
      expect(
        await failure(engine.runHandler(crawl, skipped, { url: "https://shop.test/missing" })),
      ).toBeInstanceOf(ResponseNotRecordedError);

      // unhandled Label -> LabelUnhandledError
      expect(
        await failure(
          engine.runHandler(crawl, unhandled, { url: "https://shop.test/u", response: okHtml }),
        ),
      ).toBeInstanceOf(LabelUnhandledError);

      // foreign Label -> LabelUnknownError
      const other = new Crawl();
      const foreign = other.label("foreign");
      expect(
        await failure(
          engine.runHandler(crawl, foreign, { url: "https://shop.test/x", response: okHtml }),
        ),
      ).toBeInstanceOf(LabelUnknownError);

      // valid payload succeeds
      expect(
        (
          await engine.runHandler(crawl, withPayload, {
            url: "https://shop.test/p",
            payload: { page: 2 },
            response: okHtml,
          })
        ).ended,
      ).toEqual({ kind: "returned" });
    },
  );

  test(
    "closes connection and removes temporary home at await using scope end",
    { tags: ["attached", "story:11-1113"] },
    async ({ env }) => {
      let home: string | null = null;
      let leakedConnection: TestEngine["connection"] | undefined;
      {
        await using engine = await TestEngine.start({ env });
        home = engine.connection.engine().home;
        leakedConnection = engine.connection;
        if (home === null) throw new Error("expected temporary Goodfetch home");
        await access(home);
      }
      if (home === null || leakedConnection === undefined) {
        throw new Error("expected home and connection");
      }
      await expect(access(home)).rejects.toThrow(/ENOENT/u);
      expect(await failure(leakedConnection.start())).toBeInstanceOf(ClosedError);
    },
  );
});

describe(
  "Foxhound testing kit (whole-crawl Response recording replay)",
  { tags: ["hermetic"] },
  () => {
    test.override("product", "foxhound");
    test.override("provingGroundSeed", 1467);
    test.override("withBrowser", false);

    test(
      "replays a recorded Proving Ground catalog crawl offline with zero requests, identical Records, empty misses and no Politeness delay",
      { tags: ["attached", "story:11-1115", "story:11-1116"] },
      async ({ env, testEnv, provingGround }) => {
        const start = await taskStartUrl(provingGround, "catalog/1");
        const warcPath = join(testEnv.home, "catalog.warc");
        const resolve: Record<string, readonly string[]> = {};
        for (const [host, address] of Object.entries(provingGround.resolve)) {
          resolve[host] = [address];
        }
        const liveSettings: CrawlSettings = {
          fetch: { tier: "http" },
          network: { resolve },
          egress: { privateRanges: Object.keys(resolve) },
          crawl: { handler: { concurrency: 1 } },
          politeness: { domain: { delay: 300 } },
        };

        const liveRecords: object[] = [];
        let liveElapsedMs = 0;
        {
          // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
          await using foxhound = await Foxhound.connect({ env });
          const liveStart = performance.now();
          const run = await foxhound.startCrawl(catalog, {
            seeds: [seed(start, listing)],
            recording: { mode: "record", path: warcPath },
            settings: liveSettings,
          });
          const report = await run.finish();
          liveElapsedMs = performance.now() - liveStart;
          expect(report.lifecycle).toBe("finished");
          for await (const record of run.records(products)) {
            liveRecords.push((record as DatasetRecord<object>).value);
          }
        }
        const liveObs = (await provingGroundObservations(provingGround)).requests.length;
        expect(liveObs).toBeGreaterThan(0);
        expect(
          (await judgeTask(provingGround, { task: "catalog/1", records: liveRecords })).outcome,
        ).toBe("verified");

        await using engine = await TestEngine.start({ env });
        const replayStart = performance.now();
        const replayRun = await engine.connection.startCrawl(catalog, {
          seeds: [seed(start, listing)],
          recording: { mode: "replay", path: warcPath },
          settings: {
            fetch: { tier: "http" },
            crawl: { handler: { concurrency: 1 } },
            politeness: { domain: { delay: 2000 } },
          },
        });
        const replayReport = await replayRun.finish();
        const replayElapsedMs = performance.now() - replayStart;
        const replayRecords: object[] = [];
        for await (const record of replayRun.records(products)) {
          replayRecords.push((record as DatasetRecord<object>).value);
        }

        const afterObs = (await provingGroundObservations(provingGround)).requests.length;
        expect(afterObs).toBe(liveObs);
        expect(replayReport.lifecycle).toBe("finished");
        expect(replayRecords).toEqual(liveRecords);
        expect(replayReport.recording).toMatchObject({
          mode: "replay",
        });
        expect(replayReport.recording?.misses ?? []).toEqual([]);
        expect(replayReport.recording?.responsesUsed ?? 0).toBeGreaterThanOrEqual(1);
        expect(replayReport.recording?.recordedFrom).toBeInstanceOf(Date);
        expect(replayReport.recording?.recordedTo).toBeInstanceOf(Date);
        expect(replayReport.recording?.writtenBy).toBeTruthy();
        expect(replayElapsedMs).toBeLessThan(liveElapsedMs);
        expect(replayElapsedMs).toBeLessThan(2000);
      },
    );

    test(
      "defaults to empty replay on TestEngine, reports missing URL nearest match and old recording metadata without failing",
      { tags: ["attached", "story:11-1115", "story:11-1116"] },
      async ({ env, testEnv }) => {
        const oldWarc = join(testEnv.home, "old.warc");
        await writeFile(
          oldWarc,
          [
            "WARC/1.1",
            "WARC-Type: warcinfo",
            "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000201>",
            "WARC-Date: 2020-01-05T09:00:00Z",
            "Content-Type: application/warc-fields",
            "Content-Length: 23",
            "",
            "software: goodfetch/0.1",
            "",
            "WARC/1.1",
            "WARC-Type: response",
            "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000202>",
            "WARC-Date: 2020-01-05T09:00:01Z",
            "WARC-Target-URI: https://shop.test/items?id=1",
            "Content-Type: application/http; msgtype=response",
            "Content-Length: 53",
            "",
            "HTTP/1.1 200 OK",
            "Content-Type: text/html",
            "",
            "<p>ok</p>",
            "",
            "",
          ].join("\r\n"),
        );

        const crawl = new Crawl();
        const page = crawl.label("page");
        const pages = crawl.dataset("pages");
        crawl.handle(page, async (ctx) => {
          await ctx.push(pages, { url: ctx.request.url });
        });

        await using engine = await TestEngine.start({ env });

        // 1. Default empty replay on TestEngine fails any site with response_not_recorded.
        const emptyRun = await engine.connection.startCrawl(crawl, {
          seeds: [seed("https://unreachable.test/page", page)],
          settings: { fetch: { tier: "http" } },
        });
        const emptyReport = await emptyRun.finish();
        expect(emptyReport.recording?.misses).toContain("GET https://unreachable.test/page");
        const emptyOutcomes: CrawlRequestOutcome[] = [];
        for await (const outcome of emptyRun.outcomes()) emptyOutcomes.push(outcome);
        expect(emptyOutcomes).toHaveLength(1);
        expect(emptyOutcomes[0]).toMatchObject({
          kind: "failed",
          error: {
            code: "response_not_recorded",
            details: { method: "GET", url: "https://unreachable.test/page" },
          },
        });

        // 2. Old 2020 recording is reported (never failed), and same-host+path query diff
        //    fails response_not_recorded with method, url, and nearest.
        const replayRun = await engine.connection.startCrawl(crawl, {
          seeds: [
            seed("https://shop.test/items?id=1", page),
            seed("https://shop.test/items?id=2", page),
          ],
          recording: { mode: "replay", path: oldWarc },
          settings: { fetch: { tier: "http" } },
        });
        const replayReport = await replayRun.finish();
        expect(replayReport.lifecycle).toBe("finished");
        expect(replayReport.recording).toMatchObject({
          mode: "replay",
          responsesUsed: 1,
          writtenBy: "goodfetch/0.1",
        });
        expect(replayReport.recording?.recordedFrom?.toISOString()).toBe(
          "2020-01-05T09:00:01.000Z",
        );
        expect(replayReport.recording?.recordedTo?.toISOString()).toBe("2020-01-05T09:00:01.000Z");
        expect(replayReport.recording?.misses).toContain("GET https://shop.test/items?id=2");

        const outcomes: CrawlRequestOutcome[] = [];
        for await (const outcome of replayRun.outcomes()) outcomes.push(outcome);
        expect(outcomes.find((o) => o.request.url === "https://shop.test/items?id=1")?.kind).toBe(
          "succeeded",
        );
        expect(
          outcomes.find((o) => o.request.url === "https://shop.test/items?id=2"),
        ).toMatchObject({
          kind: "failed",
          error: {
            code: "response_not_recorded",
            details: {
              method: "GET",
              url: "https://shop.test/items?id=2",
              nearest: ["https://shop.test/items?id=1"],
            },
          },
        });

        // 3. HandlerInput with `recording` (omitting `response`), `attempt`, and `depth`.
        const metaCrawl = new Crawl();
        const metaLabel = metaCrawl.label("meta");
        const metaOut = metaCrawl.dataset("meta_out", {
          schema: z.object({ attempt: z.number(), depth: z.number(), text: z.string() }),
        });
        metaCrawl.handle(metaLabel, async (ctx) => {
          const read = await ctx.page.read({ text: { locator: { kind: "css", selector: "p" } } });
          await ctx.push(metaOut, {
            attempt: ctx.request.attempt,
            depth: ctx.request.depth,
            text: String(read.values.text),
          });
        });
        const metaRes = await engine.runHandler(metaCrawl, metaLabel, {
          url: "https://shop.test/items?id=1",
          recording: oldWarc,
          attempt: 3,
          depth: 2,
        });
        expect(metaRes.ended).toEqual({ kind: "returned" });
        expect(metaRes.records(metaOut)).toEqual([{ attempt: 3, depth: 2, text: "ok" }]);
        expect(metaRes.usage.model.calls).toBe(0);
      },
    );

    test(
      "runHook runs every stage on a built context, returns changes/endings/hook_failed, and throws hook_unknown naming closest",
      { tags: ["attached", "story:11-1114"] },
      async ({ env }) => {
        await using engine = await TestEngine.start({ env });
        const crawl = new Crawl();
        const item = crawl.label("item", {
          payload: z.object({ page: z.number() }),
        });
        const items = crawl.dataset("items", {
          schema: z.object({ id: z.string(), price: z.string() }),
        });

        let leakedCtx: { skip(message: string): never } | undefined;
        crawl.beforeRequest(
          (ctx) => {
            leakedCtx = ctx;
            expect(ctx.request.payload.page).toBe(3);
            expect(ctx.request.attempt).toBe(2);
            expect(ctx.previousError?.code).toBe("response_unavailable");
            return {
              url: "https://shop.test/items?page=3&signed=1",
              headers: { "x-token": "ok", "x-drop": null },
            };
          },
          { labels: [item], name: "addToken" },
        );
        crawl.beforeRequest(
          (ctx) => {
            ctx.skip("too old");
          },
          { labels: [item], name: "skipOld" },
        );
        crawl.beforeRequest(
          () => ({
            headers: { host: "evil.test" },
          }),
          { labels: [item], name: "badHeader" },
        );
        crawl.afterResponse(
          async (ctx) => {
            const text = await ctx.response.text();
            return { body: text.replace("raw", "clean") };
          },
          { labels: [item], name: "rewriteBody" },
        );
        crawl.afterResponse(
          (ctx) => {
            ctx.block("captcha", "captcha detected");
          },
          { labels: [item], name: "detectBlock" },
        );
        crawl.afterResponse(
          (ctx) => {
            ctx.retry("stale cache");
          },
          { labels: [item], name: "askRetry" },
        );
        crawl.beforeNavigation(() => {}, { labels: [item], name: "beforeNav" });
        crawl.afterNavigation(() => {}, { labels: [item], name: "afterNav" });
        crawl.pageReady(
          async (ctx) => {
            const read = await ctx.page.read({
              title: { locator: { kind: "css", selector: "h1" } },
            });
            expect(read.values.title).toBe("Shop");
          },
          { labels: [item], name: "readPage" },
        );
        crawl.beforeRecordCommit(
          (ctx) => {
            const rec = ctx.record;
            return { ...rec, price: rec.price.trim() };
          },
          { labels: [item], datasets: [items], name: "normalizePrice" },
        );
        crawl.beforeRecordCommit(
          (ctx) => {
            ctx.drop("empty");
          },
          { labels: [item], datasets: [items], name: "dropEmpty" },
        );
        crawl.beforeRecordCommit(
          (ctx) => {
            ctx.reject("bad price");
          },
          { labels: [item], datasets: [items], name: "rejectBad" },
        );
        crawl.beforeRecordCommit(
          () => {
            throw new Error("boom");
          },
          { labels: [item], datasets: [items], name: "boomHook" },
        );

        const r1 = await engine.runHook(crawl, "addToken", {
          label: item,
          url: "https://shop.test/items",
          payload: { page: 3 },
          attempt: 2,
          headers: { "x-drop": "old" },
          previousError: { attempt: 1, code: "response_unavailable", message: "503" },
        });
        expect(r1.stage).toBe("before_request");
        expect(r1.ended).toMatchObject({
          kind: "answered",
          url: "https://shop.test/items?page=3&signed=1",
          headers: { "x-token": "ok", "x-drop": null },
        });
        // Using the Hook context after the Hook returned fails with attempt_ended.
        expect(() => leakedCtx?.skip("late")).toThrow(AttemptEndedError);

        expect(
          (
            await engine.runHook(crawl, "skipOld", {
              label: item,
              url: "https://shop.test/items",
              payload: { page: 1 },
            })
          ).ended,
        ).toEqual({ kind: "skipped", reason: "hook", message: "too old" });

        const forbidden = await engine.runHook(crawl, "badHeader", {
          label: item,
          url: "https://shop.test/items",
          payload: { page: 1 },
        });
        expect(forbidden.ended).toMatchObject({
          kind: "failed",
          error: { code: "hook_failed", details: { wrapped_code: "header_forbidden" } },
        });

        const htmlDoc = {
          status: 200,
          contentType: "text/html; charset=utf-8",
          body: "<html><body><h1>Shop</h1><p>raw</p></body></html>",
        };
        const rBody = await engine.runHook(crawl, "rewriteBody", {
          label: item,
          url: "https://shop.test/items",
          payload: { page: 1 },
          response: htmlDoc,
        });
        expect(rBody.stage).toBe("after_response");
        expect(rBody.ended.kind).toBe("answered");
        if (rBody.ended.kind !== "answered" || typeof rBody.ended.body !== "string") {
          throw new Error("expected replacement body");
        }
        expect(Buffer.from(rBody.ended.body, "base64").toString("utf8")).toContain("clean");

        expect(
          (
            await engine.runHook(crawl, "detectBlock", {
              label: item,
              url: "https://shop.test/items",
              payload: { page: 1 },
              response: htmlDoc,
            })
          ).ended,
        ).toEqual({ kind: "blocked", cause: "captcha", message: "captcha detected" });

        expect(
          (
            await engine.runHook(crawl, "askRetry", {
              label: item,
              url: "https://shop.test/items",
              payload: { page: 1 },
              response: htmlDoc,
            })
          ).ended,
        ).toEqual({ kind: "retry_requested", message: "stale cache" });

        for (const [hookName, stage] of [
          ["beforeNav", "before_navigation"],
          ["afterNav", "after_navigation"],
          ["readPage", "page_ready"],
        ] as const) {
          const pageRes = await engine.runHook(crawl, hookName, {
            label: item,
            url: "https://shop.test/items",
            payload: { page: 1 },
            response: htmlDoc,
          });
          expect(pageRes.stage).toBe(stage);
          expect(pageRes.ended.kind).toBe("answered");
        }

        const rNorm = await engine.runHook(crawl, "normalizePrice", {
          label: item,
          url: "https://shop.test/items",
          payload: { page: 1 },
          dataset: items,
          record: { id: "sku-1", price: "  $12.50  " },
        });
        expect(rNorm.stage).toBe("before_record_commit");
        expect(rNorm.ended).toMatchObject({
          kind: "answered",
          record: { id: "sku-1", price: "$12.50" },
        });

        expect(
          (
            await engine.runHook(crawl, "dropEmpty", {
              label: item,
              url: "https://shop.test/items",
              payload: { page: 1 },
              dataset: items,
              record: { id: "sku-1", price: "$12.50" },
            })
          ).ended,
        ).toEqual({ kind: "dropped", reason: "empty" });

        expect(
          (
            await engine.runHook(crawl, "rejectBad", {
              label: item,
              url: "https://shop.test/items",
              payload: { page: 1 },
              dataset: items,
              record: { id: "sku-1", price: "$12.50" },
            })
          ).ended,
        ).toEqual({ kind: "rejected", reason: "bad price" });

        expect(
          (
            await engine.runHook(crawl, "boomHook", {
              label: item,
              url: "https://shop.test/items",
              payload: { page: 1 },
              dataset: items,
              record: { id: "sku-1", price: "$12.50" },
            })
          ).ended,
        ).toMatchObject({
          kind: "failed",
          error: {
            code: "hook_failed",
            details: { hook: "boomHook", stage: "before_record_commit", exception_message: "boom" },
          },
        });

        // Unknown Hook name throws HookUnknownError naming the closest Hook.
        const unknown = await failure(
          engine.runHook(crawl, "addTokn", { url: "https://shop.test/items" }),
        );
        expect(unknown).toBeInstanceOf(HookUnknownError);
        if (!(unknown instanceof HookUnknownError)) throw new Error("expected HookUnknownError");
        expect(unknown.details).toEqual({ hook: "addTokn", closest: "addToken" });

        // Crawl with no Hooks reports closest: null.
        const empty = new Crawl();
        const none = await failure(
          engine.runHook(empty, "addTokn", { url: "https://shop.test/items" }),
        );
        expect(none).toBeInstanceOf(HookUnknownError);
        if (!(none instanceof HookUnknownError)) throw new Error("expected HookUnknownError");
        expect(none.details).toEqual({ hook: "addTokn", closest: null });

        // HookInput.body accepts UTF-8 string or raw Uint8Array and encodes once to wire HttpBody.
        const bodyCrawl = new Crawl();
        const postLabel = bodyCrawl.label("post");
        let seenBody: string | null | undefined;
        bodyCrawl.beforeRequest(
          (ctx) => {
            seenBody = ctx.request.body;
            return {};
          },
          { labels: [postLabel], name: "inspectBody" },
        );
        const rUtf8 = await engine.runHook(bodyCrawl, "inspectBody", {
          label: postLabel,
          url: "https://shop.test/submit",
          method: "POST",
          body: "hello-utf8",
        });
        expect(rUtf8.ended.kind).toBe("answered");
        expect(seenBody).toBeDefined();
        expect(Buffer.from(seenBody ?? "", "base64").toString("utf8")).toBe("hello-utf8");

        const rBytes = await engine.runHook(bodyCrawl, "inspectBody", {
          label: postLabel,
          url: "https://shop.test/submit",
          method: "POST",
          body: new Uint8Array([0xde, 0xad, 0xbe, 0xef]),
        });
        expect(rBytes.ended.kind).toBe("answered");
        expect(Buffer.from(seenBody ?? "", "base64")).toEqual(
          Buffer.from([0xde, 0xad, 0xbe, 0xef]),
        );
      },
    );
  },
);
