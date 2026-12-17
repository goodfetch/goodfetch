// J-164, "Crawl static, script-rendered and scrolling pages with one handler",
// on the `sdk-typescript` surface (golden scenario 06; ADRs 0020, 0063, 0069,
// 0086, 0093, 0110 and 0117; spec #582, ticket #1052).
import {
  Crawl,
  Foxhound,
  seed,
  type CrawlContext,
  type CrawlRequestOutcome,
  type CrawlRun,
  type CrawlSettings,
  type Dataset,
  type DatasetRecord,
  type PageRead,
} from "@goodfetch/foxhound";
import {
  journey,
  provingGroundObservations,
  provingGroundUrl,
  test,
  type ObservedRequest,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";
import { expect } from "vitest";

const RUN_ID = "mixed-tier-scenario-06";

interface QuoteRecord {
  readonly source: string;
  readonly id: string;
  readonly text: string;
}

interface FeedApiItem {
  readonly id: string;
  readonly name: string;
}

function isFeedApiItem(value: unknown): value is FeedApiItem {
  return (
    typeof value === "object" &&
    value !== null &&
    "id" in value &&
    typeof value.id === "string" &&
    "name" in value &&
    typeof value.name === "string"
  );
}

function settingsFor(provingGround: ProvingGroundDescription): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    fetch: { tier: "auto", httpFrom: "learned" },
    browser: { blockResources: ["image", "font"] },
    consent: { handling: "off" },
    politeness: {
      domain: { concurrency: 1, delay: 0 },
      backoff: { enabled: false },
    },
    crawl: {
      handler: { concurrency: 1 },
      retry: { max: 0 },
    },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
  };
}

function stringList(values: PageRead["values"], field: string): string[] {
  const value = values[field];
  return Array.isArray(value)
    ? value.filter((entry): entry is string => typeof entry === "string")
    : [];
}

function hostOf(request: ObservedRequest): string {
  return request.host.split(":")[0] ?? request.host;
}

function isCaseRequest(request: ObservedRequest): boolean {
  return request.target !== "/robots.txt" && request.target !== "/favicon.ico";
}

async function handlePage(context: CrawlContext, quotes: Dataset<QuoteRecord>): Promise<void> {
  const url = context.request.url;
  const label = context.request.label;
  if (label === "scroll" || label === "scroll_api") {
    const response = await context.keptResponse(
      { kind: "glob", pattern: "**/api/feed/1" },
      { timeout: 15_000 },
    );
    const body: unknown = await response.json();
    const rawItems =
      typeof body === "object" && body !== null && "items" in body && Array.isArray(body.items)
        ? body.items
        : [];
    const items = rawItems.filter(isFeedApiItem);
    if (items.length === 0) {
      throw new Error("scrolling feed returned no items");
    }
    for (const item of items) {
      await context.push(quotes, { source: url, id: item.id, text: item.name });
    }
    return;
  }
  if (label === "pictured") {
    const { values } = await context.page.read({
      heading: { locator: { kind: "css", selector: "h1" } },
    });
    const heading = typeof values.heading === "string" ? values.heading : "";
    await context.push(quotes, { source: url, id: url, text: heading });
    return;
  }
  await context.page.locator("li.product, li.item").waitForCount({ min: 1 }, { timeout: 3_000 });
  const { values } = await context.page.read({
    items: { list: { locator: { kind: "css", selector: "li.product, li.item" } } },
  });
  const items = stringList(values, "items");
  if (items.length === 0) {
    throw new Error("page has no quotes");
  }
  for (let i = 0; i < items.length; i += 1) {
    const text = items[i];
    if (text !== undefined) {
      await context.push(quotes, { source: url, id: `${url}#${String(i)}`, text });
    }
  }
}

test(
  "J-164@sdk-typescript",
  {
    tags: ["browser", "J-164", "sdk-typescript"],
  },
  journey(
    async (run) => {
      const provingGround = run.provingGround;
      if (provingGround === undefined) {
        throw new Error("J-164 requires a Proving ground");
      }

      const crawl = new Crawl();
      const staticLabel = crawl.label("static", { settings: { fetch: { tier: "http" } } });
      const mixedLabel = crawl.label("mixed");
      const picturedLabel = crawl.label("pictured", { settings: { fetch: { tier: "browser" } } });
      const scrollLabel = crawl.label("scroll", {
        settings: {
          fetch: {
            tier: "browser",
            keptResponses: { urls: ["**/api/feed/*"] },
          },
        },
      });
      const scrollApiLabel = crawl.label("scroll_api", {
        settings: {
          fetch: {
            keptResponses: { urls: ["**/api/feed/*"] },
          },
        },
      });
      const quotes = crawl.dataset<QuoteRecord>("quotes");

      for (const label of [staticLabel, mixedLabel, picturedLabel, scrollLabel, scrollApiLabel]) {
        crawl.handle(label, (context) => handlePage(context, quotes));
      }

      let foxhound: Foxhound | undefined;
      let crawlRun: CrawlRun | undefined;
      let lifecycle = "";
      let records: DatasetRecord<QuoteRecord>[] = [];
      let outcomes: CrawlRequestOutcome[] = [];
      let observed: readonly ObservedRequest[] = [];

      const staticUrl1 = provingGroundUrl(provingGround, "catalog.test", "/catalog/1");
      const staticUrl2 = provingGroundUrl(provingGround, "catalog.test", "/catalog/2");
      const staticUrls = [staticUrl1, staticUrl2];
      const mixedSamples = [
        provingGroundUrl(provingGround, "tiers.test", "/mixed/1"),
        provingGroundUrl(provingGround, "tiers.test", "/mixed/3"),
        provingGroundUrl(provingGround, "tiers.test", "/mixed/5"),
      ];
      const mixedLearnedStaticUrl = provingGroundUrl(provingGround, "tiers.test", "/mixed/7");
      const scriptRenderedUrls = [
        provingGroundUrl(provingGround, "tiers.test", "/mixed/2"),
        provingGroundUrl(provingGround, "tiers.test", "/mixed/4"),
      ];
      const picturedUrl = provingGroundUrl(provingGround, "tiers.test", "/pictured/1");
      const scrollBrowserUrl = provingGroundUrl(provingGround, "1.rendered.test", "/feed");
      const scrollApiSamples = [
        provingGroundUrl(provingGround, "rendered.test", "/feed?n=1"),
        provingGroundUrl(provingGround, "rendered.test", "/feed?n=2"),
        provingGroundUrl(provingGround, "rendered.test", "/feed?n=3"),
      ];
      const scrollApiLearnedUrl = provingGroundUrl(provingGround, "rendered.test", "/feed?n=4");
      const emptyUrl = provingGroundUrl(provingGround, "tiers.test", "/states");
      const robotsDisallowedUrl = provingGroundUrl(
        provingGround,
        "tokens.access-policy.test",
        "/foxhound/1",
      );

      try {
        await run.step(
          "Run one mixed-tier crawl with a single handler over static, script-rendered, pictured, scrolling, empty and robots-disallowed Proving ground pages with `browser.block_resources` blocking images and fonts",
          async () => {
            foxhound = await Foxhound.connect({ env: run.env });
            crawlRun = await foxhound.startCrawl(crawl, {
              runId: RUN_ID,
              seeds: [
                seed(staticUrl1, staticLabel),
                seed(staticUrl2, staticLabel),
                ...mixedSamples.map((url) => seed(url, mixedLabel)),
                seed(mixedLearnedStaticUrl, mixedLabel),
                ...scriptRenderedUrls.map((url) => seed(url, mixedLabel)),
                seed(emptyUrl, mixedLabel),
                seed(robotsDisallowedUrl, mixedLabel),
                seed(picturedUrl, picturedLabel),
                seed(scrollBrowserUrl, scrollLabel),
                ...scrollApiSamples.map((url) => seed(url, scrollApiLabel)),
                seed(scrollApiLearnedUrl, scrollApiLabel),
              ],
              settings: settingsFor(provingGround),
            });
            const report = await crawlRun.finish();
            lifecycle = report.lifecycle;
          },
        );

        await run.step(
          "Read the Run's committed Records with Provenance, request outcomes and the Proving ground's observed requests",
          async () => {
            if (crawlRun === undefined) throw new Error("crawl not started");
            const committed: DatasetRecord<QuoteRecord>[] = [];
            for await (const record of crawlRun.records(quotes)) {
              committed.push(record);
            }
            records = committed;
            const ended: CrawlRequestOutcome[] = [];
            for await (const outcome of crawlRun.outcomes()) {
              ended.push(outcome);
            }
            outcomes = ended;
            observed = (await provingGroundObservations(provingGround)).requests.filter(
              isCaseRequest,
            );
          },
        );

        await run.check(
          "Each static page's Provenance says `http` (forced on the static Label and compared after sampling on the mixed Label)",
          () => {
            expect(lifecycle).toBe("finished");
            for (const url of staticUrls) {
              const pageRecords = records.filter((r) => r.value.source === url);
              expect(pageRecords.length).toBeGreaterThan(0);
              for (const record of pageRecords) {
                expect(record.provenance.tier?.tier).toBe("http");
                expect(record.provenance.tier?.chosen).toBe("forced");
              }
            }
            const learnedRecords = records.filter((r) => r.value.source === mixedLearnedStaticUrl);
            expect(learnedRecords.length).toBeGreaterThan(0);
            for (const record of learnedRecords) {
              expect(record.provenance.tier?.tier).toBe("http");
              expect(record.provenance.tier?.chosen).toBe("compared");
            }
          },
        );

        await run.check(
          "Each script-rendered page escalated to `browser` without counting a retry",
          () => {
            for (const url of scriptRenderedUrls) {
              const pageRecords = records.filter((r) => r.value.source === url);
              expect(pageRecords.length).toBeGreaterThan(0);
              for (const record of pageRecords) {
                expect(record.provenance.tier?.tier).toBe("browser");
                expect(record.provenance.tier?.chosen).toBe("escalation");
              }
              const outcome = outcomes.find((o) => o.request.url === url);
              expect(outcome?.kind).toBe("succeeded");
              expect(outcome?.attempts).toBe(1);
              expect(outcome?.errors).toEqual([]);
            }
          },
        );

        await run.check(
          "The scrolling page's first JSON call is read from a kept response with the Proving ground receiving the page and the call once each, on `browser` and once learned onto `discovered_api`",
          () => {
            const scrollBrowserRecords = records.filter((r) => r.value.source === scrollBrowserUrl);
            expect(scrollBrowserRecords).toHaveLength(6);
            for (const record of scrollBrowserRecords) {
              expect(record.provenance.tier?.tier).toBe("browser");
            }
            const renderedOne = observed
              .filter((req) => hostOf(req) === "1.rendered.test")
              .map((req) => req.target);
            expect(renderedOne).toEqual(["/feed", "/api/feed/1"]);

            const scrollApiRecords = records.filter((r) => r.value.source === scrollApiLearnedUrl);
            expect(scrollApiRecords).toHaveLength(6);
            for (const record of scrollApiRecords) {
              expect(record.provenance.tier?.tier).toBe("discovered_api");
              expect(record.provenance.tier?.chosen).toBe("compared");
            }
            const renderedAll = observed
              .filter((req) => hostOf(req) === "rendered.test")
              .map((req) => req.target);
            const fourthPos = renderedAll.lastIndexOf("/feed?n=4");
            expect(fourthPos).toBeGreaterThanOrEqual(0);
            expect(renderedAll.slice(fourthPos)).toEqual(["/feed?n=4", "/api/feed/1"]);
          },
        );

        await run.check("No image or font is requested by a browser page", () => {
          const picturedRecords = records.filter((r) => r.value.source === picturedUrl);
          expect(picturedRecords).toHaveLength(1);
          expect(picturedRecords[0]?.provenance.tier?.tier).toBe("browser");
          const leakedAssets = observed
            .filter(
              (req) =>
                req.target.startsWith("/images/") ||
                req.target.startsWith("/fonts/") ||
                req.target.endsWith(".gif") ||
                req.target.endsWith(".woff2"),
            )
            .map((req) => `${hostOf(req)}${req.target}`);
          expect(leakedAssets).toEqual([]);
        });

        await run.check(
          "A page with no quote never ends `succeeded`, and a robots-disallowed path for `goodfetch-foxhound` is skipped without reaching the site",
          () => {
            const emptyOutcome = outcomes.find((o) => o.request.url === emptyUrl);
            expect(emptyOutcome?.kind).toBe("failed");
            expect(records.filter((r) => r.value.source === emptyUrl)).toEqual([]);

            const robotsOutcome = outcomes.find((o) => o.request.url === robotsDisallowedUrl);
            expect(robotsOutcome).toMatchObject({ kind: "skipped", reason: "robots_txt" });
            const disallowedHits = observed.filter(
              (req) => hostOf(req) === "tokens.access-policy.test" && req.target === "/foxhound/1",
            );
            expect(disallowedHits).toEqual([]);
          },
        );
      } finally {
        await crawlRun?.close();
        await foxhound?.close();
      }
    },
    { browser: true },
  ),
);
