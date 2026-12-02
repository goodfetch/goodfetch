// J-115, "Crawl through my program's own Fetch backend and deliver to my
// program's own Sink, each Record delivered once under a retried delivery",
// on the `sdk-typescript` surface (ADRs 0008, 0026, 0103 and 0104; spec #597,
// issue 1140).
//
// Covers: story:7-209, story:7-216
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import {
  Crawl,
  Foxhound,
  GoodfetchError,
  seed,
  type BackendRequest,
  type BackendResponse,
  type CrawlRunReport,
  type CrawlSettings,
  type SettingsExplanation,
  type SinkDelivery,
} from "@goodfetch/foxhound";
import { journey, test } from "@goodfetch/test-support";
import { expect } from "vitest";

const HOST = "own-site.test";
const FETCH_NAME = "own-http";
const SINK_NAME = "own-sink";

interface ItemRecord {
  readonly sku: string;
  readonly title: string;
}

function crawlSettings(sinkType?: "sqlite"): CrawlSettings {
  return {
    fetch: { tier: "http" },
    network: { resolve: { [HOST]: ["127.0.0.1"] } },
    egress: { privateRanges: [HOST] },
    sitePreferences: { respectRobotsTxt: false },
    sinks: {
      [SINK_NAME]:
        sinkType === undefined ? { datasets: ["items"] } : { type: sinkType, datasets: ["items"] },
    },
  };
}

test(
  "J-115@sdk-typescript",
  {
    tags: ["hermetic", "J-115", "sdk-typescript", "story:7-209", "story:7-216"],
  },
  journey(async (run) => {
    const fetchedUrls: string[] = [];
    const attempts: SinkDelivery[] = [];
    const deduped = new Map<string, Record<string, unknown>>();
    let failFirst = true;
    let resolveRetryLanded: (() => void) | undefined;
    const retryLanded = new Promise<void>((resolve) => {
      resolveRetryLanded = resolve;
    });

    const fetchBackend = (request: BackendRequest): Promise<BackendResponse> => {
      fetchedUrls.push(request.url);
      const html = `<html><body><h1>Title for ${request.url}</h1></body></html>`;
      return Promise.resolve({
        status: 200,
        headers: { "content-type": "text/html; charset=utf-8" },
        body: new TextEncoder().encode(html),
      });
    };

    const sinkHandler = (delivery: SinkDelivery): Promise<void> => {
      attempts.push(delivery);
      if (failFirst) {
        failFirst = false;
        return Promise.reject(new Error("simulated first delivery failure"));
      }
      for (const record of delivery.records) {
        if (!deduped.has(record.deliveryId)) {
          deduped.set(record.deliveryId, record.value);
        }
      }
      resolveRetryLanded?.();
      return Promise.resolve();
    };

    const crawl = new Crawl();
    const page = crawl.label("page");
    const items = crawl.dataset<ItemRecord>("items");
    crawl.handle(page, async (context) => {
      const sku = context.request.url.split("/").at(-1) ?? "unknown";
      if (sku === "2") {
        // Keep the Run open until the first delivery's retry lands on ADR 0008's schedule.
        await retryLanded;
      }
      await context.push(items, { sku, title: `Item from ${context.request.url}` });
    });

    let foxhound: Foxhound | undefined;
    let explanation: SettingsExplanation | undefined;
    let typedStartCode: string | undefined;
    let report: CrawlRunReport | undefined;

    try {
      await run.step(
        "Connect to Foxhound registering one Fetch backend and one Sink by name, and call `explainSettings()`",
        async () => {
          // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
          foxhound = await Foxhound.connect({
            env: run.env,
            project: null,
            fetchBackends: { [FETCH_NAME]: fetchBackend },
            sinks: { [SINK_NAME]: sinkHandler },
          });
          explanation = await foxhound.explainSettings(["fetch.backend"]);
        },
      );

      await run.step(
        "Attempt to start a crawl with `sinks.<name>.type` set beside the registered Sink",
        async () => {
          if (foxhound === undefined) {
            throw new TypeError("Foxhound connected");
          }
          try {
            await foxhound.startCrawl(crawl, {
              seeds: [seed(`http://${HOST}/item/0`, page)],
              settings: crawlSettings("sqlite"),
            });
          } catch (error) {
            if (error instanceof GoodfetchError) {
              typedStartCode = error.code;
            } else {
              throw error;
            }
          }
        },
      );

      await run.step(
        "Run a crawl through the program's own Fetch backend delivering Records to its own Sink, failing the first delivery attempt so the engine retries with the same delivery ID and run epoch",
        async () => {
          if (foxhound === undefined) {
            throw new TypeError("Foxhound connected");
          }
          const crawlRun = await foxhound.startCrawl(crawl, {
            seeds: [seed(`http://${HOST}/item/1`, page), seed(`http://${HOST}/item/2`, page)],
            settings: crawlSettings(),
          });
          report = await crawlRun.finish();
        },
      );
    } finally {
      if (foxhound !== undefined) {
        await foxhound.close();
      }
    }

    await run.check(
      "`explainSettings()` reports `fetch.backend` set to the lone registered Fetch backend with origin `registered`",
      () => {
        const entry = explanation?.settings.find((item) => item.key === "fetch.backend");
        expect(entry?.value).toBe(FETCH_NAME);
        expect(entry?.origin).toBe("registered");
        expect(entry?.layer).toBe("run");
      },
    );

    await run.check(
      "Setting `sinks.<name>.type` beside the registered Sink fails the Run's start with `setting_invalid`",
      () => {
        expect(typedStartCode).toBe("setting_invalid");
      },
    );

    await run.check(
      "The retried delivery carries the identical delivery ID and run epoch, and deduplicating by delivery ID lands each Record exactly once",
      () => {
        expect(report?.lifecycle).toBe("finished");
        expect(fetchedUrls).toHaveLength(2);
        expect(attempts.length).toBeGreaterThanOrEqual(2);
        const first = attempts[0];
        const retry = attempts[1];
        expect(first?.deliveryId).toBe(retry?.deliveryId);
        expect(first?.runEpoch).toBe(retry?.runEpoch);
        expect(first?.runEpoch).toBeGreaterThanOrEqual(1);
        expect(first?.dataset).toBe("items");
        expect(first?.writeMode).toBe("append");
        expect(first?.key).toBeUndefined();

        const home = run.env["GOODFETCH_HOME"] ?? "";
        const tracePath = readdirSync(home)
          .map((major) =>
            join(home, major, "runs", report?.runId ?? "", "trace", "plugin-calls.jsonl"),
          )
          .find((candidate) => existsSync(candidate));
        expect(tracePath).toBeDefined();
        const finishCalls = readFileSync(tracePath ?? "", "utf8")
          .split("\n")
          .filter((line) => line.trim().length > 0)
          .map((line): unknown => JSON.parse(line))
          .filter(
            (entry): entry is Record<string, unknown> =>
              typeof entry === "object" &&
              entry !== null &&
              "method" in entry &&
              entry.method === "sink.finish",
          );
        expect(finishCalls.length).toBeGreaterThanOrEqual(1);
        for (const call of finishCalls) {
          expect(call["failed"] ?? null).toBeNull();
        }

        const skus = [...deduped.values()]
          .map((value) => String(value["sku"]))
          .toSorted((a, b) => a.localeCompare(b));
        expect(skus).toEqual(["1", "2"]);
        expect(deduped.size).toBe(2);
      },
    );
  }),
);
