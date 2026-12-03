// Foxhound's testing kit (`TestEngine` and `runHandler`, issue 1501, ADR 0105):
// unit-tests a handler of the tracer catalog crawl on a saved document (inline
// and file-backed) in Vitest and `node:test`, checks every `ended` kind and
// unknown round-trip, checks setup errors, and verifies `await using` closes
// the connection and removes the temporary home.
import { access, writeFile } from "node:fs/promises";
import { join } from "node:path";
import {
  Crawl,
  LabelUnhandledError,
  LabelUnknownError,
  PayloadInvalidError,
  ResponseNotRecordedError,
  SettingInvalidError,
  ClosedError,
  seed,
} from "@goodfetch/foxhound";
import { fromWire } from "@goodfetch/collie-client/runtime";
import { TestEngine, type AttemptEnd } from "@goodfetch/foxhound/testing";
import { failure, test } from "@goodfetch/test-support";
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
      expect(early.seeds).toHaveLength(1);
      expect(early.keyValueWrites).toEqual([{ kind: "set", key: "seen", value: { ok: true } }]);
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

      // tier != forced tier -> SettingInvalidError
      expect(
        await failure(
          engine.runHandler(crawl, forcedHttp, {
            url: "https://shop.test/fh",
            tier: "browser",
            response: okHtml,
          }),
        ),
      ).toBeInstanceOf(SettingInvalidError);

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
