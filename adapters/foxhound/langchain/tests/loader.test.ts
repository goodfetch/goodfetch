// Tests for `FoxhoundDatasetLoader` in `@goodfetch/foxhound-langchain`
// (ADRs 0070 and 0095; spec #611, issue 1523, Journey J-081, story:11-1138):
// - lazy yielding: reading two Documents causes no read of the rest;
// - reads through `openCrawlRun` with no writer lock;
// - metadata carries `run_id`, `dataset`, `number`, `url`, `request_id`,
//   `committed_at`, plus requested `metadataFields`;
// - `follow: false` stops at committed Records; `follow: true` yields Records
//   committed while the Run is live and ends with the Run.
import { Crawl, Foxhound, seed, type CrawlRunView, type DatasetRecord } from "@goodfetch/foxhound";
import { provingGroundUrl, test } from "@goodfetch/test-support";
import { describe, expect, it } from "vitest";
import { FoxhoundDatasetLoader, type FoxhoundLoaderClient } from "../src/index.ts";

describe("FoxhoundDatasetLoader lazy streaming contract", () => {
  it(
    "reads only two Records from openCrawlRun when consumer stops after two Documents",
    { tags: ["adapter:langchain", "story:11-1138"] },
    async () => {
      let pulled = 0;
      let streamClosed = false;
      let viewClosed = false;

      const fakeView = {
        records: () => ({
          [Symbol.asyncIterator]() {
            return {
              async next() {
                pulled += 1;
                if (pulled > 10) {
                  return { done: true as const, value: undefined };
                }
                const record: DatasetRecord<Record<string, unknown>> = {
                  number: pulled,
                  url: `https://shop.test/item/${pulled}`,
                  requestId: `req-${pulled}`,
                  committedAt: new Date(`2026-11-29T00:00:0${pulled}.000Z`),
                  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- unit stub needs no full provenance tree.
                  provenance: {} as DatasetRecord["provenance"],
                  value: {
                    body: `Item ${pulled} body`,
                    category: `cat-${pulled}`,
                    extra: "ignored",
                  },
                };
                return { done: false as const, value: record };
              },
              async return() {
                streamClosed = true;
                return { done: true as const, value: undefined };
              },
            };
          },
        }),
        async close() {
          viewClosed = true;
        },
      };

      const fakeClient: FoxhoundLoaderClient = {
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- unit stub implements the CrawlRunView slice used by the loader.
        openCrawlRun: async () => fakeView as unknown as CrawlRunView,
        call: async () => ({ through: 10 }),
      };

      const loader = new FoxhoundDatasetLoader({
        foxhound: fakeClient,
        runId: "lazy-run",
        dataset: "catalog",
        contentField: "body",
        metadataFields: ["category"],
        follow: false,
      });

      const collected = [];
      for await (const doc of loader.lazyLoad()) {
        collected.push(doc);
        if (collected.length === 2) {
          break;
        }
      }

      expect(collected).toHaveLength(2);
      expect(pulled).toBe(2);
      expect(streamClosed).toBe(true);
      expect(viewClosed).toBe(true);
      expect(collected[0]?.pageContent).toBe("Item 1 body");
      expect(collected[0]?.metadata).toEqual({
        run_id: "lazy-run",
        dataset: "catalog",
        number: 1,
        url: "https://shop.test/item/1",
        request_id: "req-1",
        committed_at: "2026-11-29T00:00:01.000Z",
        category: "cat-1",
      });
    },
  );
});

describe("Journey J-081: FoxhoundDatasetLoader against a real Attached Foxhound engine", () => {
  test.override("provingGroundSeed", 81);
  test.override("product", "foxhound");

  test(
    "loads catalog Records lazily, follows a live Run without a writer lock, and ends with the Run",
    { tags: ["adapter:langchain", "story:11-1138"] },
    async ({ env, provingGround }) => {
      const host = "shop.test";
      const ip = provingGround.resolve[host];
      expect(ip).toBeDefined();
      if (ip === undefined) {
        throw new Error(`missing resolve entry for ${host}`);
      }
      const url1 = provingGroundUrl(provingGround, host, "/1");
      const url2 = provingGroundUrl(provingGround, host, "/2");
      const url3 = provingGroundUrl(provingGround, host, "/3");
      const url4 = provingGroundUrl(provingGround, host, "/4");

      // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK's own factory.
      await using foxhound = await Foxhound.connect({ env });

      const crawl = new Crawl();
      const itemLabel = crawl.label("item");
      const catalog = crawl.dataset<{ body: string; category: string }>("catalog");
      crawl.handle(itemLabel, async (ctx) => {
        const slug = ctx.request.url.split("/").at(-1) ?? "0";
        await ctx.push(catalog, {
          body: `Catalog item ${slug}`,
          category: `cat-${slug}`,
        });
      });

      const runId = "j081-ts-catalog";
      await using crawlRun = await foxhound.startCrawl(crawl, {
        runId,
        seeds: [seed(url1, itemLabel), seed(url2, itemLabel), seed(url3, itemLabel)],
        settings: {
          crawl: { keepAlive: true },
          fetch: { tier: "http" },
          network: { resolve: { [host]: [ip] } },
          egress: { privateRanges: [host] },
          sitePreferences: { respectRobotsTxt: false },
        },
      });

      // Wait until the first 3 seeds have committed into `catalog`.
      for (let attempt = 0; attempt < 60; attempt += 1) {
        const page = await foxhound.call("dataset.page", {
          run_id: runId,
          dataset: "catalog",
          columns: [],
          limit: 1,
        });
        const through =
          typeof page === "object" && page !== null && "through" in page ? page.through : 0;
        if (typeof through === "number" && through >= 3) {
          break;
        }
        await new Promise((resolve) => setTimeout(resolve, 50));
      }

      // 1. Lazy read of 2 Documents with `follow: false` while Run is still live (no writer lock).
      const lazyLoader = new FoxhoundDatasetLoader({
        foxhound,
        runId,
        dataset: "catalog",
        contentField: "body",
        metadataFields: ["category"],
        follow: false,
      });
      const firstTwo = [];
      for await (const doc of lazyLoader.lazyLoad()) {
        firstTwo.push(doc);
        if (firstTwo.length === 2) {
          break;
        }
      }
      expect(firstTwo).toHaveLength(2);
      for (const [index, doc] of firstTwo.entries()) {
        expect(doc.pageContent).toMatch(/^Catalog item /);
        expect(doc.metadata["run_id"]).toBe(runId);
        expect(doc.metadata["dataset"]).toBe("catalog");
        expect(doc.metadata["number"]).toBe(index + 1);
        expect(typeof doc.metadata["url"]).toBe("string");
        expect(typeof doc.metadata["request_id"]).toBe("string");
        expect(typeof doc.metadata["committed_at"]).toBe("string");
        expect(typeof doc.metadata["category"]).toBe("string");
      }

      // 2. Snapshot `follow: false` returns the 3 committed Records and ends while Run is live.
      const snapshotDocs = await lazyLoader.load();
      expect(snapshotDocs).toHaveLength(3);

      // 3. `follow: true` with `after: 2` yields Record 3 + newly added Record 4 and ends with Run.
      const followLoader = new FoxhoundDatasetLoader({
        foxhound,
        runId,
        dataset: "catalog",
        contentField: "body",
        metadataFields: ["category"],
        after: 2,
        follow: true,
      });

      const followPromise = followLoader.load();
      await crawlRun.addSeed(seed(url4, itemLabel));
      await crawlRun.finish();

      const followedDocs = await followPromise;
      expect(followedDocs.map((d) => d.metadata["number"])).toEqual([3, 4]);
    },
  );
});
