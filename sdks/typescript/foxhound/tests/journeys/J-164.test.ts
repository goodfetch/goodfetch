// J-164, "Archive a crawl as WARC and replay it as a recording", on the
// `sdk-typescript` surface (ADRs 0063, 0069, 0105 and 0122; spec #582,
// ticket #1072): runs a catalog crawl with `warc.enabled` turned on so
// Foxhound writes a WARC 1.1 archive, then runs the same crawl offline with
// the written WARC file as its Response recording in `replay` mode, asserting
// identical committed Records, oracle verification on both runs, zero requests
// to the Proving ground during replay, and zero misses in the replay report.
//
// Covers: story:6-302
import { appendFileSync, mkdirSync, readdirSync } from "node:fs";
import { join } from "node:path";
import {
  Crawl,
  Foxhound,
  type CrawlExtraction,
  type CrawlRun,
  type CrawlRunReport,
  type CrawlSettings,
} from "@goodfetch/foxhound";
import {
  journey,
  provingGroundObservations,
  taskStartUrl,
  test,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";
import { expect } from "vitest";

const TASK = "catalog/1";

interface ProductRecord {
  readonly id: string;
  readonly name: string;
  readonly price: string;
}

function liveCrawlSettings(provingGround: ProvingGroundDescription): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    fetch: { tier: "http" },
    politeness: {
      domain: { concurrency: 1, delay: 0 },
      backoff: { enabled: false },
    },
    crawl: { handler: { concurrency: 1 } },
    warc: { enabled: true },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
  };
}

function replayCrawlSettings(): CrawlSettings {
  return {
    fetch: { tier: "http" },
    politeness: {
      domain: { concurrency: 1, delay: 0 },
      backoff: { enabled: false },
    },
    crawl: { handler: { concurrency: 1 } },
    warc: { enabled: false },
    network: { resolve: {} },
  };
}

function catalogExtraction(): CrawlExtraction {
  return {
    formats: { markdown: true },
    follow: "scope",
    fields: {
      id: { locator: { kind: "css", selector: "article.product .id" } },
      name: { locator: { kind: "css", selector: "article.product .name" } },
      price: {
        locator: { kind: "css", selector: "article.product .price" },
        attribute: "data-price",
      },
    },
  };
}

function canonicalRecords(
  records: ReadonlyArray<Readonly<Record<string, unknown>>>,
): ReadonlyArray<Readonly<Record<string, unknown>>> {
  const normalized = records.map((record) => {
    const entries = Object.entries(record).filter(([key]) => key !== "fetched_at");
    return Object.fromEntries(entries);
  });
  return normalized.toSorted((left, right) => {
    const leftUrl = typeof left["url"] === "string" ? left["url"] : "";
    const rightUrl = typeof right["url"] === "string" ? right["url"] : "";
    return leftUrl.localeCompare(rightUrl);
  });
}

function extractProducts(
  records: ReadonlyArray<Readonly<Record<string, unknown>>>,
): readonly ProductRecord[] {
  const products: ProductRecord[] = [];
  for (const record of records) {
    const id = record["id"];
    const name = record["name"];
    const price = record["price"];
    if (typeof id === "string" && typeof name === "string" && typeof price === "string") {
      products.push({ id, name, price });
    }
  }
  return products;
}

function findWarcFile(warcDir: string): string {
  const files = readdirSync(warcDir)
    .filter((name) => name.endsWith(".warc.gz") || name.endsWith(".warc"))
    .toSorted();
  const first = files[0];
  if (first === undefined) {
    throw new Error(`expected a WARC file in ${warcDir}`);
  }
  return join(warcDir, first);
}

test(
  "J-164@sdk-typescript",
  { tags: ["J-164", "sdk-typescript", "story:6-302"] },
  journey(async (run) => {
    const provingGround = run.provingGround;
    if (provingGround === undefined) {
      throw new Error("J-164 requires a Proving ground");
    }
    const home = run.env.GOODFETCH_HOME;
    if (home === undefined) {
      throw new Error("GOODFETCH_HOME must be set");
    }

    const warcDir = join(run.testEnv.folder, "warc-out");
    mkdirSync(warcDir, { recursive: true });
    const configDir = join(home, "0.0");
    mkdirSync(configDir, { recursive: true });
    appendFileSync(join(configDir, "configuration.toml"), `\nwarc.folder = '${warcDir}'\n`);

    const schemaCrawl = new Crawl();
    const pages = schemaCrawl.dataset<Record<string, unknown>>("pages");
    const extraction = catalogExtraction();
    const requestCount = async (): Promise<number> =>
      (await provingGroundObservations(provingGround)).requests.length;

    let foxhound: Foxhound | undefined;
    let firstRun: CrawlRun | undefined;
    let replayRun: CrawlRun | undefined;
    let firstRecords: Array<Readonly<Record<string, unknown>>> = [];
    let replayRecords: Array<Readonly<Record<string, unknown>>> = [];
    let replayReport: CrawlRunReport | undefined;
    let warcFile = "";
    let requestsAfterFirst = 0;
    let requestsAfterReplay = 0;

    try {
      const start = await taskStartUrl(provingGround, TASK);
      // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK entry point.
      foxhound = await Foxhound.connect({ env: run.env });
      const client = foxhound;

      await run.step(
        "Run a crawl of the catalog with `warc.enabled` turned on so Foxhound writes a WARC 1.1 file of its responses",
        async () => {
          firstRun = await client.startCrawl(
            { extraction },
            {
              runId: "warc-archive",
              seeds: [{ url: start, label: "page" }],
              settings: liveCrawlSettings(provingGround),
            },
          );
          await firstRun.finish();
          const committed: Array<Readonly<Record<string, unknown>>> = [];
          for await (const record of firstRun.records(pages)) {
            committed.push(record.value);
          }
          firstRecords = committed;
          warcFile = findWarcFile(warcDir);
          requestsAfterFirst = await requestCount();
        },
      );

      await run.step(
        "Run the same crawl again offline with the written WARC file as its Response recording in replay mode",
        async () => {
          replayRun = await client.startCrawl(
            { extraction },
            {
              runId: "warc-replay",
              seeds: [{ url: start, label: "page" }],
              settings: replayCrawlSettings(),
              recording: { mode: "replay", path: warcFile },
            },
          );
          replayReport = await replayRun.finish();
          const committed: Array<Readonly<Record<string, unknown>>> = [];
          for await (const record of replayRun.records(pages)) {
            committed.push(record.value);
          }
          replayRecords = committed;
          requestsAfterReplay = await requestCount();
        },
      );

      await run.expectTask("The oracle verifies the catalog Records committed by the first crawl", {
        records: extractProducts(firstRecords),
      });

      await run.expectTask(
        "The oracle verifies the catalog Records committed by the replayed crawl",
        {
          records: extractProducts(replayRecords),
        },
      );

      await run.check(
        "The replayed crawl commits the exact same Records as the first crawl, sends the Proving ground no request, and lists no miss in its Run report",
        () => {
          expect(requestsAfterFirst).toBeGreaterThan(0);
          expect(requestsAfterReplay).toBe(requestsAfterFirst);
          expect(firstRecords.length).toBeGreaterThan(0);
          expect(canonicalRecords(replayRecords)).toEqual(canonicalRecords(firstRecords));
          expect(replayReport?.recording?.mode).toBe("replay");
          expect(replayReport?.recording?.responsesUsed ?? 0).toBeGreaterThan(0);
          expect(replayReport?.recording?.misses ?? []).toEqual([]);
        },
      );
    } finally {
      await replayRun?.close();
      await firstRun?.close();
      await foxhound?.close();
    }
  }),
);
