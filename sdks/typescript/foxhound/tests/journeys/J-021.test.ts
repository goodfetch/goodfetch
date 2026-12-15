// J-021, "Feed a keep-alive run new work until it is let finish", on the
// `sdk-typescript` surface (ADRs 0063, 0093 and 0102): starts a keep-alive
// crawl through `@goodfetch/foxhound` with nothing admitted to do, waits while
// confirming it stays `running` and `idle`, feeds it the catalog's first
// listing page through `addSeed()`, confirms it processes the added work and
// stays `running` until `finish()` lets it end, and verifies all catalog
// Records against the oracle.
//
// Covers: story:3-128, story:6-210, row:RT-12
import { setTimeout as delay } from "node:timers/promises";
import {
  Crawl,
  Foxhound,
  seed,
  type CrawlContext,
  type CrawlRun,
  type CrawlRunProgress,
  type CrawlRunReport,
  type CrawlSettings,
  type Dataset,
  type Enqueued,
  type Label,
  type PageRead,
} from "@goodfetch/foxhound";
import {
  journey,
  taskStartUrl,
  test,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";
import { expect } from "vitest";

const IDLE_WAIT_MS = 250;

interface Product {
  readonly id: string;
  readonly name: string;
  readonly price: string;
}

function crawlSettings(provingGround: ProvingGroundDescription): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    fetch: { tier: "http" },
    politeness: { domain: { concurrency: 4, delay: 0 } },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
    crawl: { keepAlive: true },
  };
}

function readTexts(values: PageRead["values"], field: string): string[] {
  const list = values[field];
  if (!Array.isArray(list) || !list.every((value) => typeof value === "string")) {
    throw new TypeError(`the listing page gave no string list for ${field}`);
  }
  return list;
}

async function crawlListing(
  context: CrawlContext<unknown>,
  label: Label,
  into: Dataset<Product>,
): Promise<void> {
  const { values } = await context.page.read({
    ids: { list: { locator: { kind: "css", selector: "li.product" }, attribute: "data-id" } },
    names: { list: { locator: { kind: "css", selector: "li.product a" } } },
    prices: {
      list: {
        locator: { kind: "css", selector: "li.product span.price" },
        match: { pattern: "([0-9]+\\.[0-9]{2})" },
      },
    },
    next: { locator: { kind: "css", selector: "a[rel=next]" }, attribute: "href" },
  });
  const ids = readTexts(values, "ids");
  const names = readTexts(values, "names");
  const prices = readTexts(values, "prices");
  if (names.length !== ids.length || prices.length !== ids.length) {
    throw new Error(
      `the page lists ${String(ids.length)} products but ${String(names.length)} names and ${String(prices.length)} prices`,
    );
  }
  for (const [index, id] of ids.entries()) {
    await context.push(into, {
      id,
      name: names[index] ?? "",
      price: prices[index] ?? "",
    });
  }
  const next = values["next"];
  if (typeof next === "string") {
    await context.enqueue(next, label);
  }
}

async function readCurrentProgress(crawlRun: CrawlRun): Promise<CrawlRunProgress> {
  const stream = crawlRun.progress();
  try {
    const first = await stream[Symbol.asyncIterator]().next();
    if (first.done) {
      throw new Error("progress stream ended without yielding a snapshot");
    }
    return first.value;
  } finally {
    stream.close();
  }
}

test(
  "J-021@sdk-typescript",
  {
    tags: ["hermetic", "J-021", "sdk-typescript", "story:3-128", "story:6-210", "row:RT-12"],
  },
  journey(async (run) => {
    const provingGround = run.provingGround;
    if (provingGround === undefined) {
      throw new Error("J-021 requires a Proving ground");
    }

    const handledUrls: string[] = [];
    const crawl = new Crawl();
    const listing = crawl.label("listing");
    const products = crawl.dataset<Product>("products", { key: ["id"] });
    crawl.handle(listing, async (context) => {
      handledUrls.push(context.request.url);
      await crawlListing(context, listing, products);
    });

    let foxhound: Foxhound | undefined;
    let crawlRun: CrawlRun | undefined;
    let initialSeeds: readonly Enqueued[] = [];
    let idleBeforeWait: CrawlRunProgress | undefined;
    let idleAfterWait: CrawlRunProgress | undefined;
    let handledBeforeSeed = 0;
    let addedSeed: Enqueued | undefined;
    let idleAfterWork: CrawlRunProgress | undefined;
    let handledBeforeFinish = 0;
    let report: CrawlRunReport | undefined;
    let committed: Product[] = [];

    try {
      await run.step("Start a keep-alive Crawl of the catalog with no seed", async () => {
        foxhound = await Foxhound.connect({ env: run.env });
        // `crawl.start` requires at least one seed entry in the protocol schema;
        // a refused relative URL admits zero work so the keep-alive Frontier starts empty.
        crawlRun = await foxhound.startCrawl(crawl, {
          runId: "keep-alive-catalog",
          seeds: [seed("/no-initial-seed", listing)],
          settings: crawlSettings(provingGround),
        });
        initialSeeds = crawlRun.seeds();
      });

      await run.step("Wait while the Crawl has nothing to do", async () => {
        if (crawlRun === undefined) {
          throw new Error("keep-alive crawl not started");
        }
        idleBeforeWait = await readCurrentProgress(crawlRun);
        await delay(IDLE_WAIT_MS);
        idleAfterWait = await readCurrentProgress(crawlRun);
        handledBeforeSeed = handledUrls.length;
      });

      await run.step("Add the catalog's first listing page to the Crawl as new work", async () => {
        if (crawlRun === undefined) {
          throw new Error("keep-alive crawl not started");
        }
        const start = await taskStartUrl(provingGround, "catalog/1");
        addedSeed = await crawlRun.addSeed(start, listing);

        // Wait until the added catalog work has finished draining back to idle,
        // proving the run took the work before `finish()` and did not end on its own.
        const progress = crawlRun.progress();
        try {
          for await (const snapshot of progress) {
            if (snapshot.last) {
              throw new Error(`keep-alive crawl ended before finish(): ${snapshot.lifecycle}`);
            }
            if ((snapshot.requests?.succeeded ?? 0) > 0 && snapshot.idle === true) {
              idleAfterWork = snapshot;
              break;
            }
          }
        } finally {
          progress.close();
        }
        handledBeforeFinish = handledUrls.length;
      });

      await run.step(
        "Let the Crawl finish once its work is added, and wait for it to end",
        async () => {
          if (crawlRun === undefined) {
            throw new Error("keep-alive crawl not started");
          }
          report = await crawlRun.finish();
          const all: Product[] = [];
          for await (const record of crawlRun.records(products)) {
            all.push(record.value);
          }
          committed = all;
        },
      );

      await run.check(
        "While it had nothing to do, the Crawl stayed `running` and did not end",
        () => {
          expect(initialSeeds).toHaveLength(1);
          expect(initialSeeds[0]).toMatchObject({ kind: "not_added", reason: "invalid_url" });
          expect(idleBeforeWait).toMatchObject({
            lifecycle: "running",
            idle: true,
            last: false,
          });
          expect(idleAfterWait).toMatchObject({
            lifecycle: "running",
            idle: true,
            last: false,
          });
          expect(handledBeforeSeed).toBe(0);
        },
      );

      await run.check(
        "The Crawl took the added work as it arrived, and ended only after it was let finish and its work was done",
        () => {
          expect(addedSeed?.kind).toBe("added");
          expect(idleAfterWork).toMatchObject({
            lifecycle: "running",
            idle: true,
            last: false,
          });
          expect(idleAfterWork?.requests?.succeeded ?? 0).toBeGreaterThan(0);
          expect(handledBeforeFinish).toBeGreaterThan(0);
          expect(report?.lifecycle).toBe("finished");
          expect(report?.completeness).toBe("complete");
          expect(committed.length).toBeGreaterThan(0);
        },
      );

      await run.expectTask("The oracle verifies the Crawl's Records", {
        records: committed.map(({ id, name, price }) => ({ id, name, price })),
      });
    } finally {
      await crawlRun?.close().catch((err: unknown) => {
        void err;
      });
      await foxhound?.close().catch((err: unknown) => {
        void err;
      });
    }
  }),
);
