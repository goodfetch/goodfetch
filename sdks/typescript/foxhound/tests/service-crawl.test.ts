// A crawl inside a service (spec #611, issue #1504; ADRs 0049, 0078, 0080,
// 0093 and 0102): one shared `Foxhound` connection for the service's life, one
// module-level `Crawl` declared once at module load, a fresh `Run` per call
// with isolated Frontier, Dataset and HTTP Session, caller disconnect via
// `AbortSignal` stopping the Run at a Checkpoint with zero lingering
// resources, per-call `timeout` and `limits`, and closing a Daemon connection
// leaving the Daemon and its Runs alive while closing an Attached connection
// stops the engine.
import {
  ClosedError,
  Crawl,
  Foxhound,
  SettingInvalidError,
  seed,
  type CrawlRun,
  type CrawlSettings,
  type JSONValue,
} from "@goodfetch/foxhound";
import { judgeTask, taskStartUrl, test, toolPath } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { crawlListing, type Product } from "./programs/catalog.ts";

/** Echoed cookie page text observed per Run ID by the module-level service Crawl. */
const cookieTextByRun = new Map<string, string[]>();

/** Declared once at module load and shared across concurrent service calls (ADR 0093). */
const serviceCrawl = new Crawl();
const listingLabel = serviceCrawl.label("listing");
const productLabel = serviceCrawl.label("product");
const cookieLabel = serviceCrawl.label("cookie");
const productsDataset = serviceCrawl.dataset<Product>("products", { key: ["id"] });

serviceCrawl.handle(listingLabel, async (context) => {
  await crawlListing(context, listingLabel, productsDataset);
});

serviceCrawl.handle(productLabel, async (context) => {
  const { values } = await context.page.read({
    id: { locator: { kind: "css", selector: "article.product" }, attribute: "data-id" },
    name: { locator: { kind: "css", selector: "article.product h1.name" } },
    price: {
      locator: { kind: "css", selector: "article.product span.price" },
      attribute: "data-price",
    },
  });
  const id = typeof values["id"] === "string" ? values["id"] : "";
  const name = typeof values["name"] === "string" ? values["name"] : "";
  const price = typeof values["price"] === "string" ? values["price"] : "";
  await context.push(productsDataset, { id, name, price });
});

serviceCrawl.handle(cookieLabel, async (context) => {
  const { values } = await context.page.read({
    text: { locator: { kind: "css", selector: "main" } },
  });
  const text = typeof values["text"] === "string" ? values["text"] : "";
  const seen = cookieTextByRun.get(context.run.id()) ?? [];
  seen.push(text);
  cookieTextByRun.set(context.run.id(), seen);
});

/** Fast HTTP settings so concurrent `catalog` crawls finish without politeness waits. */
const fastSettings: CrawlSettings = {
  fetch: { tier: "http" },
  politeness: { domain: { delay: 0 } },
};

function cacheUrl(baseUrl: string, path: string): string {
  const url = new URL(path, baseUrl);
  url.hostname = "cache.test";
  return url.toString();
}

function isJsonObject(value: JSONValue): value is Readonly<Record<string, JSONValue>> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function asObject(value: JSONValue): Readonly<Record<string, JSONValue>> {
  if (!isJsonObject(value)) {
    throw new Error(`expected JSON object, got ${JSON.stringify(value)}`);
  }
  return value;
}

function numberField(record: Readonly<Record<string, JSONValue>>, key: string): number {
  const value = record[key];
  if (typeof value !== "number") {
    throw new Error(`expected number field ${key}, got ${JSON.stringify(value)}`);
  }
  return value;
}

function stringField(record: Readonly<Record<string, JSONValue>>, key: string): string {
  const value = record[key];
  if (typeof value !== "string") {
    throw new Error(`expected string field ${key}, got ${JSON.stringify(value)}`);
  }
  return value;
}

async function collectProducts(run: CrawlRun): Promise<Product[]> {
  const out: Product[] = [];
  for await (const record of run.records(productsDataset)) {
    out.push(record.value);
  }
  return out;
}

async function liveRunCount(foxhound: Foxhound): Promise<number> {
  const listed = asObject(await foxhound.call("run.list", {}));
  const runs = listed["runs"];
  if (!Array.isArray(runs)) {
    throw new Error(`expected runs array in run.list: ${JSON.stringify(listed)}`);
  }
  return runs.filter((row) => asObject(row)["lifecycle"] === "running").length;
}

describe("a crawl inside a service", () => {
  test.override("product", "foxhound");
  test.override("provingGroundSeed", 1467);
  test.override("withBrowser", true);

  test(
    "shares one Foxhound connection and module-level Crawl across concurrent and later calls with isolated Frontier, Dataset and Session",
    { tags: ["story:11-1120"] },
    async ({ env, provingGround }) => {
      const listingUrl = await taskStartUrl(provingGround, "catalog/1");
      const productUrl = await taskStartUrl(provingGround, "catalog/2");
      const setCookieUrl = cacheUrl(listingUrl, "/cookie/call-one");
      const checkCallTwoCookie = cacheUrl(listingUrl, "/vary/call-two");
      const checkCallThreeCookie = cacheUrl(listingUrl, "/vary/call-three");

      // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078), not a browser's.
      const foxhound = await Foxhound.connect({ env });
      try {
        const callOne = async () => {
          await using run = await foxhound.startCrawl(serviceCrawl, {
            seeds: [seed(listingUrl, listingLabel), seed(setCookieUrl, cookieLabel)],
            settings: fastSettings,
          });
          const report = await run.finish();
          const records = await collectProducts(run);
          return { runId: run.id(), report, records };
        };

        const callTwo = async () => {
          await using run = await foxhound.startCrawl(serviceCrawl, {
            seeds: [seed(productUrl, productLabel), seed(checkCallTwoCookie, cookieLabel)],
            settings: fastSettings,
          });
          const report = await run.finish();
          const records = await collectProducts(run);
          return { runId: run.id(), report, records };
        };

        const callThree = async () => {
          await using run = await foxhound.startCrawl(serviceCrawl, {
            seeds: [seed(listingUrl, listingLabel), seed(checkCallThreeCookie, cookieLabel)],
            settings: fastSettings,
          });
          const report = await run.finish();
          const records = await collectProducts(run);
          return { runId: run.id(), report, records };
        };

        const [first, second] = await Promise.all([callOne(), callTwo()]);
        const third = await callThree();

        expect(first.report.lifecycle).toBe("finished");
        expect(second.report.lifecycle).toBe("finished");
        expect(third.report.lifecycle).toBe("finished");
        expect(new Set([first.runId, second.runId, third.runId]).size).toBe(3);

        expect(first.report.requests?.succeeded).toBe(11);
        expect(second.report.requests?.succeeded).toBe(2);
        expect(third.report.requests?.succeeded).toBe(11);

        expect(first.records).toHaveLength(100);
        expect(second.records).toHaveLength(1);
        expect(third.records).toHaveLength(100);

        const [answerOne, answerTwo, answerThree] = await Promise.all([
          judgeTask(provingGround, { task: "catalog/1", records: first.records }),
          judgeTask(provingGround, { task: "catalog/2", records: second.records }),
          judgeTask(provingGround, { task: "catalog/1", records: third.records }),
        ]);
        expect(answerOne.outcome).toBe("verified");
        expect(answerTwo.outcome).toBe("verified");
        expect(answerThree.outcome).toBe("verified");

        const c1 = cookieTextByRun.get(first.runId) ?? [];
        const c2 = cookieTextByRun.get(second.runId) ?? [];
        const c3 = cookieTextByRun.get(third.runId) ?? [];
        expect(c1.some((text) => text.includes("Cookie: visitor=call-one."))).toBe(true);
        expect(c2.some((text) => text.includes("Cookie: none."))).toBe(true);
        expect(c3.some((text) => text.includes("Cookie: none."))).toBe(true);
        expect(await liveRunCount(foxhound)).toBe(0);
      } finally {
        await foxhound.close();
      }
    },
  );

  test(
    "caller disconnect via AbortSignal ends finish() and leaving scope stops the Run at a resumable Checkpoint with zero lingering resources",
    { tags: ["story:11-1121"] },
    async ({ env, provingGround }) => {
      const listingUrl = await taskStartUrl(provingGround, "catalog/1");
      const disconnectReason = new Error("caller disconnected");
      const controller = new AbortController();

      let enteredPageTwo!: () => void;
      const pageTwoReady = new Promise<void>((resolve) => {
        enteredPageTwo = resolve;
      });
      let releasePageTwo!: () => void;
      const pageTwoRelease = new Promise<void>((resolve) => {
        releasePageTwo = resolve;
      });

      const gatedCrawl = new Crawl();
      const gatedListing = gatedCrawl.label("listing");
      const gatedProducts = gatedCrawl.dataset<Product>("products", { key: ["id"] });
      gatedCrawl.handle(gatedListing, async (context) => {
        if (context.request.url.endsWith("/catalog/2")) {
          enteredPageTwo();
          await pageTwoRelease;
          return;
        }
        await crawlListing(context, gatedListing, gatedProducts);
      });

      // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078), not a browser's.
      const foxhound = await Foxhound.connect({ env });
      try {
        const runId = "ts-service-disconnect";
        let caught: unknown;
        try {
          await using run = await foxhound.startCrawl(gatedCrawl, {
            seeds: [seed(listingUrl, gatedListing)],
            runId,
            settings: fastSettings,
          });
          const waiting = run.finish({ signal: controller.signal });
          await pageTwoReady;
          controller.abort(disconnectReason);
          await waiting;
        } catch (error) {
          caught = error;
        } finally {
          releasePageTwo();
        }

        expect(caught).toBe(disconnectReason);

        const view = await foxhound.openCrawlRun(runId);
        const stopped = await view.report();
        await view.close();
        expect(stopped.lifecycle).toBe("stopped");
        expect(stopped.completeness).toBe("incomplete");
        expect(stopped.stopReason).toMatchObject({ kind: "abort", by: "client" });

        // Prove the stopped Run is resumable from its Checkpoint.
        await using resumed = await foxhound.startCrawl(serviceCrawl, {
          seeds: [seed(listingUrl, listingLabel)],
          runId,
          settings: fastSettings,
        });
        expect(resumed.startedAs()).toBe("resumed");
        const completed = await resumed.finish();
        expect(completed.lifecycle).toBe("finished");
        expect(completed.completeness).toBe("complete");
        expect(await liveRunCount(foxhound)).toBe(0);
      } finally {
        await foxhound.close();
      }
    },
  );

  test(
    "per-call timeout and limits end a slow or large crawl early as incomplete with the reason named",
    { tags: ["story:11-1128"] },
    async ({ env, provingGround }) => {
      const listingUrl = await taskStartUrl(provingGround, "catalog/1");
      const productUrl = await taskStartUrl(provingGround, "catalog/2");

      // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078), not a browser's.
      const foxhound = await Foxhound.connect({ env });
      try {
        // Zero timeout is refused before anything is sent.
        await expect(
          foxhound.startCrawl(serviceCrawl, {
            seeds: [seed(productUrl, productLabel)],
            timeout: 0,
            settings: fastSettings,
          }),
        ).rejects.toThrow(SettingInvalidError);

        // Per-call timeout stops a slow multi-page crawl early (`catalog/1`
        // with a 200 ms domain delay takes ~2 s; 250 ms stops at a safe point).
        {
          await using timedOutRun = await foxhound.startCrawl(serviceCrawl, {
            seeds: [seed(listingUrl, listingLabel)],
            timeout: 250,
            settings: { fetch: { tier: "http" }, politeness: { domain: { delay: 200 } } },
          });
          const timedOutReport = await timedOutRun.finish();
          expect(timedOutReport.lifecycle).toBe("stopped");
          expect(timedOutReport.completeness).toBe("incomplete");
          expect(timedOutReport.stopReason).toEqual({ kind: "timeout" });
        }

        // Per-call limits cap a 10-page crawl at 2 requests.
        await using limitedRun = await foxhound.startCrawl(serviceCrawl, {
          seeds: [seed(listingUrl, listingLabel)],
          limits: { requests: 2 },
          settings: fastSettings,
        });
        const limitedReport = await limitedRun.finish();
        const partialRecords = await collectProducts(limitedRun);
        expect(limitedReport.lifecycle).toBe("stopped");
        expect(limitedReport.completeness).toBe("incomplete");
        expect(limitedReport.stopReason).toMatchObject({
          kind: "limit",
          usageKind: "requests",
        });
        expect(partialRecords.length).toBeLessThan(100);
        expect(await liveRunCount(foxhound)).toBe(0);
      } finally {
        await foxhound.close();
      }
    },
  );

  test(
    "closing Foxhound leaves a Daemon and its Runs running, while closing an Attached connection stops the engine",
    { tags: ["story:11-1129"] },
    async ({ env, testEnv, provingGround, processes }) => {
      const productUrl = await taskStartUrl(provingGround, "catalog/2");
      const foxhoundBin = toolPath(testEnv.tools, "foxhound");

      // 1. Daemon connection close leaves Daemon and its Runs running.
      // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078), not a browser's.
      const service = await Foxhound.connect({ env, engine: "daemon" });
      // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078), not a browser's.
      const observer = await Foxhound.connect({ env, engine: "daemon" });
      try {
        expect(service.engine().kind).toBe("daemon");
        expect(observer.engine().kind).toBe("daemon");

        const beforeStatus = asObject(await observer.call("daemon.status", {}));
        expect(numberField(beforeStatus, "clients")).toBe(2);

        const detachedId = "ts-service-detached-daemon";
        await service.startCrawl(
          { labels: [{ name: "product" }], datasets: [] },
          {
            seeds: [{ url: productUrl, label: "product" }],
            runId: detachedId,
            detached: true,
            settings: { ...fastSettings, crawl: { keepAlive: true } },
          },
        );
        const observerRun = await observer.start();

        // Close the service connection; Daemon and Runs stay alive.
        await service.close();

        const afterCloseStatus = asObject(await observer.call("daemon.status", {}));
        expect(numberField(afterCloseStatus, "pid")).toBe(numberField(beforeStatus, "pid"));
        expect(numberField(afterCloseStatus, "clients")).toBe(1);
        expect(numberField(afterCloseStatus, "live_runs")).toBe(2);

        const finishedDetached = asObject(
          await observer.call("run.finish", { run_id: detachedId }),
        );
        expect(stringField(finishedDetached, "lifecycle")).toBe("finished");
        await observerRun.finish();

        const finalStatus = asObject(await observer.call("daemon.status", {}));
        expect(numberField(finalStatus, "live_runs")).toBe(0);
      } finally {
        await service.close();
        await observer.close();
        const stop = processes.spawn(foxhoundBin, ["daemon", "stop"], { env });
        stop.child.stdout.resume();
        stop.child.stderr.resume();
        expect(await stop.exit).toMatchObject({ code: 0 });
      }

      // 2. Attached connection close stops its Attached engine and its live Run.
      // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078), not a browser's.
      const attached = await Foxhound.connect({ env, engine: "attached" });
      expect(attached.engine().kind).toBe("attached");
      const attachedRunId = "ts-service-attached-run";
      await attached.startCrawl(serviceCrawl, {
        seeds: [seed(productUrl, productLabel)],
        runId: attachedRunId,
        settings: { ...fastSettings, crawl: { keepAlive: true } },
      });
      await attached.close();
      await expect(attached.start()).rejects.toThrow(ClosedError);

      // A fresh Attached engine reads the committed state of the closed engine's Run: stopped.
      // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078), not a browser's.
      const inspector = await Foxhound.connect({ env, engine: "attached" });
      try {
        const view = await inspector.openCrawlRun(attachedRunId);
        const stoppedReport = await view.report();
        await view.close();
        expect(stoppedReport.lifecycle).toBe("stopped");
        expect(stoppedReport.completeness).toBe("incomplete");
      } finally {
        await inspector.close();
      }
    },
  );
});
