// J-081, "Load a crawl's Records into a retrieval program", on the
// `adapter-langchain` (TypeScript) surface (ADRs 0063, 0070 and 0095;
// spec #611, issue 1523).
import { Crawl, Foxhound, seed } from "@goodfetch/foxhound";
import { connectOver } from "@goodfetch/foxhound/testing";
import { journey, playScript, provingGroundUrl, test } from "@goodfetch/test-support";
import { expect } from "vitest";
import { FoxhoundDatasetLoader } from "../../src/index.ts";

const HOST = "shop.test";
const RUN_ID = "j081-ts-catalog";

const STEP_START_CRAWL =
  "Start a Foxhound crawl over the Proving ground's catalog pages, committing multiple Records into the `catalog` Dataset";
const STEP_LAZY_TWO =
  "Consume two Documents lazily from `FoxhoundDatasetLoader` (TypeScript and Python) and `FoxhoundReader` (Python) with `follow = false` and verify that the underlying stream stops after two Documents without reading the rest";
const STEP_FULL_READ =
  "Read the full `catalog` Dataset through each loader with `contentField` and `metadataFields` set, verifying every Document carries `run_id`, `dataset`, `number`, `url`, `request_id`, `committed_at`, and the requested metadata fields, matching the oracle";
const STEP_FOLLOW_LIVE =
  "Start a live crawl with `crawl.keep_alive`, open a concurrent reader with `follow = true` while the crawl is still live (proving no writer lock is taken), commit additional Records, finish the Run, and verify the reader yields the newly committed Records and ends with the Run";

const CHECK_LAZY =
  "Consuming two Documents from each loader reads only two Records from the stream and closes it cleanly";
const CHECK_METADATA =
  "Every loaded Document carries the requested `pageContent`/`text` and metadata (`run_id`, `dataset`, `number`, `url`, `request_id`, `committed_at`, plus requested `metadataFields`)";
const CHECK_FOLLOW =
  "With `follow = true`, each loader reads concurrently without a writer lock, yields Records committed while the Run is live, and terminates cleanly when the Run ends";

test(
  "J-081@adapter-langchain",
  { tags: ["hermetic", "J-081", "adapter-langchain", "story:11-1138"] },
  journey(async (run) => {
    const provingGround = run.provingGround;
    if (provingGround === undefined) {
      throw new TypeError("J-081 requires a Proving ground");
    }
    const ip = provingGround.resolve[HOST];
    if (ip === undefined) {
      throw new TypeError(`missing resolve entry for ${HOST}`);
    }

    const url1 = provingGroundUrl(provingGround, HOST, "/1");
    const url2 = provingGroundUrl(provingGround, HOST, "/2");
    const url3 = provingGroundUrl(provingGround, HOST, "/3");
    const url4 = provingGroundUrl(provingGround, HOST, "/4");

    const crawl = new Crawl();
    const itemLabel = crawl.label("item");
    const catalogDs = crawl.dataset<{ readonly body: string; readonly slug: string }>("catalog");

    crawl.handle(itemLabel, async (context) => {
      const slug = context.request.url.split("/").at(-1) ?? "unknown";
      await context.push(catalogDs, {
        body: `Catalog page ${slug}`,
        slug,
      });
    });

    // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK's own factory.
    await using foxhound = await Foxhound.connect({ env: run.env });
    let crawlRun: Awaited<ReturnType<Foxhound["startCrawl"]>> | undefined;
    let lazyNumbers: number[] = [];
    let lazyScriptFinished = false;
    let fullDocs: { pageContent: string; metadata: Record<string, unknown> }[] = [];
    let followedNumbers: number[] = [];

    try {
      await run.step(STEP_START_CRAWL, async () => {
        crawlRun = await foxhound.startCrawl(crawl, {
          runId: RUN_ID,
          seeds: [seed(url1, itemLabel), seed(url2, itemLabel), seed(url3, itemLabel)],
          settings: {
            crawl: { keepAlive: true },
            fetch: { tier: "http" },
            network: { resolve: { [HOST]: [ip] } },
            egress: { privateRanges: [HOST] },
            sitePreferences: { respectRobotsTxt: false },
          },
        });
        // Synchronize deterministically on Record 3 committing (no real sleeps).
        for await (const rec of crawlRun.records(catalogDs)) {
          if (rec.number >= 3) {
            break;
          }
        }
      });

      await run.step(STEP_LAZY_TWO, async () => {
        // 1. Live engine lazy two-record read with `follow: false`.
        const lazyLoader = new FoxhoundDatasetLoader({
          foxhound,
          runId: RUN_ID,
          dataset: "catalog",
          contentField: "body",
          metadataFields: ["slug"],
          follow: false,
        });
        for await (const doc of lazyLoader.lazyLoad()) {
          lazyNumbers.push(Number(doc.metadata["number"]));
          if (lazyNumbers.length === 2) {
            break;
          }
        }

        // 2. Scripted engine proof that breaking after 2 Documents sends `$/cancel`
        // immediately without reading Records 3..10.
        const played = playScript("run/foxhound-loader-lazy.json");
        await using scripted = await connectOver(played.transport);
        const scriptedLoader = new FoxhoundDatasetLoader({
          foxhound: scripted,
          runId: "lazy-run",
          dataset: "catalog",
          contentField: "body",
          metadataFields: ["category"],
          follow: false,
        });
        let seen = 0;
        for await (const doc of scriptedLoader.lazyLoad()) {
          expect(Number(doc.metadata["number"])).toBeGreaterThanOrEqual(1);
          seen += 1;
          if (seen === 2) {
            break;
          }
        }
        await scripted.close();
        lazyScriptFinished = played.done().kind === "finished";
      });

      await run.step(STEP_FULL_READ, async () => {
        const fullLoader = new FoxhoundDatasetLoader({
          foxhound,
          runId: RUN_ID,
          dataset: "catalog",
          contentField: "body",
          metadataFields: ["slug"],
          follow: false,
        });
        const loaded = await fullLoader.load();
        fullDocs = loaded.map((doc) => ({
          pageContent: doc.pageContent,
          metadata: doc.metadata,
        }));
      });

      await run.step(STEP_FOLLOW_LIVE, async () => {
        if (crawlRun === undefined) {
          throw new TypeError("crawlRun not initialized");
        }
        const activeRun = crawlRun;
        const followLoader = new FoxhoundDatasetLoader({
          foxhound,
          runId: RUN_ID,
          dataset: "catalog",
          contentField: "body",
          metadataFields: ["slug"],
          after: 2,
          follow: true,
        });

        let resolveSawThird: (() => void) | undefined;
        const sawThird = new Promise<void>((resolve) => {
          resolveSawThird = resolve;
        });
        let resolveSawFourth: (() => void) | undefined;
        const sawFourth = new Promise<void>((resolve) => {
          resolveSawFourth = resolve;
        });

        const followTask = (async () => {
          for await (const doc of followLoader.lazyLoad()) {
            const num = Number(doc.metadata["number"]);
            followedNumbers.push(num);
            if (num === 3) {
              resolveSawThird?.();
            }
            if (num === 4) {
              resolveSawFourth?.();
            }
          }
        })();

        // Wait until follower has opened `openCrawlRun` and received Record 3 while live.
        await sawThird;
        await activeRun.addSeed(url4, itemLabel);
        await sawFourth;
        await activeRun.finish();
        await followTask;
      });

      await run.check(CHECK_LAZY, () => {
        expect(lazyNumbers).toEqual([1, 2]);
        expect(lazyScriptFinished).toBe(true);
      });

      await run.check(CHECK_METADATA, () => {
        expect(fullDocs).toHaveLength(3);
        for (const [index, doc] of fullDocs.entries()) {
          expect(doc.metadata["run_id"]).toBe(RUN_ID);
          expect(doc.metadata["dataset"]).toBe("catalog");
          expect(doc.metadata["number"]).toBe(index + 1);
          expect(typeof doc.metadata["url"]).toBe("string");
          expect(typeof doc.metadata["request_id"]).toBe("string");
          expect(typeof doc.metadata["committed_at"]).toBe("string");
          expect(typeof doc.metadata["slug"]).toBe("string");
          expect(doc.pageContent).toBe(`Catalog page ${String(doc.metadata["slug"])}`);
        }
      });

      await run.check(CHECK_FOLLOW, () => {
        expect(followedNumbers).toEqual([3, 4]);
      });
    } finally {
      if (crawlRun !== undefined) {
        await crawlRun.close();
      }
    }
  }),
);
