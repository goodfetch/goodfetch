// J-165, "Archive a crawl as WARC and replay it as a recording",
// on the `sdk-typescript` surface (ADRs 0063, 0069, 0105 and 0122;
// spec #582, ticket #1072).
import { readdirSync } from "node:fs";
import { join } from "node:path";
import {
  Crawl,
  Foxhound,
  seed,
  type CrawlContext,
  type CrawlRun,
  type CrawlSettings,
  type Dataset,
  type PageRead,
} from "@goodfetch/foxhound";
import {
  journey,
  provingGroundObservations,
  provingGroundUrl,
  test,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";
import { expect } from "vitest";

const LIVE_RUN_ID = "warc-archive-live";
const REPLAY_RUN_ID = "warc-archive-replay";

interface ArchivedRecord {
  readonly source: string;
  readonly id: string;
  readonly text: string;
}

function liveSettingsFor(provingGround: ProvingGroundDescription): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    consent: { handling: "off" },
    politeness: {
      domain: { concurrency: 1, delay: 0 },
      backoff: { enabled: false },
    },
    crawl: {
      handler: { concurrency: 1 },
      retry: { max: 0 },
    },
    warc: { enabled: true, content: "all", compression: "gzip" },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
  };
}

function replaySettings(): CrawlSettings {
  // Clear `network.resolve` written by `journey({ browser: true })`'s user
  // configuration on replay per ADR 0105 (`replays_url`), matching J-046.
  return {
    consent: { handling: "off" },
    politeness: {
      domain: { concurrency: 1, delay: 0 },
      backoff: { enabled: false },
    },
    crawl: {
      handler: { concurrency: 1 },
      retry: { max: 0 },
    },
    warc: { enabled: false },
    network: { resolve: {} },
  };
}

function stringList(values: PageRead["values"], field: string): string[] {
  const value = values[field];
  return Array.isArray(value)
    ? value.filter((entry): entry is string => typeof entry === "string")
    : [];
}

function findSingleWarc(home: string, runId: string): string {
  const warcDir = join(home, "0.0", "runs", runId, "warc");
  const files = readdirSync(warcDir)
    .filter((name) => name.endsWith(".warc.gz") || name.endsWith(".warc"))
    .toSorted();
  if (files.length !== 1) {
    throw new Error(`expected 1 WARC file in ${warcDir}, found ${String(files.length)}`);
  }
  const file = files[0];
  if (file === undefined) {
    throw new Error(`no WARC file in ${warcDir}`);
  }
  return join(warcDir, file);
}

function canonical(records: readonly ArchivedRecord[]): ArchivedRecord[] {
  return [...records].toSorted((a, b) =>
    `${a.source}\0${a.id}\0${a.text}`.localeCompare(`${b.source}\0${b.id}\0${b.text}`),
  );
}

async function handlePage(context: CrawlContext, items: Dataset<ArchivedRecord>): Promise<void> {
  const url = context.request.url;
  if (context.request.label === "browser") {
    const { values } = await context.page.read({
      heading: { locator: { kind: "css", selector: "h1" } },
    });
    const heading = typeof values.heading === "string" ? values.heading : "";
    if (heading.length === 0) {
      throw new Error("browser page has no heading");
    }
    await context.push(items, { source: url, id: url, text: heading });
    return;
  }
  const { values } = await context.page.read({
    items: { list: { locator: { kind: "css", selector: "li.product, li.item" } } },
  });
  const texts = stringList(values, "items");
  if (texts.length === 0) {
    throw new Error("static page has no items");
  }
  for (let i = 0; i < texts.length; i += 1) {
    const text = texts[i];
    if (text !== undefined) {
      await context.push(items, { source: url, id: `${url}#${String(i)}`, text });
    }
  }
}

test(
  "J-165@sdk-typescript",
  {
    tags: ["browser", "J-165", "sdk-typescript"],
  },
  journey(
    async (run) => {
      const provingGround = run.provingGround;
      if (provingGround === undefined) {
        throw new Error("J-165 requires a Proving ground");
      }

      const crawl = new Crawl();
      const staticLabel = crawl.label("static", { settings: { fetch: { tier: "http" } } });
      const browserLabel = crawl.label("browser", { settings: { fetch: { tier: "browser" } } });
      const items = crawl.dataset<ArchivedRecord>("items");

      for (const label of [staticLabel, browserLabel]) {
        crawl.handle(label, (context) => handlePage(context, items));
      }

      const staticUrl = provingGroundUrl(provingGround, "catalog.test", "/catalog/1");
      const browserUrl = provingGroundUrl(provingGround, "tiers.test", "/pictured/1");
      const seeds = [seed(staticUrl, staticLabel), seed(browserUrl, browserLabel)] as const;

      let foxhound: Foxhound | undefined;
      let liveRun: CrawlRun | undefined;
      let replayRun: CrawlRun | undefined;
      let liveLifecycle = "";
      let replayLifecycle = "";
      let liveRecords: ArchivedRecord[] = [];
      let replayRecords: ArchivedRecord[] = [];
      let warcPath = "";
      let beforeReplay = 0;
      let afterReplay = 0;

      try {
        await run.step(
          "Run a crawl against Proving ground pages with `warc.enabled` set to true and collect its committed Records and written WARC file",
          async () => {
            const home = run.env.GOODFETCH_HOME;
            if (home === undefined) throw new Error("GOODFETCH_HOME must be set");
            foxhound = await Foxhound.connect({ env: run.env });
            liveRun = await foxhound.startCrawl(crawl, {
              runId: LIVE_RUN_ID,
              seeds,
              settings: liveSettingsFor(provingGround),
            });
            const report = await liveRun.finish();
            liveLifecycle = report.lifecycle;
            const committed: ArchivedRecord[] = [];
            for await (const record of liveRun.records(items)) {
              committed.push(record.value);
            }
            liveRecords = committed;
            warcPath = findSingleWarc(home, LIVE_RUN_ID);
            beforeReplay = (await provingGroundObservations(provingGround)).requests.length;
          },
        );

        await run.step(
          "Run the same crawl again with that WARC file as its Response recording in `replay` mode and collect its committed Records and the Proving ground's observed requests",
          async () => {
            if (foxhound === undefined) throw new Error("foxhound not connected");
            replayRun = await foxhound.startCrawl(crawl, {
              runId: REPLAY_RUN_ID,
              seeds,
              settings: replaySettings(),
              recording: { mode: "replay", path: warcPath },
            });
            const report = await replayRun.finish();
            replayLifecycle = report.lifecycle;
            const committed: ArchivedRecord[] = [];
            for await (const record of replayRun.records(items)) {
              committed.push(record.value);
            }
            replayRecords = committed;
            afterReplay = (await provingGroundObservations(provingGround)).requests.length;
          },
        );

        await run.check(
          "Both the live crawl and the replayed crawl finish and commit the exact same Records",
          () => {
            expect(liveLifecycle).toBe("finished");
            expect(replayLifecycle).toBe("finished");
            expect(liveRecords.some((r) => r.source === staticUrl)).toBe(true);
            expect(liveRecords.some((r) => r.source === browserUrl)).toBe(true);
            expect(canonical(replayRecords)).toEqual(canonical(liveRecords));
          },
        );

        await run.check(
          "The Proving ground received requests during the live crawl and zero requests during replay",
          () => {
            expect(beforeReplay).toBeGreaterThan(0);
            expect(afterReplay).toBe(beforeReplay);
          },
        );
      } finally {
        await replayRun?.close();
        await liveRun?.close();
        await foxhound?.close();
      }
    },
    { browser: true },
  ),
);
