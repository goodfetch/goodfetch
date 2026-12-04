// Proving Ground Attached tests for TypeScript Crawl Hooks in code (ADR 0104;
// stories 11-1041, 11-1042, 11-1045): scoped/union/unscoped declaration order,
// settings-named Hook running before code Hooks, and navigation Hook
// `hook_ineffective` at Run start.
import { copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import {
  Crawl,
  Foxhound,
  HookIneffectiveError,
  seed,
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
  const policyPath = join(home, "policy.toml");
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
        const crawl = new Crawl();
        const book = crawl.label("book", { payload: z.object({ shelf: z.number() }) });
        const author = crawl.label("author", { payload: z.object({ code: z.string() }) });
        const titles = crawl.dataset("titles", { schema: z.object({ title: z.string() }) });

        crawl.beforeRequest(
          (ctx) => {
            if (hasSettingsPlugin && home !== undefined) {
              const tracePath = join(home, "runs", ctx.run.id(), "trace", "plugin-calls.jsonl");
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
      } finally {
        await foxhound.close();
      }
    },
  );
});
