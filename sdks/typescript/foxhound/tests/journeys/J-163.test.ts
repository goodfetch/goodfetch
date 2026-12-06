// J-163, "Re-run only a crawl's failed requests", on the `sdk-typescript`
// surface (ADRs 0063, 0069, 0102 and 0117; spec #610, ticket #1510): runs a
// crawl over the Proving ground's `incidents/2` shelf with `crawl.retry.max = 0`
// so page 2 fails on its initial 503, lists failed requests with
// `failedRequests()`, calls `retryFailed()` once the incident clears, checks
// that the ended Run returns to `running` and finishes with every Record once,
// and confirms a second `retryFailed()` returns 0.
//
// Covers: story:11-1079, operation:run.failed_requests, operation:run.retry_failed, operation:run.outcomes
import { appendFileSync } from "node:fs";
import { join } from "node:path";
import {
  Crawl,
  Foxhound,
  seed,
  type CrawlRequestOutcome,
  type CrawlRun,
  type CrawlSettings,
  type PageRead,
} from "@goodfetch/foxhound";
import {
  journey,
  taskStartUrl,
  test,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";
import { expect } from "vitest";

const RUN_ID = "retry-failed-shelf";
const TASK = "incidents/2";

interface ShelfItem {
  readonly id: string;
  readonly price: string;
}

function settingsFor(provingGround: ProvingGroundDescription, retryMax: number): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  const retry = { max: retryMax };
  return {
    fetch: { tier: "http" },
    politeness: {
      domain: { delay: 0 },
      backoff: { enabled: false },
    },
    crawl: {
      handler: { concurrency: 1 },
      retry,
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

test(
  "J-163@sdk-typescript",
  {
    tags: [
      "hermetic",
      "J-163",
      "sdk-typescript",
      "story:11-1079",
      "operation:run.failed_requests",
      "operation:run.retry_failed",
      "operation:run.outcomes",
    ],
  },
  journey(async (run) => {
    const provingGround = run.provingGround;
    if (provingGround === undefined) {
      throw new Error("J-163 requires a Proving ground");
    }

    const crawl = new Crawl();
    const shelf = crawl.label("shelf");
    const items = crawl.dataset<ShelfItem>("items", { key: ["id"] });

    let retryGate: { readonly entered: () => void; readonly release: Promise<void> } | undefined;

    crawl.handle(shelf, async (context) => {
      if (retryGate !== undefined) {
        const gate = retryGate;
        retryGate = undefined;
        gate.entered();
        await gate.release;
      }
      const { values } = await context.page.read({
        ids: { list: { locator: { kind: "css", selector: "article .id" } } },
        prices: { list: { locator: { kind: "css", selector: "article .price" } } },
      });
      const ids = stringList(values, "ids");
      const prices = stringList(values, "prices");
      if (ids.length === 0) {
        throw new Error("shelf page returned no items (HTTP incident)");
      }
      expect(ids).toHaveLength(prices.length);
      for (let i = 0; i < ids.length; i += 1) {
        const id = ids[i];
        const price = prices[i];
        if (id !== undefined && price !== undefined) {
          await context.push(items, { id, price });
        }
      }
      await context.enqueueLinks(context.page.locator("a[rel='next']"), shelf);
    });

    let foxhound: Foxhound | undefined;
    let crawlRun: CrawlRun | undefined;
    let initialLifecycle = "";
    let initialSucceededIds = new Set<string>();
    let lastBeforePosition = 0;
    let failedBefore: readonly CrawlRequestOutcome[] = [];
    let firstReadmitted = -1;
    let runningLifecycle = "";
    let secondReadmitted = -1;
    let afterRetryOutcomes: CrawlRequestOutcome[] = [];
    let afterRetryLifecycle = "";
    let failedAfter: readonly CrawlRequestOutcome[] = [];
    let records: ShelfItem[] = [];

    try {
      await run.step(
        "Run a crawl over the HTTP-incident shelf with retries disabled so the incident page fails and the Run ends with failed requests",
        async () => {
          const home = run.env.GOODFETCH_HOME;
          if (home === undefined) throw new Error("GOODFETCH_HOME must be set");
          appendFileSync(
            join(home, "0.0", "configuration.toml"),
            `\ntls.trusted_cas."2.incidents.test" = ['${provingGround.ca}']\n`,
          );
          const start = await taskStartUrl(provingGround, TASK);
          // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK entry point.
          foxhound = await Foxhound.connect({ env: run.env });
          crawlRun = await foxhound.startCrawl(crawl, {
            runId: RUN_ID,
            seeds: [seed(start, shelf)],
            settings: settingsFor(provingGround, 0),
          });
          const report = await crawlRun.finish();
          initialLifecycle = report.lifecycle;
          const initialOutcomes: CrawlRequestOutcome[] = [];
          for await (const outcome of crawlRun.outcomes()) {
            initialOutcomes.push(outcome);
          }
          initialSucceededIds = new Set(
            initialOutcomes.filter((o) => o.kind === "succeeded").map((o) => o.request.id),
          );
          lastBeforePosition = initialOutcomes.at(-1)?.position ?? 0;
        },
      );

      await run.step("List the Run's failed requests with `failedRequests()`", async () => {
        if (crawlRun === undefined) throw new Error("crawl not started");
        failedBefore = await crawlRun.failedRequests();
      });

      await run.step(
        "Call `retryFailed()` once the incident has cleared and read the re-admitted count, the new outcomes and the Dataset's Records as the Run returns to `running` and finishes",
        async () => {
          if (crawlRun === undefined) throw new Error("crawl not started");
          const entered = Promise.withResolvers<void>();
          const release = Promise.withResolvers<void>();
          retryGate = { entered: entered.resolve, release: release.promise };
          try {
            firstReadmitted = await crawlRun.retryFailed({
              settings: settingsFor(provingGround, 1),
            });
            await entered.promise;
            for await (const progress of crawlRun.progress()) {
              runningLifecycle = progress.lifecycle;
              break;
            }
          } finally {
            retryGate = undefined;
            release.resolve();
          }
          const report = await crawlRun.finish();
          afterRetryLifecycle = report.lifecycle;
          const newOutcomes: CrawlRequestOutcome[] = [];
          for await (const outcome of crawlRun.outcomes({ after: lastBeforePosition })) {
            newOutcomes.push(outcome);
          }
          afterRetryOutcomes = newOutcomes;
          const committed: ShelfItem[] = [];
          for await (const record of crawlRun.records(items)) {
            committed.push(record.value);
          }
          records = committed;
        },
      );

      await run.step(
        "Call `retryFailed()` a second time once no failed requests remain",
        async () => {
          if (crawlRun === undefined) throw new Error("crawl not started");
          secondReadmitted = await crawlRun.retryFailed({
            settings: settingsFor(provingGround, 1),
          });
          failedAfter = await crawlRun.failedRequests();
        },
      );

      await run.check(
        "The first `retryFailed()` returns the exact count `failedRequests()` listed, returns the ended Run to `running`, and finishes the same Run and Dataset with no Record twice",
        () => {
          const failedIds = new Set(failedBefore.map((o) => o.request.id));
          const retriedSucceeded = new Set(
            afterRetryOutcomes
              .filter((o) => o.position > lastBeforePosition && o.kind === "succeeded")
              .map((o) => o.request.id),
          );
          const afterRetryIds = new Set(afterRetryOutcomes.map((o) => o.request.id));
          const recordIds = new Set(records.map((item) => item.id));
          expect(initialLifecycle).toBe("finished");
          expect(initialSucceededIds.size).toBeGreaterThan(0);
          expect(failedBefore.length).toBeGreaterThan(0);
          expect(firstReadmitted).toBe(failedBefore.length);
          expect(runningLifecycle).toBe("running");
          for (const id of initialSucceededIds) {
            expect(afterRetryIds.has(id)).toBe(false);
          }
          for (const id of failedIds) {
            expect(retriedSucceeded.has(id)).toBe(true);
          }
          expect(afterRetryLifecycle).toBe("finished");
          expect(records.length).toBeGreaterThan(0);
          expect(recordIds.size).toBe(records.length);
        },
      );

      await run.check("The second `retryFailed()` returns 0, making the no-op visible", () => {
        expect(secondReadmitted).toBe(0);
        expect(failedAfter).toEqual([]);
      });

      await run.expectTask("The oracle verifies the shelf's Records", {
        records: records.map((item) => ({ id: item.id, price: item.price })),
      });
    } finally {
      await crawlRun?.close();
      await foxhound?.close();
    }
  }),
);
