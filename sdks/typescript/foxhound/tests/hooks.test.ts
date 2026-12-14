// Proving Ground Attached tests for TypeScript Crawl Hooks in code (ADR 0104;
// stories 11-1041, 11-1042, 11-1045): scoped/union/unscoped declaration order,
// settings-named Hook running before code Hooks, and navigation Hook
// `hook_ineffective` at Run start.
import { copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { idOfSession } from "@goodfetch/collie-client/generated";
import {
  Crawl,
  Foxhound,
  HookIneffectiveError,
  NavigationFailedError,
  SettingInvalidError,
  seed,
  type CrawlRequestOutcome,
  type CrawlSettings,
} from "@goodfetch/foxhound";
import { taskStartUrl, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { z } from "zod";

const fastHttpSettings: CrawlSettings = {
  fetch: { tier: "http" },
  crawl: { handler: { concurrency: 1 } },
};

function installSettingsHookPlugin(
  home: string,
  scriptedPluginBin: string,
  pluginName: string,
  hookName: string,
): void {
  const policyPath = join(home, "0.0", "operator-policy.toml");
  mkdirSync(dirname(policyPath), { recursive: true });
  const existing = existsSync(policyPath) ? readFileSync(policyPath, "utf8") : 'version = "0.1"\n';
  writeFileSync(
    policyPath,
    `${existing}\n[settings.plugins.${pluginName}]\nallow = true\n\n[[settings.hooks]]\nname = "${hookName}"\nstage = "before_request"\nplugin = "${pluginName}"\n`,
  );
  const bundle = join(home, "plugins", pluginName, "1.0.0");
  mkdirSync(bundle, { recursive: true });
  copyFileSync(scriptedPluginBin, join(bundle, "plugin"));
  writeFileSync(
    join(bundle, "script.json"),
    JSON.stringify({
      hello: {
        protocol_version: "0.1",
        name: pluginName,
        version: "1.0.0",
        kinds: [{ kind: "hook", capabilities: [] }],
        hook_stages: ["before_request"],
        network_level: "none",
      },
      answers: { "hook.call": { result: {} } },
    }),
  );
  writeFileSync(
    join(bundle, "goodfetch-plugin.json"),
    JSON.stringify({
      manifest_version: "0.1",
      name: pluginName,
      version: "1.0.0",
      kinds: ["hook"],
      hook_stages: ["before_request"],
      protocol: { min: "0.1", max: "0.1" },
      entrypoint: "plugin",
      network_level: "none",
    }),
  );
}

describe("TypeScript Crawl Hooks on an Attached engine", { tags: ["browser"] }, () => {
  test.override("product", "foxhound");
  test.override("provingGroundSeed", 1481);
  test.override("withBrowser", true);

  test(
    "runs settings-named Hooks before code Hooks in declaration order with typed Payloads and Records, and refuses navigation Hooks on forced http",
    { tags: ["attached", "story:11-1041", "story:11-1042", "story:11-1045"] },
    async ({ env, provingGround }) => {
      const start = await taskStartUrl(provingGround, "catalog/1");
      const home = env["GOODFETCH_HOME"];
      const enginePath = env["GOODFETCH_FOXHOUND_ENGINE_PATH"];
      const scriptedBin =
        enginePath === undefined
          ? undefined
          : join(dirname(enginePath), "goodfetch-scripted-plugin");
      const hasSettingsPlugin =
        home !== undefined && scriptedBin !== undefined && existsSync(scriptedBin);
      if (hasSettingsPlugin) {
        installSettingsHookPlugin(home, scriptedBin, "ts-order-probe", "settings_first");
      }

      // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK entry point (ADR 0078).
      const foxhound = await Foxhound.connect({ env });
      try {
        // 1. Navigation Hook on a Label forcing `http` fails start with `hook_ineffective`
        const navCrawl = new Crawl();
        const staticPage = navCrawl.label("static", { settings: { fetch: { tier: "http" } } });
        navCrawl.handle(staticPage, () => undefined);
        navCrawl.beforeNavigation(() => undefined, { labels: [staticPage], name: "nav_http" });
        let navErr: unknown;
        try {
          await foxhound.startCrawl(navCrawl, {
            seeds: [seed(start, staticPage)],
            settings: fastHttpSettings,
          });
        } catch (error) {
          navErr = error;
        }
        expect(navErr).toBeInstanceOf(HookIneffectiveError);
        expect(navErr instanceof HookIneffectiveError ? navErr.details : undefined).toMatchObject({
          hook: "nav_http",
          stage: "before_navigation",
        });

        // 2. Scoped + union + unscoped Hooks run after settings Hooks in declaration order
        const events: string[] = [];
        let hookSessionId = "";
        let handlerSessionId = "";
        const crawl = new Crawl();
        const book = crawl.label("book", { payload: z.object({ shelf: z.number() }) });
        const author = crawl.label("author", { payload: z.object({ code: z.string() }) });
        const titles = crawl.dataset("titles", { schema: z.object({ title: z.string() }) });

        crawl.beforeRequest(
          (ctx) => {
            if (hasSettingsPlugin && home !== undefined) {
              const tracePath = join(
                home,
                "0.0",
                "runs",
                ctx.run.id(),
                "trace",
                "plugin-calls.jsonl",
              );
              const trace = existsSync(tracePath) ? readFileSync(tracePath, "utf8") : "";
              if (trace.includes("ts-order-probe")) events.push("settings_first");
            }
            events.push(`before:first_book:${String(ctx.request.payload.shelf)}`);
          },
          { labels: [book], name: "first_book" },
        );
        crawl.beforeRequest(
          (ctx) => {
            events.push(`before:both:${ctx.request.label}`);
          },
          { labels: [book, author], name: "both" },
        );
        crawl.afterResponse(
          (ctx) => {
            events.push(`after:${ctx.request.label}:${String(ctx.response.status())}`);
          },
          { name: "seen_resp" },
        );
        crawl.pageReady(
          (ctx) => {
            hookSessionId = idOfSession(ctx.page.session());
            events.push(`page_ready:${String(ctx.request.payload.shelf)}`);
          },
          { labels: [book], name: "ready_book" },
        );
        crawl.beforeRecordCommit(
          (ctx) => {
            events.push(`record:${ctx.dataset}:${ctx.record.title}`);
          },
          { datasets: [titles], labels: [book], name: "check_title" },
        );
        crawl.handle(book, async (ctx) => {
          handlerSessionId = idOfSession(ctx.page.session());
          await ctx.push(titles, { title: `shelf-${String(ctx.request.payload.shelf)}` });
        });
        crawl.handle(author, () => undefined);

        const run = await foxhound.startCrawl(crawl, {
          seeds: [
            seed(start, book, { shelf: 7 }),
            seed(`${start}?author=1`, author, { code: "a1" }),
          ],
          settings: fastHttpSettings,
        });
        const report = await run.finish();
        expect(report.requests?.succeeded).toBe(2);

        const settingsPos = events.indexOf("settings_first");
        const firstBookPos = events.indexOf("before:first_book:7");
        expect(hasSettingsPlugin ? settingsPos >= 0 && settingsPos < firstBookPos : true).toBe(
          true,
        );
        expect(firstBookPos).toBeLessThan(events.indexOf("before:both:book"));
        expect(events.indexOf("before:both:book")).toBeLessThan(events.indexOf("after:book:200"));
        expect(events.indexOf("after:book:200")).toBeLessThan(events.indexOf("page_ready:7"));
        expect(events.indexOf("page_ready:7")).toBeLessThan(
          events.indexOf("record:titles:shelf-7"),
        );
        expect(events).toContain("before:both:author");
        expect(events).toContain("after:author:200");
        expect(events.filter((e) => e.startsWith("before:first_book"))).toHaveLength(1);
        expect(hookSessionId).not.toBe("");
        expect(hookSessionId).toBe(handlerSessionId);
      } finally {
        await foxhound.close();
      }
    },
  );

  test(
    "Hook returns and ending calls: beforeRequest, afterResponse, beforeRecordCommit, rejectedRecords and report droppedByReason",
    { tags: ["attached", "story:11-1043", "story:11-1044", "story:11-1061"] },
    async ({ env, provingGround }) => {
      const start = await taskStartUrl(provingGround, "catalog/1");
      const base = new URL(start);
      const rewriteFrom = new URL("/catalog/1", base).href;
      const rewriteTo = new URL("/catalog/2", base).href;
      const skipUrl = new URL("/catalog/3", base).href;
      const replaceUrl = new URL("/catalog/4", base).href;
      const blockUrl = new URL("/catalog/5", base).href;
      const retryUrl = new URL("/catalog/6", base).href;
      const mainUrl = new URL("/catalog/7", base).href;
      const failStageUrl = new URL("/catalog/8", base).href;
      const childUrl = new URL("/catalog/99", base).href;
      const outOfScopeUrl = "https://out-of-scope.example/page";

      // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK entry point (ADR 0078).
      const foxhound = await Foxhound.connect({
        env: {
          ...env,
          GF_TS_HOOK_SECRET: "ts-secret-value-1482",
        },
      });
      try {
        const crawl = new Crawl();
        const rewrite = crawl.label("rewrite");
        const oos = crawl.label("oos");
        const skipLbl = crawl.label("skip_lbl");
        const forbidden = crawl.label("forbidden");
        const replace = crawl.label("replace");
        const blockLbl = crawl.label("block_lbl");
        const retryLbl = crawl.label("retry_lbl");
        const main = crawl.label("main");
        const failStage = crawl.label("fail_stage");
        const child = crawl.label("child");

        const items = crawl.dataset("items", {
          schema: z.object({
            sku: z.string(),
            price: z.number().int().min(1),
          }),
        });

        crawl.beforeRequest(
          () => ({
            url: rewriteTo,
            headers: {
              "X-Added": "ts-hook",
              "X-Remove": null,
              "X-Api-Key": { form: "value", placeholder: "api_key" },
            },
          }),
          { labels: [rewrite], name: "ts_rewrite" },
        );
        crawl.beforeRequest(() => ({ url: outOfScopeUrl }), { labels: [oos], name: "ts_oos" });
        crawl.beforeRequest((ctx) => ctx.skip("ts skipped"), {
          labels: [skipLbl],
          name: "ts_skip",
        });
        crawl.beforeRequest(() => ({ headers: { Cookie: "forbid=1" } }), {
          labels: [forbidden],
          name: "ts_forbidden",
        });

        crawl.afterResponse(() => ({ body: "<html><body><h1>TS Replaced</h1></body></html>" }), {
          labels: [replace],
          name: "ts_replace",
        });
        crawl.afterResponse((ctx) => ctx.block("rate_limit", "ts soft block"), {
          labels: [blockLbl],
          name: "ts_block",
        });
        const retryAttempts: number[] = [];
        crawl.afterResponse(
          (ctx) => {
            retryAttempts.push(ctx.request.attempt);
            if (ctx.request.attempt === 1) ctx.retry("ts retry once");
          },
          { labels: [retryLbl], name: "ts_retry" },
        );

        crawl.beforeRecordCommit(
          (ctx) => {
            if (ctx.record.sku === "transform") {
              return { sku: "TRANSFORM_TS", price: 55 };
            }
            if (ctx.record.sku === "break_schema") {
              return { sku: "break_schema", price: -1 };
            }
            if (ctx.record.sku === "drop_me") {
              ctx.drop("stale_ts");
            }
            if (ctx.record.sku === "reject_me") {
              ctx.reject("bad_margin_ts");
            }
            if (ctx.record.sku === "raise_here") {
              throw new Error("ts record hook failed");
            }
            return ctx.record;
          },
          { datasets: [items], name: "ts_curate" },
        );

        let replacedHeading = "";
        let childRan = false;
        crawl.handle(rewrite, () => undefined);
        crawl.handle(oos, () => undefined);
        crawl.handle(skipLbl, () => undefined);
        crawl.handle(forbidden, () => undefined);
        crawl.handle(replace, async (ctx) => {
          replacedHeading = await ctx.page.content();
        });
        crawl.handle(blockLbl, () => undefined);
        crawl.handle(retryLbl, () => undefined);
        crawl.handle(main, async (ctx) => {
          await ctx.push(items, { sku: "transform", price: 10 });
          await ctx.push(items, { sku: "break_schema", price: 10 });
          await ctx.push(items, { sku: "drop_me", price: 10 });
          await ctx.push(items, { sku: "reject_me", price: 10 });
        });
        crawl.handle(failStage, async (ctx) => {
          await ctx.push(items, { sku: "before_raise", price: 5 });
          await ctx.push(items, { sku: "raise_here", price: 5 });
          await ctx.enqueue(childUrl, child);
          await ctx.run.keyValueStore.set("ts_staged_key", { ok: true });
        });
        crawl.handle(child, () => {
          childRan = true;
        });

        const run = await foxhound.startCrawl(crawl, {
          seeds: [
            seed(rewriteFrom, rewrite, { headers: { "X-Remove": "drop-me" } }),
            seed(new URL("/catalog/9", base).href, oos),
            seed(skipUrl, skipLbl),
            seed(new URL("/catalog/10", base).href, forbidden),
            seed(replaceUrl, replace),
            seed(blockUrl, blockLbl),
            seed(retryUrl, retryLbl),
            seed(mainUrl, main),
            seed(failStageUrl, failStage),
          ],
          settings: {
            ...fastHttpSettings,
            crawl: { handler: { concurrency: 1 }, retry: { max: 2 } },
            session: { pool: { maxSize: 1 } },
            secrets: {
              placeholders: {
                api_key: {
                  reference: "env:GF_TS_HOOK_SECRET",
                  domains: ["catalog.test"],
                },
              },
            },
          },
        });
        const report = await run.finish();
        expect(replacedHeading).toContain("<h1>TS Replaced</h1>");
        expect(retryAttempts).toEqual([1, 2]);
        expect(childRan).toBe(false);
        expect(await run.keyValueStore.get("ts_staged_key")).toBeNull();

        const ds = report.records?.find((r) => r.dataset === "items");
        expect(ds).toMatchObject({
          dataset: "items",
          committed: 1,
          dropped: 1,
          rejected: 2,
          droppedByReason: { stale_ts: 1 },
        });

        const committed = [];
        for await (const rec of run.records(items)) committed.push(rec);
        expect(committed).toHaveLength(1);
        expect(committed[0]?.value).toEqual({ sku: "TRANSFORM_TS", price: 55 });

        const rejected = [];
        for await (const rec of run.rejectedRecords(items)) rejected.push(rec);
        expect(rejected).toHaveLength(2);
        expect(rejected[0]).toMatchObject({
          data: { sku: "break_schema", price: -1 },
          hook: "ts_curate",
          url: mainUrl,
        });
        expect(rejected[1]).toMatchObject({
          data: { sku: "reject_me", price: 10 },
          reason: "bad_margin_ts",
          hook: "ts_curate",
          url: mainUrl,
        });
        expect(rejected[1]?.requestId).toBe(rejected[0]?.requestId);

        const outcomes = [];
        for await (const o of run.outcomes()) outcomes.push(o);
        expect(outcomes.find((o) => o.request.label === "oos")).toMatchObject({
          kind: "skipped",
          reason: "out_of_scope",
        });
        expect(outcomes.find((o) => o.request.label === "skip_lbl")).toMatchObject({
          kind: "skipped",
          reason: "hook",
          message: "ts skipped",
        });
        expect(outcomes.find((o) => o.request.label === "forbidden")).toMatchObject({
          kind: "failed",
          error: { code: "hook_failed", details: { wrapped_code: "header_forbidden" } },
        });
        expect(outcomes.find((o) => o.request.label === "block_lbl")).toMatchObject({
          kind: "blocked",
          cause: "rate_limit",
        });
      } finally {
        await foxhound.close();
      }
    },
  );

  test(
    "enforces hook_failed details and retry rules, Label-lowered timeout.hook, and outcomes/failedRequests reading",
    { tags: ["attached", "story:11-1046", "story:11-1047", "story:11-1048"] },
    async ({ env, provingGround }) => {
      const start = await taskStartUrl(provingGround, "catalog/1");
      const base = new URL(start).origin;
      // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK entry point (ADR 0078).
      const foxhound = await Foxhound.connect({ env });
      try {
        const crawl = new Crawl();
        const progNoRetry = crawl.label("prog_no_retry");
        const progRetry = crawl.label("prog_retry", {
          settings: { crawl: { retry: { handlerFailed: true } } },
        });
        const wrappedRetry = crawl.label("wrapped_retry");
        const wrappedNoRetry = crawl.label("wrapped_no_retry", {
          settings: { crawl: { retry: { handlerFailed: true } } },
        });
        const tight = crawl.label("tight", {
          settings: { timeout: { hook: 150 } },
        });

        let progRetryCount = 0;
        let wrappedRetryCount = 0;
        let tightCount = 0;

        crawl.beforeRequest(
          () => {
            throw new TypeError("ts program boom");
          },
          { labels: [progNoRetry], name: "ts_prog_no_retry" },
        );
        crawl.beforeRequest(
          () => {
            progRetryCount += 1;
            if (progRetryCount === 1) throw new Error("ts retryable bug");
          },
          { labels: [progRetry], name: "ts_prog_retry" },
        );
        crawl.beforeRequest(
          () => {
            wrappedRetryCount += 1;
            if (wrappedRetryCount === 1) throw new NavigationFailedError("ts net hiccup");
          },
          { labels: [wrappedRetry], name: "ts_wrapped_retry" },
        );
        crawl.beforeRequest(
          () => {
            throw new SettingInvalidError("ts bad setting");
          },
          { labels: [wrappedNoRetry], name: "ts_wrapped_no_retry" },
        );
        crawl.beforeRequest(
          async () => {
            tightCount += 1;
            if (tightCount === 1) {
              await new Promise((resolve) => setTimeout(resolve, 2000));
            }
          },
          { labels: [tight], name: "ts_slow_hook" },
        );
        for (const lbl of [progNoRetry, progRetry, wrappedRetry, wrappedNoRetry, tight]) {
          crawl.handle(lbl, () => undefined);
        }

        const run = await foxhound.startCrawl(crawl, {
          seeds: [
            seed(new URL("/catalog/1", base).href, progNoRetry),
            seed(new URL("/catalog/2", base).href, progRetry),
            seed(new URL("/catalog/3", base).href, wrappedRetry),
            seed(new URL("/catalog/4", base).href, wrappedNoRetry),
            seed(new URL("/catalog/5", base).href, tight),
          ],
          settings: {
            ...fastHttpSettings,
            timeout: { hook: 5000 },
            crawl: { handler: { concurrency: 1 }, retry: { max: 2 } },
          },
        });
        await run.finish();

        const outcomes: CrawlRequestOutcome[] = [];
        for await (const o of run.outcomes()) outcomes.push(o);
        const by = (name: string): CrawlRequestOutcome | undefined =>
          outcomes.find((o) => o.request.label === name);

        const pnr = by("prog_no_retry");
        expect(pnr?.attempts).toBe(1);
        expect(pnr).toMatchObject({
          kind: "failed",
          error: {
            code: "hook_failed",
            details: {
              stage: "before_request",
              hook: "ts_prog_no_retry",
              label: "prog_no_retry",
              exception_type: "TypeError",
              exception_message: "ts program boom",
              wrapped_code: null,
            },
          },
        });

        expect(by("prog_retry")).toMatchObject({ kind: "succeeded", attempts: 2 });

        const wr = by("wrapped_retry");
        expect(wr).toMatchObject({ kind: "succeeded", attempts: 2 });
        expect(wr?.errors[0]?.details).toMatchObject({
          wrapped_code: "navigation_failed",
        });

        const wnr = by("wrapped_no_retry");
        expect(wnr?.attempts).toBe(1);
        expect(wnr).toMatchObject({
          kind: "failed",
          error: { code: "hook_failed", details: { wrapped_code: "setting_invalid" } },
        });

        const ti = by("tight");
        expect(ti).toMatchObject({ kind: "succeeded", attempts: 2 });
        expect(ti?.errors[0]).toMatchObject({
          code: "deadline_exceeded",
          details: { limit: { key: "timeout.hook", value: 150 } },
        });

        const failedStream = [];
        for await (const o of run.outcomes({ kinds: ["failed"] })) failedStream.push(o);
        const failedList = await run.failedRequests();
        expect(failedStream).toHaveLength(2);
        expect(failedList).toHaveLength(2);
      } finally {
        await foxhound.close();
      }
    },
  );
});
