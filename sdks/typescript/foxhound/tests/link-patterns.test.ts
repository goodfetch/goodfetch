// Regular expressions in crawl link patterns in TypeScript (ADRs 0093, 0117
// and 0120; issue #3707), on an Attached engine of Foxhound's executable
// against the Proving ground: native `RegExp` values in `crawl.scope.include`,
// `crawl.scope.exclude`, `crawl.pathBudgets`, `sitemap`, and `ctx.enqueueLinks`
// admit and refuse the same URLs as equivalent globs, match as JS `RegExp.test`
// does, and fail start or `enqueueLinks` with `PatternUnsupportedError`
// (`pattern_unsupported`) naming the construct for look-around, back-references
// or `/v`.
import {
  Crawl,
  Foxhound,
  PatternUnsupportedError,
  seed,
  sitemap,
  type CrawlSettings,
  type Enqueued,
  type LinkPattern,
} from "@goodfetch/foxhound";
import { provingGroundUrl, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";

function fastSiteSettings(provingGround: {
  readonly resolve: Readonly<Record<string, string>>;
}): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    fetch: { tier: "http" },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
    politeness: { domain: { concurrency: 8, delay: 0 } },
    tls: { acceptInvalidCerts: { "scope.test": null } },
  };
}

function enqueueOutcome(answer: Enqueued): string {
  return answer.kind === "not_added" ? answer.reason : answer.kind;
}

async function expectUnsupported(action: () => Promise<unknown>, construct: string): Promise<void> {
  let caught: unknown;
  try {
    await action();
  } catch (error) {
    caught = error;
  }
  expect(caught).toBeInstanceOf(PatternUnsupportedError);
  expect(caught).toMatchObject({
    code: "pattern_unsupported",
    typedDetails: { construct },
  });
}

describe("Regex link patterns in TypeScript SDK (Attached engine)", { tags: ["hermetic"] }, () => {
  test.override("product", "foxhound");
  test.override("provingGroundSeed", 903);
  test.override("withBrowser", false);

  test(
    "RegExp in crawl.scope.include and crawl.scope.exclude matches glob reach and JS RegExp.test",
    {
      tags: ["attached", "setting:crawl.scope.include", "setting:crawl.scope.exclude"],
    },
    async ({ env, provingGround }) => {
      const url = (host: string, p: string): string => provingGroundUrl(provingGround, host, p);
      // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
      const foxhound = await Foxhound.connect({ env, settings: fastSiteSettings(provingGround) });

      const probes = [
        url("scope.test", "/about"),
        url("www.scope.test", "/news"),
        url("shop.scope.test", "/cart"),
        url("elsewhere.test", "/offsite"),
      ];

      async function runScope(scope: {
        readonly include?: readonly LinkPattern[];
        readonly exclude?: readonly LinkPattern[];
      }): Promise<string[]> {
        const answers: string[] = [];
        const crawl = new Crawl();
        const root = crawl.label("root");
        const page = crawl.label("page");
        crawl.handle(root, async (ctx) => {
          for (const target of probes) {
            answers.push(enqueueOutcome(await ctx.enqueue(target, page)));
          }
        });
        crawl.handle(page, () => undefined);
        const run = await foxhound.startCrawl(crawl, {
          seeds: [seed(url("scope.test", "/"), root)],
          settings: { crawl: { scope } },
        });
        const report = await run.finish();
        expect(report.lifecycle).toBe("finished");
        return answers;
      }

      const globInclude = await runScope({ include: ["**/about", "**/offsite"] });
      const regexInclude = await runScope({ include: [/\/ABOUT$/i, /\/offsite$/] });
      expect(regexInclude).toEqual(["added", "out_of_scope", "out_of_scope", "out_of_scope"]);
      expect(regexInclude).toEqual(globInclude);

      const globExclude = await runScope({ exclude: ["**/about"] });
      const regexExclude = await runScope({ exclude: [/\/about$/] });
      expect(regexExclude).toEqual(["out_of_scope", "added", "out_of_scope", "out_of_scope"]);
      expect(regexExclude).toEqual(globExclude);

      // Language parity: JS `RegExp` constructs (/i, ASCII \d/\w, g/y ignored,
      // class escaping) match the exact same URLs in the engine as `re.test(url)`.
      const parityUrls = [
        url("scope.test", "/items/42"),
        url("scope.test", "/ITEMS/99"),
        url("scope.test", "/items/abc"),
        url("scope.test", "/items/a-b"),
      ];
      const parityPatterns: readonly RegExp[] = [
        /\/items\/\d+$/i,
        /\/items\/\d+$/g,
        /\/items\/[\w]+$/,
        /\/items\/[a&&b][a-z]+$/,
        /\/items\/[a-z][--][a-z]$/,
      ];
      for (const pattern of parityPatterns) {
        const answers: string[] = [];
        const crawl = new Crawl();
        const root = crawl.label("root");
        const page = crawl.label("page");
        crawl.handle(root, async (ctx) => {
          for (const target of parityUrls) {
            answers.push(enqueueOutcome(await ctx.enqueue(target, page)));
          }
        });
        crawl.handle(page, () => undefined);
        const run = await foxhound.startCrawl(crawl, {
          seeds: [seed(url("scope.test", "/"), root)],
          settings: {
            crawl: {
              handleStatuses: [404],
              scope: { include: [pattern] },
            },
          },
        });
        const report = await run.finish();
        expect(report.lifecycle).toBe("finished");
        const expected = parityUrls.map((target) => {
          pattern.lastIndex = 0;
          return pattern.test(target) ? "added" : "out_of_scope";
        });
        expect(answers).toEqual(expected);
      }

      await foxhound.close();
    },
  );

  test(
    "RegExp in crawl.pathBudgets matches glob reach on facets.test",
    {
      tags: ["attached", "setting:crawl.path_budgets"],
    },
    async ({ env, provingGround }) => {
      const shopUrl = provingGroundUrl(provingGround, "facets.test", "/shop");
      // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
      const foxhound = await Foxhound.connect({ env, settings: fastSiteSettings(provingGround) });

      async function runShop(
        pathBudgets: readonly { readonly pattern: LinkPattern; readonly maxRequests: number }[],
      ): Promise<{
        listings: number;
        products: number;
        completeness: string | undefined;
        codes: string[];
      }> {
        let listings = 0;
        let products = 0;
        const crawl = new Crawl();
        const page = crawl.label("page");
        crawl.handle(page, async (ctx) => {
          if (ctx.request.url.includes("/shop?")) {
            listings += 1;
          } else if (ctx.request.url.includes("/products/")) {
            products += 1;
          }
          await ctx.enqueueLinks(ctx.page.locator("a[href]"), page);
        });
        const run = await foxhound.startCrawl(crawl, {
          seeds: [seed(shopUrl, page)],
          settings: { crawl: { pathBudgets } },
        });
        const report = await run.finish();
        expect(report.lifecycle).toBe("finished");
        return {
          listings,
          products,
          completeness: report.completeness,
          codes: (report.completenessReasons ?? []).map((r) => r.code),
        };
      }

      const globResult = await runShop([
        { pattern: "/shop?*", maxRequests: 5 },
        { pattern: "/shop**", maxRequests: 1 },
      ]);
      const regexResult = await runShop([
        { pattern: /^\/shop\?/, maxRequests: 5 },
        { pattern: /^\/shop/, maxRequests: 1 },
      ]);

      expect(regexResult).toEqual({
        listings: 5,
        products: 24,
        completeness: "incomplete",
        codes: ["crawl.path_budgets"],
      });
      expect(regexResult).toEqual(globResult);

      await foxhound.close();
    },
  );

  test(
    "RegExp in sitemap rules and enqueueLinks matches glob reach and refuses unsupported constructs",
    {
      tags: [
        "attached",
        "setting:crawl.scope.include",
        "setting:crawl.scope.exclude",
        "setting:crawl.path_budgets",
        "error:pattern_unsupported",
        "operation:crawl.start",
        "operation:crawl_request.enqueue_links",
      ],
    },
    async ({ env, provingGround }) => {
      // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
      const foxhound = await Foxhound.connect({ env, settings: fastSiteSettings(provingGround) });

      // 1) Sitemap rules: RegExp vs glob on sitemap-seed.test.
      const sitemapIndex = provingGroundUrl(
        provingGround,
        "sitemap-seed.test",
        "/sitemap-index.xml",
      );
      async function runSitemap(rules: readonly [LinkPattern, string][]): Promise<string[]> {
        const seen: string[] = [];
        const crawl = new Crawl();
        const labels = new Map<string, ReturnType<Crawl["label"]>>();
        for (const name of ["book", "shelf", "author"]) {
          const label = crawl.label(name);
          labels.set(name, label);
          crawl.handle(label, (ctx) => {
            seen.push(`${name} ${new URL(ctx.request.url).pathname}`);
          });
        }
        const boundRules = rules.map(([pat, name]) => {
          const label = labels.get(name);
          if (label === undefined) {
            throw new Error(`unknown label ${name}`);
          }
          return [pat, label] as const;
        });
        const run = await foxhound.startCrawl(crawl, {
          seeds: [sitemap(sitemapIndex, boundRules)],
        });
        const report = await run.finish();
        expect(report.lifecycle).toBe("finished");
        return seen.toSorted();
      }

      const globSitemap = await runSitemap([
        ["**/books/*", "book"],
        ["**/books/**", "shelf"],
        ["**/authors/*", "author"],
      ]);
      const regexSitemap = await runSitemap([
        [/\/books\/[^/]+$/, "book"],
        [/\/books\//, "shelf"],
        [/\/authors\/[^/]+$/, "author"],
      ]);
      expect(regexSitemap).toEqual([
        "author /authors/1",
        "author /authors/2",
        "book /books/1",
        "book /books/2",
        "book /books/3",
      ]);
      expect(regexSitemap).toEqual(globSitemap);

      // 2) enqueueLinks include/exclude: RegExp vs glob on links.test/answers/.
      const answersUrl = provingGroundUrl(provingGround, "links.test", "/answers/");
      async function runEnqueue(include: LinkPattern, exclude: LinkPattern): Promise<string[]> {
        const added: string[] = [];
        const crawl = new Crawl();
        const index = crawl.label("index");
        const page = crawl.label("page");
        crawl.handle(index, async (ctx) => {
          const result = await ctx.enqueueLinks(ctx.page.locator("ul.links a"), page, {
            include: [include],
            exclude: [exclude],
          });
          for (const entry of result.links) {
            if (entry.kind === "added") {
              added.push(entry.url);
            }
          }
        });
        crawl.handle(page, () => undefined);
        const run = await foxhound.startCrawl(crawl, {
          seeds: [seed(answersUrl, index)],
        });
        const report = await run.finish();
        expect(report.lifecycle).toBe("finished");
        return added;
      }

      const globEnqueue = await runEnqueue("**/answers/*", "**/answers/2");
      const regexEnqueue = await runEnqueue(/\/answers\/\d+/, /\/answers\/2$/);
      expect(regexEnqueue).toEqual([
        provingGroundUrl(provingGround, "links.test", "/answers/1"),
        provingGroundUrl(provingGround, "links.test", "/answers/3"),
      ]);
      expect(regexEnqueue).toEqual(globEnqueue);

      // 3) Unsupported constructs fail start (crawl-wide) and enqueueLinks (in handler).
      const refusalCrawl = new Crawl();
      const idx = refusalCrawl.label("index");
      const pg = refusalCrawl.label("page");
      const handlerCaught: string[] = [];
      refusalCrawl.handle(idx, async (ctx) => {
        for (const [opts, construct] of [
          [{ include: [/\/answers\/(?=\d+)/] }, "look_around"],
          [{ exclude: [/\/answers\/(\d)\1/] }, "backreference"],
          [{ include: [new RegExp("/answers/\\d+", "v")] }, "other"],
        ] as const) {
          await expectUnsupported(
            () => ctx.enqueueLinks(ctx.page.locator("ul.links a"), pg, opts),
            construct,
          );
          handlerCaught.push(construct);
        }
      });
      refusalCrawl.handle(pg, () => undefined);

      await expectUnsupported(
        () =>
          foxhound.startCrawl(refusalCrawl, {
            seeds: [seed(answersUrl, idx)],
            settings: { crawl: { scope: { include: [/\/answers\/(?=\d+)/] } } },
          }),
        "look_around",
      );
      await expectUnsupported(
        () =>
          foxhound.startCrawl(refusalCrawl, {
            seeds: [seed(answersUrl, idx)],
            settings: { crawl: { scope: { exclude: [/\/answers\/(\d)\1/] } } },
          }),
        "backreference",
      );
      await expectUnsupported(
        () =>
          foxhound.startCrawl(refusalCrawl, {
            seeds: [seed(answersUrl, idx)],
            settings: {
              crawl: { pathBudgets: [{ pattern: /^\/shop(?=\?)/, maxRequests: 5 }] },
            },
          }),
        "look_around",
      );
      await expectUnsupported(
        () =>
          foxhound.startCrawl(refusalCrawl, {
            seeds: [sitemap(sitemapIndex, [[/\/books\/(\d)\1/, pg]])],
          }),
        "backreference",
      );

      const refusalRun = await foxhound.startCrawl(refusalCrawl, {
        seeds: [seed(answersUrl, idx)],
      });
      const refusalReport = await refusalRun.finish();
      expect(refusalReport.lifecycle).toBe("finished");
      expect(handlerCaught).toEqual(["look_around", "backreference", "other"]);

      await foxhound.close();
    },
  );
});
